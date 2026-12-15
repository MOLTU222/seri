"""Sharing between repositories: clone, fetch, pull, push (spec: "リモート").

A remote is another seri repository reached by
  a folder path      /mnt/nas/song.seri, ../shared/song   (an external disk, a NAS, a synced folder)
  SSH                user@host:path/to/repo  or  ssh://user@host/path   (seri must be installed there)

Both use the same small request/response protocol. Over SSH, `seri serve <path>` is started on the
other machine and speaks it on stdin/stdout; for a folder path the same server runs in-process.
Each message is a u32 length + canonical JSON; record bytes travel as u32 length + raw bytes.

  {"op": "refs"}                         -> {"head": "refs/heads/main" | id | null, "refs": {name: id}}
  {"op": "has", "ids": [...]}            -> {"has": [bool, ...]}
  {"op": "get", "ids": [...]}            -> one raw record per id (u32 length + bytes)
  {"op": "put", "n": N} + N raw records  -> {"ok": true} | {"error": ...}   (checked before anything is kept)
  {"op": "update", "ref": r, "old": id|null, "new": id|null, "force": bool} -> {"ok": true} | {"error": ...}
      (new = null deletes the ref; it must exist and equal old)
Records are sent as stored (deltas stay deltas); bases are always sent before what needs them.
"""
import json
import os
import shlex
import struct
import subprocess

from .objects import TYPES, ObjectError, canonical_json, check, is_id, object_id
from .storage import StorageError


class RemoteError(Exception):
    pass


# ------------------------------------------------------------ framing
def _send(f, obj):
    b = canonical_json(obj)
    f.write(struct.pack('<I', len(b)) + b)
    f.flush()


def _send_raw(f, b):
    f.write(struct.pack('<I', len(b)) + b)


def _recv_raw(f, limit=1 << 34):
    h = f.read(4)
    if len(h) < 4:
        raise RemoteError('connection closed')
    n = struct.unpack('<I', h)[0]
    if n > limit:
        raise RemoteError('message too large')
    b = f.read(n)
    if len(b) < n:
        raise RemoteError('connection closed')
    return b


def _recv(f):
    return json.loads(_recv_raw(f, 64 << 20))


# ------------------------------------------------------------ server side
class Server:
    """Answers requests for one repository (used in-process for paths, by `seri serve` over SSH)."""

    def __init__(self, repo):
        self.r = repo

    def refs(self):
        h = open(self.r._p('HEAD')).read().strip()
        head = h[5:] if h.startswith('ref: ') else h
        refs = {f'refs/heads/{k}': v for k, v in self.r.refs('heads').items()}
        refs.update({f'refs/tags/{k}': v for k, v in self.r.refs('tags').items()})
        return {'head': head, 'refs': refs, 'format': self.r.config['format'],
                'extensions': self.r.config['extensions']}

    def has(self, ids):
        return [is_id(i) and self.r.store.has(i) for i in ids]

    def get(self, oid):
        return open(self.r.store.path(oid), 'rb').read()

    def put(self, records):
        """records: raw record bytes, bases first. Each is stored under the id of the content it
        decodes to (so a record cannot claim a false id); if any fails, the new ones are removed."""
        st = self.r.store
        new = []
        try:
            for raw in records:
                oid, fresh = self._place(raw)
                if fresh:
                    new.append(oid)
            for oid in new:
                st.cache.pop(oid, None)
                t, c = st.read(oid)
                check(t, c)
        except Exception as e:
            for oid in new:
                if os.path.exists(st.path(oid)):
                    os.remove(st.path(oid))
            raise RemoteError(f'refused: {e}')
        return new

    def _place(self, raw):
        """Decode a record (its bases must already be here), store it under its true id."""
        st = self.r.store
        if raw[:4] != b'SRO1':
            raise RemoteError('not an seri record')
        h, off = _header_of(raw)
        for d in h['deps']:
            if not st.has(d):
                raise RemoteError(f'base {d[:10]} missing')
        if h['type'] not in TYPES:
            raise RemoteError(f'unknown object type {h["type"]!r}: a newer seri is needed; nothing was changed')
        content = st._decode(h, raw[off:], 0)
        oid = object_id(h['type'], content)
        if h['type'] == 'audio':
            from .audio import check_audio
            check_audio(json.loads(content))
        elif h['type'] != 'blob':
            check(h['type'], content)                # unknown tree kinds, pcm types, ... are refused
        p = st.path(oid)
        if os.path.exists(p):
            return oid, False
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p + '.tmp', 'wb') as f:
            f.write(raw)
        os.replace(p + '.tmp', p)
        return oid, True

    def update(self, ref, old, new, force):
        r = self.r
        if not ref.startswith(('refs/heads/', 'refs/tags/')) or not (new is None or is_id(new)):
            raise RemoteError(f'bad ref update {ref}')
        try:
            from .repo import Repo
            Repo.check_ref_name(ref.split('/', 2)[2], 'ref name')
        except Exception as e:
            raise RemoteError(str(e))
        cur = r.read_ref(ref)
        if cur != old:
            raise RemoteError(f'{ref} moved on the remote (fetch first)')
        if new is None:                                    # delete
            if cur is None:
                raise RemoteError(f'{ref} does not exist on the remote')
            if r.root is not None and r.head_ref() == ref:
                raise RemoteError(f'{ref} is checked out in the remote working folder')
            r.delete_ref(ref)
            return True
        if not r.store.has(new) or r.store.type_of(new) not in ('commit', 'tag'):
            raise RemoteError(f'{new[:10]} is not on the remote')
        if r.root is not None and r.head_ref() == ref:
            raise RemoteError(f'{ref} is checked out in the remote working folder; push to a bare repository '
                              f'(seri init --bare) instead')
        if cur and not force and ref.startswith('refs/heads/'):
            if cur not in r.ancestors(new):
                raise RemoteError(f'{ref}: not a fast-forward (pull first, or push --force)')
        if cur and not force and ref.startswith('refs/tags/'):
            raise RemoteError(f'tag {ref[10:]} already exists on the remote (push --force to replace it)')
        r.update_ref(ref, new, 'push')
        return True

    def serve(self, fin, fout):
        while True:
            try:
                req = _recv(fin)
            except RemoteError:
                return
            try:
                op = req.get('op')
                if op == 'refs':
                    _send(fout, self.refs())
                elif op == 'has':
                    _send(fout, {'has': self.has(req['ids'])})
                elif op == 'get':
                    for i in req['ids']:
                        _send_raw(fout, self.get(i))
                    fout.flush()
                elif op == 'put':
                    recs = [_recv_raw(fin) for _ in range(req['n'])]
                    self.put(recs)
                    _send(fout, {'ok': True})
                elif op == 'update':
                    self.update(req['ref'], req.get('old'), req['new'], req.get('force', False))
                    _send(fout, {'ok': True})
                elif op == 'bye':
                    _send(fout, {'ok': True})
                    return
                else:
                    _send(fout, {'error': f'unknown op {op}'})
            except (RemoteError, StorageError, OSError, KeyError, ValueError) as e:
                _send(fout, {'error': str(e)})


def _header_of(raw):
    ln = struct.unpack('<I', raw[4:8])[0]
    if ln > 4 << 20:
        raise RemoteError('record header too large')
    h = json.loads(raw[8:8 + ln])
    if not isinstance(h, dict) or not all(is_id(d) for d in h.get('deps', [])):
        raise RemoteError('bad record header')
    return h, 8 + ln


# ------------------------------------------------------------ client side
def parse_url(url):
    """('path', abspath) or ('ssh', host, path)."""
    if url.startswith('ssh://'):
        rest = url[6:]
        host, _, path = rest.partition('/')
        return ('ssh', host, '/' + path)
    if ':' in url and not os.path.exists(url) and not (len(url) > 1 and url[1] == ':'):
        host, path = url.split(':', 1)
        if '/' not in host:
            return ('ssh', host, path)
    return ('path', os.path.abspath(os.path.expanduser(url)))


class Connection:
    def __init__(self, url):
        from .repo import Repo
        kind = parse_url(url)
        self.kind = kind[0]
        if kind[0] == 'path':
            try:
                self.server = Server(Repo(kind[1]))
            except Exception as e:
                raise RemoteError(f'{url}: {e}')
        else:
            ssh = os.environ.get('SERI_SSH', 'ssh')
            remote_cmd = os.environ.get('SERI_REMOTE_COMMAND', 'seri')
            cmd = shlex.split(ssh) + [kind[1], f'{remote_cmd} serve {shlex.quote(kind[2])}']
            self.proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            self.fin, self.fout = self.proc.stdout, self.proc.stdin

    def _ask(self, req):
        _send(self.fout, req)
        resp = _recv(self.fin)
        if 'error' in resp:
            raise RemoteError(resp['error'])
        return resp

    def refs(self):
        info = self.server.refs() if self.kind == 'path' else self._ask({'op': 'refs'})
        from .repo import FORMAT, check_extensions, RepoError
        fmt = info.get('format', FORMAT)                # absent -> 1; present must be exactly the integer 1
        if type(fmt) is not int or fmt != FORMAT:
            raise RemoteError(f'the remote uses repository format {fmt!r}; a newer seri is needed')
        ext = info.get('extensions', {})
        if not isinstance(ext, dict):
            raise RemoteError('the remote sent a bad extensions list')
        try:
            check_extensions(ext)
        except RepoError as e:
            raise RemoteError(f'the remote: {e}')
        if {k.lower(): v for k, v in ext.items()}.get('objectformat', 'sha256') != 'sha256':
            raise RemoteError('the remote uses a different object format')
        return info

    def has(self, ids):
        if not ids:
            return []
        if self.kind == 'path':
            return self.server.has(ids)
        out = []
        for i in range(0, len(ids), 5000):
            out += self._ask({'op': 'has', 'ids': ids[i:i + 5000]})['has']
        return out

    def get(self, ids):
        if self.kind == 'path':
            for i in ids:
                yield self.server.get(i)
            return
        for i in range(0, len(ids), 1000):
            part = ids[i:i + 1000]
            _send(self.fout, {'op': 'get', 'ids': part})
            for _ in part:
                yield _recv_raw(self.fin)

    def put(self, raws):
        if self.kind == 'path':
            self.server.put(list(raws))
            return
        raws = list(raws)
        _send(self.fout, {'op': 'put', 'n': len(raws)})
        for b in raws:
            _send_raw(self.fout, b)
        self.fout.flush()
        resp = _recv(self.fin)
        if 'error' in resp:
            raise RemoteError(resp['error'])

    def update(self, ref, old, new, force=False):
        if self.kind == 'path':
            return self.server.update(ref, old, new, force)
        return self._ask({'op': 'update', 'ref': ref, 'old': old, 'new': new, 'force': force})

    def close(self):
        if self.kind == 'ssh':
            try:
                self._ask({'op': 'bye'})
            except Exception:
                pass
            self.proc.stdin.close()
            self.proc.wait(timeout=30)


# ------------------------------------------------------------ what to send
def missing_objects(src_store, src_obj, tips, other_has):
    """Objects reachable from tips (with delta bases) that the other side lacks, bases before users.

    src_obj(oid) parses an object; other_has(ids) -> [bool]. A commit the other side has is assumed to
    come with everything it needs (every repository keeps whole closures), so the walk stops there."""
    order, seen = [], set()
    frontier = [t for t in tips if t]
    known = {}

    def has_many(ids):
        ask = [i for i in ids if i not in known]
        for i, h in zip(ask, other_has(ask)):
            known[i] = h
        return [known[i] for i in ids]

    # depth-first, children (deps / referenced objects) emitted before the object itself
    stack = [(t, False) for t in frontier]
    while stack:
        oid, done = stack.pop()
        if done:
            order.append(oid)
            continue
        if oid in seen:
            continue
        seen.add(oid)
        if has_many([oid])[0]:
            continue
        stack.append((oid, True))
        h, _ = src_store.header(oid)
        kids = list(h['deps'])
        t = h['type']
        if t in ('commit', 'tree', 'audio', 'tag'):
            o = src_obj(oid)
            if t == 'commit':
                kids += [o['tree']] + o['parents']
            elif t == 'tree':
                kids += [e['id'] for e in o['entries']]
            elif t == 'audio':
                kids += [i for b in o['blocks'] for i in b] + ([o['parts']] if o['parts'] else [])
            else:
                kids.append(o['object'])
        new = [k for k in kids if k not in seen]
        flags = has_many(new) if new else []
        for k, h_ in zip(new, flags):
            if not h_:
                stack.append((k, False))
    return order


# ------------------------------------------------------------ operations on a local repo
def fetch(repo, remote='origin', log=print):
    url = repo.config['remotes'].get(remote)
    if not url:
        raise RemoteError(f'no remote named {remote} (seri remote add {remote} <url>)')
    con = Connection(url)
    try:
        info = con.refs()
        tips = list(info['refs'].values())
        local = repo.store
        need, raws = _fetch_order(con, local, tips)
        Server(repo).put(raws[o] for o in need)                  # checked before anything is kept
        lost = [o for o in need if not local.has(o)]
        if lost:
            raise RemoteError(f'the remote sent records that do not match their ids ({len(lost)})')
        n = len(need)
        for ref, oid in info['refs'].items():
            if ref.startswith('refs/heads/'):
                name = f'refs/remotes/{remote}/{ref[11:]}'
                if repo.read_ref(name) != oid:
                    repo.update_ref(name, oid, f'fetch {remote}')
            elif ref.startswith('refs/tags/') and repo.read_ref(ref) is None:
                repo.update_ref(ref, oid, f'fetch {remote}')
        log(f'  fetched {n} object(s) from {url}')
        return info
    finally:
        con.close()


def _fetch_order(con, local, tips):
    """Ask the remote for objects we lack, walking the remote's graph through `get` (bases first)."""
    cache = {}

    def raw(oid):
        if oid not in cache:
            cache[oid] = next(con.get([oid]))
        return cache[oid]

    order, seen, stack = [], set(), [(t, False) for t in tips]
    while stack:
        oid, done = stack.pop()
        if done:
            order.append(oid)
            continue
        if oid in seen or local.has(oid):
            continue
        seen.add(oid)
        stack.append((oid, True))
        b = raw(oid)
        h, off = _header_of(b)
        kids = list(h['deps'])
        if h['type'] in ('commit', 'tree', 'audio', 'tag'):
            from .storage import zd
            if h['enc'] != 'raw':
                raise RemoteError('structural objects must be raw')
            o = json.loads(zd(b[off:], 64 << 20))
            t = h['type']
            if t == 'commit':
                kids += [o['tree']] + o['parents']
            elif t == 'tree':
                kids += [e['id'] for e in o['entries']]
            elif t == 'audio':
                kids += [i for blk in o['blocks'] for i in blk] + ([o['parts']] if o['parts'] else [])
            else:
                kids.append(o['object'])
        for k in kids:
            if k not in seen and not local.has(k):
                stack.append((k, False))
    return order, cache


def push(repo, remote='origin', branch=None, force=False, tags=False, log=print):
    url = repo.config['remotes'].get(remote)
    if not url:
        raise RemoteError(f'no remote named {remote}')
    name = branch or (repo.head_ref() or '').replace('refs/heads/', '')
    if not name:
        raise RemoteError('not on a branch; name the branch to push')
    single_tag = branch is not None and branch not in repo.refs('heads') and branch in repo.refs('tags')
    tip = None if single_tag else repo.read_ref(f'refs/heads/{name}')
    if not single_tag and not tip:
        raise RemoteError(f'no branch or tag {name}')
    con = Connection(url)
    try:
        info = con.refs()
        updates = []                                         # (ref, old on the remote, new)
        rejected = []
        if tip:
            ref = f'refs/heads/{name}'
            old = info['refs'].get(ref)
            if old != tip:
                if old and not force and (not repo.store.has(old) or old not in repo.ancestors(tip)):
                    raise RemoteError(f'{name}: the remote has commits you do not have (pull first, or push --force)')
                updates.append((ref, old, tip))
        want = repo.refs('tags') if tags else ({name: repo.refs('tags')[name]} if single_tag else {})
        for n, oid in want.items():
            ref, old = f'refs/tags/{n}', info['refs'].get(f'refs/tags/{n}')
            if old == oid:
                continue
            if old and not force:
                rejected.append(n)
                continue
            updates.append((ref, old, oid))
        if not updates:
            log('  Everything up-to-date')
        else:
            need = missing_objects(repo.store, repo.obj, [u[2] for u in updates], con.has)
            con.put(open(repo.store.path(o), 'rb').read() for o in need)
            for ref, old, new in updates:
                con.update(ref, old, new, force)
                if ref.startswith('refs/heads/'):
                    repo.update_ref(f'refs/remotes/{remote}/{name}', new, f'push {remote}')
                log(f'  {ref[5:]}: {(old or "(new)")[:10]} -> {new[:10]}')
            log(f'  sent {len(need)} object(s)')
        if rejected:
            raise RemoteError('rejected (tag already exists on the remote; push --force to replace): '
                              + ', '.join(rejected))
    finally:
        con.close()


def push_delete(repo, remote, name, log=print):
    """git push <remote> --delete <name>: remove a branch or tag on the remote."""
    url = repo.config['remotes'].get(remote)
    if not url:
        raise RemoteError(f'no remote named {remote}')
    con = Connection(url)
    try:
        refs = con.refs()['refs']
        full = (name,) if name.startswith('refs/') else (f'refs/heads/{name}', f'refs/tags/{name}')
        cands = [r for r in full if r in refs]
        if not cands:
            raise RemoteError(f'{name}: no such branch or tag on the remote')
        if len(cands) > 1 and not name.startswith('refs/'):
            raise RemoteError(f'{name} is both a branch and a tag on the remote; name it as refs/heads/{name} '
                              f'or refs/tags/{name}')
        ref = cands[0]
        con.update(ref, refs[ref], None, False)
        if ref.startswith('refs/heads/'):
            repo.delete_ref(f'refs/remotes/{remote}/{ref[11:]}')
        log(f'  - [deleted] {ref[5:]}')
    finally:
        con.close()


def clone(url, dest, log=print):
    from .repo import Repo
    if os.path.exists(dest) and os.listdir(dest):
        raise RemoteError(f'{dest} exists and is not empty')
    os.makedirs(dest, exist_ok=True)
    r = Repo.init(dest)
    pass                                             # init writes no .seriignore
    r.config['remotes'] = {'origin': url if parse_url(url)[0] == 'ssh' else os.path.abspath(url)}
    r.save_config()
    info = fetch(r, 'origin', log)
    head = info.get('head')
    branch = head[11:] if head and head.startswith('refs/heads/') else None
    if branch and f'refs/heads/{branch}' in info['refs']:
        tip = info['refs'][f'refs/heads/{branch}']
        r.update_ref(f'refs/heads/{branch}', tip, f'clone: from {url}')
        r.set_head(f'ref: refs/heads/{branch}', 'clone')
        r.switch_to(tip, force=True)
    log(f'  cloned into {dest}')
    return r


def pull(repo, remote='origin', branch=None, log=print):
    fetch(repo, remote, log)
    branch = branch or (repo.head_ref() or '').replace('refs/heads/', '')
    other = repo.read_ref(f'refs/remotes/{remote}/{branch}')
    if not other:
        raise RemoteError(f'the remote has no branch {branch}')
    if repo.head() is None:
        repo.update_ref(f'refs/heads/{branch}', other, 'pull')
        repo.switch_to(other, force=True)
        return other
    return repo.merge([f'{remote}/{branch}'], log=log)
