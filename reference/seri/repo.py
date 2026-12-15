"""Repository: working folder, index, refs, commits (spec: "参照・作業フォルダ・index", "マージ", "gc").

.seri/
  HEAD            "ref: refs/heads/<branch>" or a commit id (detached)
  config          JSON: repository settings
  index           JSON: what the next commit will contain
  refs/heads/*    branch tips          refs/tags/*   tags
  logs/HEAD, logs/refs/heads/*         reflog: "<old> <new> <unix time> <tz>\\t<message>" per line
  MERGE_HEAD      during a merge: the other commits, one per line
  objects/        records (storage.py)
"""
import datetime
import fnmatch
import getpass
import json
import os
import shutil
import stat
import tempfile
import time
import unicodedata

import numpy as np

from . import audio as A
from . import engine as E
from . import formats as F
from .objects import ObjectError, check, check_name, is_id, parse_json
from .storage import Corrupt, Missing, ObjectStore, StorageError

FORMAT = 1
# [extensions] this seri understands: name (lower case) -> accepted values. Any other extension makes
# the repository unreadable for this seri, which must stop before touching it (like Git's extensions.*).
KNOWN_EXTENSIONS = {'objectformat': {'sha256'}}
DEFAULTS = {'format': FORMAT, 'block_seconds': 30.0, 'carry_seconds': 1.0, 'restart_blocks': 4,
            'margin_seconds': 4.0, 'keyframe_interval': 8, 'effort': 'fast', 'budget_factor': 3.0,
            'merge.sideFiles': True, 'user.name': '', 'user.email': '',
            'gc.reflogExpireDays': 90, 'gc.pruneExpireDays': 14,
            'user.signingKey': '', 'commit.gpgSign': False, 'tag.gpgSign': False, 'gpg.ssh.allowedSignersFile': ''}
IGNORE_INIT = """# seri: files that are never recorded (same syntax as .gitignore)
*.pk
*.reapeaks
*.peak
*.asd
*.tmp
.DS_Store
Thumbs.db
"""


# internal name -> (section, key) in .seri/config (INI, like Git's config)
CONFIG_KEYS = {'format': ('core', 'format'), 'keyframe_interval': ('core', 'keyframeInterval'),
               'effort': ('core', 'effort'), 'budget_factor': ('core', 'budgetFactor'),
               'block_seconds': ('block', 'seconds'), 'carry_seconds': ('block', 'carry'),
               'restart_blocks': ('block', 'restart'), 'margin_seconds': ('block', 'margin'),
               'merge.sideFiles': ('merge', 'sideFiles'), 'user.name': ('user', 'name'),
               'user.email': ('user', 'email'), 'gc.reflogExpireDays': ('gc', 'reflogExpireDays'),
               'gc.pruneExpireDays': ('gc', 'pruneExpireDays'), 'user.signingKey': ('user', 'signingKey'),
               'commit.gpgSign': ('commit', 'gpgSign'), 'tag.gpgSign': ('tag', 'gpgSign'),
               'gpg.ssh.allowedSignersFile': ('gpg "ssh"', 'allowedSignersFile')}
DOTTED = {name if '"' in s else f'{s}.{k}': name for name, (s, k) in CONFIG_KEYS.items()}


def _parse_value(name, text):
    t = type(DEFAULTS[name])
    if t is bool:
        return text.strip().lower() in ('1', 'true', 'yes', 'on')
    return t(text.strip())


def read_config(path):
    import configparser
    cp = configparser.ConfigParser(interpolation=None)
    cp.optionxform = str
    cp.read(path, encoding='utf-8')
    cfg = dict(DEFAULTS)
    for name, (sec, key) in CONFIG_KEYS.items():
        if cp.has_option(sec, key):
            cfg[name] = _parse_value(name, cp.get(sec, key))
    cfg['remotes'] = {}
    cfg['bare'] = cp.getboolean('core', 'bare', fallback=False)
    cfg['extensions'] = {k.lower(): cp.get('extensions', k).strip() for k in cp.options('extensions')} \
        if cp.has_section('extensions') else {}
    for sec in cp.sections():
        if sec.startswith('remote "') and sec.endswith('"') and cp.has_option(sec, 'url'):
            cfg['remotes'][sec[8:-1]] = cp.get(sec, 'url')
    return cfg


def write_config(path, cfg):
    lines, by_sec = [], {}
    for name, (sec, key) in CONFIG_KEYS.items():
        v = cfg.get(name, DEFAULTS[name])
        if name == 'format' or v != DEFAULTS[name]:
            by_sec.setdefault(sec, []).append((key, str(v).lower() if isinstance(v, bool) else str(v)))
    if cfg.get('bare'):
        by_sec.setdefault('core', []).append(('bare', 'true'))
    for sec, items in by_sec.items():
        lines.append(f'[{sec}]')
        lines += [f'\t{k} = {v}' for k, v in items]
    if cfg.get('extensions'):
        lines.append('[extensions]')
        lines += [f'\t{k} = {v}' for k, v in sorted(cfg['extensions'].items())]
    for name, url in sorted((cfg.get('remotes') or {}).items()):
        lines += [f'[remote "{name}"]', f'\turl = {url}']
    open(path + '.tmp', 'w', encoding='utf-8', newline='\n').write('\n'.join(lines) + '\n')
    os.replace(path + '.tmp', path)


class RepoError(Exception):
    pass


def _now():
    t = datetime.datetime.now().astimezone()
    off = t.utcoffset().total_seconds() // 60
    tz = f'{"+" if off >= 0 else "-"}{int(abs(off)) // 60:02d}{int(abs(off)) % 60:02d}'
    return int(t.timestamp()), tz


def check_extensions(ext):
    if ext is None:
        ext = {}
    if not isinstance(ext, dict):
        raise RepoError('bad extensions list')
    for k, v in ext.items():
        if not isinstance(k, str) or not isinstance(v, str):
            raise RepoError('bad extensions list')
        k = k.lower()                                   # names: ASCII case-insensitive; values: exact
        if k not in KNOWN_EXTENSIONS:
            raise RepoError(f"this repository uses the extension '{k}', which this seri does not know; "
                            f'a newer seri is needed')
        if v not in KNOWN_EXTENSIONS[k]:
            raise RepoError(f"this repository uses {k} = {v}, which this seri does not support")


def _nfc(p):
    return unicodedata.normalize('NFC', p)


class Repo:
    def __init__(self, root):
        root = os.path.abspath(root)
        if os.path.isdir(os.path.join(root, '.seri')):
            self.root, self.gitdir = root, os.path.join(root, '.seri')
        elif os.path.exists(os.path.join(root, 'HEAD')) and os.path.isdir(os.path.join(root, 'objects')):
            self.root, self.gitdir = None, root                       # bare repository (no working folder)
        else:
            raise RepoError(f'not an seri repository: {root}')
        self.config = read_config(self._p('config'))
        if self.config['format'] != FORMAT:
            raise RepoError(f'repository format {self.config["format"]} is not supported by this seri')
        check_extensions(self.config['extensions'])
        self.store = ObjectStore(self.gitdir)

    def _p(self, *parts):
        return os.path.join(self.gitdir, *parts)

    # ------------------------------------------------------------ creation
    @staticmethod
    def init(root, bare=False):
        root = os.path.abspath(root)
        g = root if bare else os.path.join(root, '.seri')
        if os.path.exists(os.path.join(g, 'HEAD')):
            raise RepoError(f'already a repository: {root}')
        for d in ('objects', 'refs/heads', 'refs/tags', 'refs/remotes', 'logs/refs/heads'):
            os.makedirs(os.path.join(g, d), exist_ok=True)
        open(os.path.join(g, 'HEAD'), 'w', newline='\n').write('ref: refs/heads/main\n')
        write_config(os.path.join(g, 'config'), {'format': FORMAT, 'bare': bare,
                                                 'extensions': {'objectformat': 'sha256'}})
        return Repo(root)                               # no .seriignore is written (built-in defaults)

    @staticmethod
    def find(start='.'):
        p = os.path.abspath(start)
        while True:
            if os.path.isdir(os.path.join(p, '.seri')):
                return Repo(p)
            up = os.path.dirname(p)
            if up == p:
                raise RepoError('not inside an seri repository (run "seri init")')
            p = up

    def save_config(self):
        write_config(self._p('config'), self.config)

    # ------------------------------------------------------------ objects
    def obj(self, oid, want=None):
        t, c = self.store.read(oid)
        if want and t != want:
            raise RepoError(f'{oid[:12]} is a {t}, not a {want}')
        return check(t, c)

    def commit(self, oid):
        return self.obj(oid, 'commit')

    # ------------------------------------------------------------ refs
    def _ref_file(self, ref):
        if '..' in ref.split('/') or ref.startswith('/') or not ref.startswith('refs/'):
            raise RepoError(f'bad ref {ref}')
        return self._p(*ref.split('/'))

    def read_ref(self, ref):
        p = self._ref_file(ref)
        return open(p).read().strip() if os.path.exists(p) else None

    def head_ref(self):
        h = open(self._p('HEAD')).read().strip()
        return h[5:] if h.startswith('ref: ') else None

    def head(self):
        h = open(self._p('HEAD')).read().strip()
        return self.read_ref(h[5:]) if h.startswith('ref: ') else h

    def _log(self, name, old, new, msg):
        p = self._p('logs', *name.split('/'))
        os.makedirs(os.path.dirname(p), exist_ok=True)
        t, tz = _now()
        with open(p, 'a', encoding='utf-8', newline='\n') as f:
            f.write(f'{old or "0" * 64} {new or "0" * 64} {t} {tz}\t{msg}\n')

    def update_ref(self, ref, new, msg):
        old = self.read_ref(ref)
        p = self._ref_file(ref)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        tmp = os.path.join(os.path.dirname(p), '.' + os.path.basename(p) + '.tmp')
        with open(tmp, 'w', newline='\n') as f:          # refs end in exactly one LF on every system
            f.write(new + '\n')
        os.replace(tmp, p)
        self._log(ref, old, new, msg)

    @staticmethod
    def check_ref_name(name, what='name'):
        """Branch and tag names follow git check-ref-format (plus: no leading '-')."""
        bad = (not name or name == '@' or name.startswith(('-', '/')) or name.endswith(('/', '.', '.lock'))
               or '..' in name or '//' in name or '@{' in name
               or any(c in name for c in ' ~^:?*[\\') or any(ord(c) < 32 or ord(c) == 127 for c in name)
               or any(part.startswith('.') or part.endswith('.lock') for part in name.split('/')))
        if bad:
            raise RepoError(f"'{name}' is not a valid {what}")

    def delete_ref(self, ref):
        p = self._ref_file(ref)
        if os.path.exists(p):
            os.remove(p)

    def set_head(self, target, msg):
        old = self.head()
        open(self._p('HEAD.tmp'), 'w', newline='\n').write(target + '\n')
        os.replace(self._p('HEAD.tmp'), self._p('HEAD'))
        self._log('HEAD', old, self.head(), msg)

    def move_head(self, new, msg):
        """Advance the current branch (or the detached HEAD) to new."""
        old = self.head()
        ref = self.head_ref()
        if ref:
            self.update_ref(ref, new, msg)
        else:
            open(self._p('HEAD'), 'w', newline='\n').write(new + '\n')
        self._log('HEAD', old, new, msg)

    def refs(self, kind='heads'):
        d = self._p('refs', kind)
        if not os.path.isdir(d):
            return {}
        out = {}
        for dp, _, fs in os.walk(d):
            for f in fs:
                if not f.startswith('.'):          # temporary files start with a dot; ref names never do
                    full = os.path.join(dp, f)
                    out[os.path.relpath(full, d).replace(os.sep, '/')] = open(full).read().strip()
        return dict(sorted(out.items()))

    def resolve(self, rev):
        """HEAD, branch, tag, full or abbreviated commit id, followed by ~N / ^N steps."""
        import re
        m = re.match(r'^(.*?)((?:[~^]\d*)*)$', rev or 'HEAD')
        name, steps = m.group(1) or 'HEAD', m.group(2)
        if name == 'HEAD':
            oid = self.head()
        elif name in self.refs('heads'):
            oid = self.refs('heads')[name]
        elif name in self.refs('tags'):
            oid = self.refs('tags')[name]
        elif name in self.refs('remotes'):
            oid = self.refs('remotes')[name]
        else:
            if len(name) < 4 or any(c not in '0123456789abcdef' for c in name):
                raise RepoError(f'unknown revision {name!r}')
            matches = [o for o in self.store.ids() if o.startswith(name) and self.store.type_of(o) in ('commit', 'tag')]
            if len(matches) != 1:
                raise RepoError(f'unknown or ambiguous revision {name!r}')
            oid = matches[0]
        if oid is None:
            raise RepoError('no commits yet')
        while self.store.type_of(oid) == 'tag':
            oid = self.obj(oid, 'tag')['object']
        for st in re.findall(r'[~^]\d*', steps):
            n = int(st[1:] or 1)
            c = self.commit(oid)
            if st[0] == '~':
                for _ in range(n):
                    if not c['parents']:
                        raise RepoError(f'{rev}: history is shorter')
                    oid = c['parents'][0]
                    c = self.commit(oid)
            else:
                if n == 0:
                    continue
                if len(c['parents']) < n:
                    raise RepoError(f'{rev}: no parent {n}')
                oid = c['parents'][n - 1]
        return oid

    # ------------------------------------------------------------ trees
    def flatten(self, tree_id, prefix=''):
        """{path: {kind, id, exec}} for a tree."""
        out = {}
        for e in self.obj(tree_id, 'tree')['entries']:
            p = prefix + e['name']
            if e['kind'] == 'tree':
                out.update(self.flatten(e['id'], p + '/'))
            else:
                out[p] = {'kind': e['kind'], 'id': e['id'], 'exec': e['exec']}
        return out

    def commit_files(self, cid):
        return self.flatten(self.commit(cid)['tree']) if cid else {}

    def write_tree(self, files):
        """Build tree objects from {path: {kind, id, exec}}; returns the root tree id."""
        def build(items):
            groups, entries = {}, []
            for path, e in items.items():
                head, _, rest = path.partition('/')
                if rest:
                    groups.setdefault(head, {})[rest] = e
                else:
                    entries.append({'name': head, 'kind': e['kind'], 'id': e['id'], 'exec': e['exec']})
            for name, sub in groups.items():
                entries.append({'name': name, 'kind': 'tree', 'id': build(sub), 'exec': False})
            entries.sort(key=lambda e: e['name'].encode())
            return self.store.put_json('tree', {'entries': entries})
        return build(files)

    # ------------------------------------------------------------ index
    def read_index(self):
        if self.root is None:
            return {}
        p = self._p('index')
        if not os.path.exists(p):
            return {}
        d = json.load(open(p, encoding='utf-8'))
        return d['entries']

    def write_index(self, entries):
        p = self._p('index')
        json.dump({'version': 1, 'entries': dict(sorted(entries.items()))}, open(p + '.tmp', 'w', encoding='utf-8', newline='\n'),
                  ensure_ascii=False)
        os.replace(p + '.tmp', p)

    def index_files(self, idx=None):
        idx = self.read_index() if idx is None else idx
        return {p: {'kind': e['kind'], 'id': e['id'], 'exec': e['exec']} for p, e in idx.items()}

    # ------------------------------------------------------------ working folder
    def _rules(self, name):
        rules = []
        p = os.path.join(self.root, name)
        if os.path.exists(p):
            for line in open(p, encoding='utf-8'):
                line = line.rstrip('\n')
                if line.strip() and not line.lstrip().startswith('#'):
                    rules.append(line.strip())
        return rules

    def ignored(self, path, is_dir=False):
        res = False
        defaults = [l for l in IGNORE_INIT.splitlines() if l and not l.startswith('#')]
        for r in defaults + self._rules('.seriignore'):
            neg = r.startswith('!')
            pat = r[1:] if neg else r
            dir_only = pat.endswith('/')
            pat = pat.rstrip('/')
            if dir_only and not is_dir:
                # a file below an ignored directory is handled when walking
                continue
            if pat.startswith('/') or '/' in pat:
                hit = fnmatch.fnmatchcase(path, pat.lstrip('/'))
            else:
                hit = fnmatch.fnmatchcase(os.path.basename(path), pat)
            if hit:
                res = not neg
        return res

    def attrs(self, path):
        out = {}
        for r in self._rules('.seriattributes'):
            parts = r.split()
            pat, al = parts[0], parts[1:]
            hit = fnmatch.fnmatchcase(path if '/' in pat else os.path.basename(path), pat.lstrip('/'))
            if hit:
                for a in al:
                    if a.startswith('-'):
                        out[a[1:]] = False
                    else:
                        out[a] = True
        return out

    def walk(self):
        """Paths (relative, '/'-separated, NFC) of files in the working folder that are not ignored."""
        out = []
        for dp, dns, fns in os.walk(self.root):
            rel = os.path.relpath(dp, self.root).replace(os.sep, '/')
            rel = '' if rel == '.' else rel + '/'
            dns[:] = sorted(d for d in dns if d != '.seri' and not self.ignored(_nfc(rel + d), True))
            for f in sorted(fns):
                p = _nfc(rel + f)
                if not self.ignored(p) and not f.endswith('.seri-tmp'):
                    out.append(p)
        return out

    def abspath(self, rel):
        return os.path.join(self.root, *rel.split('/'))

    def rel(self, path):
        r = os.path.relpath(os.path.abspath(path), self.root).replace(os.sep, '/')
        if r.startswith('..'):
            raise RepoError(f'{path} is outside the repository')
        return _nfc('' if r == '.' else r)

    def _stat(self, rel):
        st = os.stat(self.abspath(rel))
        return {'size': st.st_size, 'mtime_ns': st.st_mtime_ns, 'exec': bool(st.st_mode & stat.S_IXUSR)}

    def file_changed(self, rel, e):
        """Does the working file differ from index entry e? (size + mtime first, then sha256)"""
        p = self.abspath(rel)
        if not os.path.isfile(p):
            return True
        st = self._stat(rel)
        if st['size'] == e['size'] and st['mtime_ns'] == e['mtime_ns']:
            return False
        if st['size'] != e['size']:
            return True
        return F._file_sha(p) != e['sha256']

    # ------------------------------------------------------- content equality (spec B.6 「内容の同一性」)
    def content_key(self, e):
        """(contract, value) of what a tree/index entry gives back when restored:
        ('bytes', (size, sha256 of the file bytes)) or ('samples', sha256 of the canonical PCM).
        Values come from decoding (cached per id in this process), never from a declared hash alone."""
        cache = self.__dict__.setdefault('_ckeys', {})
        k = (e['kind'], e['id'])
        if k in cache:
            return cache[k]
        if e['kind'] == 'blob':
            data = self.store.read(e['id'])[1]
            v = ('bytes', (len(data), F.sha256(data)))
        elif e['kind'] == 'audio':
            a = self.obj(e['id'], 'audio')
            if a['file']['exact'] == 'bytes':
                import tempfile
                fd, tmp = tempfile.mkstemp(dir=self.gitdir)
                os.close(fd)
                try:
                    sha = A.write_file(self.store, a, tmp)
                    size = os.path.getsize(tmp)
                finally:
                    os.remove(tmp)
                if sha != a['file']['sha256'] or size != a['file']['size']:
                    raise RepoError(f'{e["id"][:10]}: restored file does not match its record')
                v = ('bytes', (size, sha))
            else:
                import hashlib
                f = a['format']
                h = hashlib.sha256(f"{f['rate']} {f['sample']} {f['bits']} {f['channels']} {a['frames']}\0".encode())
                for chans in A.iter_blocks(self.store, a):
                    inter = np.stack([np.asarray(c, np.int64) for c in chans], 1)
                    h.update(inter.astype('<i8').tobytes())
                v = ('samples', h.hexdigest())
        else:
            raise RepoError(f'cannot compare an entry of unknown kind {e["kind"]!r}')
        cache[k] = v
        return v

    def same_content(self, a, b):
        """True if two entries (or None) restore to the same thing under the same contract.
        Same kind and id is always the same; bytes and samples are never compared with each other."""
        if a is None or b is None:
            return a is None and b is None
        if a['kind'] == b['kind'] and a['id'] == b['id']:
            return True
        return self.content_key(a) == self.content_key(b)

    def change_of(self, old, new):
        """None (no change), 'renormalized' (same content, other representation), or a real change."""
        if old is None and new is None:
            return None
        if old is None:
            return 'new file'
        if new is None:
            return 'deleted'
        if self.same_content(old, new):
            if bool(old.get('exec')) != bool(new.get('exec')):
                return 'mode changed'
            return None if (old['kind'], old['id']) == (new['kind'], new['id']) else 'renormalized'
        return 'modified'

    # ------------------------------------------------------------ add
    def _refs_for(self, rel, base_files, idx):
        """Stored audio objects to try as delta bases for a new version of rel."""
        refs = []
        for label, files in (('previous', base_files), ('staged', self.index_files(idx))):
            e = files.get(rel)
            if e and e['kind'] == 'audio' and all(r.a is not None for r in refs):
                a = self.obj(e['id'], 'audio')
                if not any(r.a == a for r in refs):
                    refs.append(A.Reference(f'{label} {rel}', self.store, a))
        if not refs:                                  # a new file: other audio of the last commit
            seen = set()
            for p, e in base_files.items():
                if e['kind'] != 'audio' or p == rel:
                    continue
                a = self.obj(e['id'], 'audio')
                key = str(a['blocks'])
                if key in seen:
                    continue                          # same samples as one already chosen (e.g. WAV + FLAC)
                seen.add(key)
                refs.append(A.Reference(p, self.store, a))
                if len(refs) == 2:
                    break
        return refs[:2]

    def add(self, paths, log=print, renormalize=False, **opts):
        cfg = dict(self.config)
        cfg.update({k: v for k, v in opts.items() if v is not None})
        E.SETTINGS['effort'] = cfg['effort']
        idx = self.read_index()
        head = self.head()
        base_files = self.commit_files(head)
        todo = set()
        for p in paths:
            r = self.rel(p)
            if os.path.isdir(self.abspath(r)):
                todo |= {f for f in self.walk() if r == '' or f.startswith(r + '/')}
                todo |= {f for f in idx if (r == '' or f.startswith(r + '/')) and not os.path.exists(self.abspath(f))}
            elif os.path.isfile(self.abspath(r)):
                if self.ignored(r):
                    log(f'  {r}: ignored by .seriignore (skipped)')
                    continue
                todo.add(r)
            elif r in idx:
                todo.add(r)
            else:
                raise RepoError(f'no such file: {p}')
        for r in sorted(todo):
            if not os.path.exists(self.abspath(r)):
                idx.pop(r, None)
                log(f'  removed {r}')
                continue
            for part in r.split('/'):
                check_name(part)
            if r in idx and not self.file_changed(r, idx[r]) and not renormalize:
                continue                                # same content: keep how it is stored now
            new = self._add_file(r, base_files, idx, cfg, log)
            old = idx.get(r)
            if old and not renormalize and old.get('id') != new['id'] and old['kind'] in ('blob', 'audio') \
                    and self.same_content(old, new):
                new = dict(new, kind=old['kind'], id=old['id'])   # e.g. only .seriattributes changed
            idx[r] = new
            self.write_index(idx)
        self.write_index(idx)

    def _add_file(self, r, base_files, idx, cfg, log):
        p = self.abspath(r)
        st = self._stat(r)
        try:
            return self._add_file_inner(r, p, st, base_files, idx, cfg, log)
        finally:
            st2 = self._stat(r) if os.path.exists(p) else None
            if st2 is None or st2['size'] != st['size'] or st2['mtime_ns'] != st['mtime_ns']:
                raise RepoError(f'{r}: the file changed while it was being read (is it still being written?); '
                                'not recorded')

    def _add_file_inner(self, r, p, st, base_files, idx, cfg, log):
        at = self.attrs(r)
        src = None
        if at.get('audio', True):
            # FLAC is kept byte for byte (a blob) unless .seriattributes asks for 'samples' (spec B.10.6)
            src = F.Source(p, exact_bytes=at.get('exact-bytes', False) or not at.get('samples', False))
            if not src.has_samples:
                src = None
        if src is None:
            data = open(p, 'rb').read()
            prev = base_files.get(r) or self.index_files(idx).get(r)
            oid = self.store.put_blob(data, prev['id'] if prev and prev['kind'] == 'blob' else None)
            log(f'  {r}: file, {len(data):,} bytes')
            kind = 'blob'
            sha = F.sha256(data)
        else:
            log(f'  {r}: {src.meta["codec"]}, {src.channels} ch, {src.rate} Hz, {src.frames / src.rate:.1f} s')
            obj, n = A.build(self.store, src, self._refs_for(r, base_files, idx), cfg, log)
            oid = self.store.put_json('audio', obj)
            kind = 'audio'
            sha = src.meta['file_sha256']
            log(f'    stored {n:,} bytes of samples for a {st["size"]:,}-byte file')
        return {'kind': kind, 'id': oid, 'exec': st['exec'], 'size': st['size'], 'mtime_ns': st['mtime_ns'],
                'sha256': sha}

    def rm(self, paths, cached=False):
        idx = self.read_index()
        for p in paths:
            r = self.rel(p)
            hit = [f for f in idx if f == r or f.startswith(r + '/')]
            if not hit:
                raise RepoError(f'{p} is not tracked')
            for f in hit:
                del idx[f]
                if not cached and os.path.exists(self.abspath(f)):
                    os.remove(self.abspath(f))
        self.write_index(idx)

    def mv(self, src, dst):
        idx = self.read_index()
        s, d = self.rel(src), self.rel(dst)
        if s not in idx:
            raise RepoError(f'{src} is not tracked')
        if os.path.exists(self.abspath(d)):
            raise RepoError(f'{dst} already exists')
        os.makedirs(os.path.dirname(self.abspath(d)) or '.', exist_ok=True)
        os.rename(self.abspath(s), self.abspath(d))
        idx[d] = idx.pop(s)
        self.write_index(idx)

    # ------------------------------------------------------------ status
    def status(self):
        idx = self.read_index()
        head_files = self.commit_files(self.head())
        staged, unstaged, untracked = [], [], []
        for p in sorted(set(head_files) | set(idx)):
            h, i = head_files.get(p), idx.get(p)
            if h and not i:
                staged.append(('deleted', p))
            elif i and not h:
                staged.append(('new file', p))
            else:
                c = self.change_of(h, i)
                if c:
                    staged.append((c, p))
        for p, e in sorted(idx.items()):
            if not os.path.exists(self.abspath(p)):
                unstaged.append(('deleted', p))
            elif self.file_changed(p, e):
                unstaged.append(('modified', p))
        tracked = set(idx)
        side = set()
        for p, e in idx.items():
            stem, ext = os.path.splitext(p)
            side |= {f'{stem}~{n}{ext}' for n in (e.get('sides') or {}) if n != 'ours'}
        untracked = [p for p in self.walk() if p not in tracked and p not in side]
        self.side_files = sorted(f for f in side if os.path.exists(self.abspath(f)))
        return staged, unstaged, untracked

    # ------------------------------------------------------------ commit
    def person(self, author=None):
        t, tz = _now()
        name = self.config['user.name'] or os.environ.get('SERI_AUTHOR_NAME') or getpass.getuser()
        email = self.config['user.email'] or os.environ.get('SERI_AUTHOR_EMAIL') or ''
        if author:
            if '<' in author:
                name, email = author.split('<', 1)
                name, email = name.strip(), email.rstrip('>').strip()
            else:
                name = author
        return {'name': name, 'email': email, 'time': t, 'tz': tz}

    def make_sig(self, obj):
        from . import sign as SG
        from .objects import canonical_json
        key = self.config['user.signingKey']
        if not key:
            raise RepoError('set user.signingKey to the path of an SSH private key to sign')
        try:
            return {'format': 'ssh', 'value': SG.sign(canonical_json(obj), os.path.expanduser(key))}
        except SG.SignError as e:
            raise RepoError(str(e))

    def verify_sig(self, oid):
        """(ok, text) for the signature of a commit or tag."""
        from . import sign as SG
        from .objects import canonical_json
        o = dict(self.obj(oid))
        s = o.pop('sig', None)
        if s is None:
            return False, 'no signature'
        if s['format'] != 'ssh':
            return False, f"signature format '{s['format']}' is not supported by this seri"
        who = o.get('committer') or o.get('tagger') or {}
        allowed = self.config['gpg.ssh.allowedSignersFile']
        try:
            return SG.verify(canonical_json(o), s['value'], os.path.expanduser(allowed) if allowed else '',
                             who.get('email', ''))
        except SG.SignError as e:
            return False, str(e)

    def merge_heads(self):
        p = self._p('MERGE_HEAD')
        return [l.strip() for l in open(p) if l.strip()] if os.path.exists(p) else []

    def do_commit(self, message, software='', author=None, allow_empty=False, sign=None):
        idx = self.read_index()
        conflicts = [p for p, e in idx.items() if e.get('conflict')]
        if conflicts:
            raise RepoError('unresolved conflicts: ' + ', '.join(conflicts))
        tree = self.write_tree(self.index_files(idx))
        head = self.head()
        parents = ([head] if head else []) + self.merge_heads()
        if head and not allow_empty and not self.merge_heads() and self.commit(head)['tree'] == tree:
            raise RepoError('nothing to commit')
        c = {'tree': tree, 'parents': parents, 'author': self.person(author), 'committer': self.person(),
             'software': software, 'message': message}
        if sign or (sign is None and self.config['commit.gpgSign']):
            c['sig'] = self.make_sig(c)
        cid = self.store.put_json('commit', c)
        kind = 'merge' if len(parents) > 1 else ('commit (initial)' if not parents else 'commit')
        self.move_head(cid, f'{kind}: {message.splitlines()[0] if message else ""}')
        for f in ('MERGE_HEAD', 'MERGE_MSG'):
            if os.path.exists(self._p(f)):
                os.remove(self._p(f))
        self._clean_side_files()
        return cid, c

    # ------------------------------------------------------------ checkout
    def write_entry(self, rel, e, verify=True):
        """Write a tree/index entry to the working folder; returns its index entry."""
        p = self.abspath(rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        tmp = p + '.seri-tmp'
        try:
            if e['kind'] == 'blob':
                data = self.store.read(e['id'])[1]
                open(tmp, 'wb').write(data)
                sha = F.sha256(data)
            else:
                a = self.obj(e['id'], 'audio')
                sha = A.write_file(self.store, a, tmp)
                if verify and a['file']['exact'] == 'bytes' and sha != a['file']['sha256']:
                    raise Corrupt(f'{rel}: rebuilt file does not match the original')
            if e.get('exec'):
                os.chmod(tmp, os.stat(tmp).st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
            os.replace(tmp, p)
        finally:
            if os.path.exists(tmp):
                os.remove(tmp)
        st = self._stat(rel)
        return {'kind': e['kind'], 'id': e['id'], 'exec': e.get('exec', False), 'size': st['size'],
                'mtime_ns': st['mtime_ns'], 'sha256': sha}

    def restore(self, paths, source=None, staged=False, worktree=True):
        """seri restore [--source REV] [--staged] PATHS"""
        idx = self.read_index()
        src_files = self.commit_files(self.resolve(source)) if source else None
        head_files = self.commit_files(self.head())
        for p in paths:
            r = self.rel(p)
            if staged:
                pool = src_files if src_files is not None else head_files
            else:
                pool = src_files if src_files is not None else self.index_files(idx)
            hit = {f: e for f, e in pool.items() if f == r or f.startswith(r + '/') or r == ''}
            if not hit and r not in idx:
                raise RepoError(f'{p}: not in the {"commit" if source else "index"}')
            if staged:
                for f in [f for f in idx if f == r or f.startswith(r + '/') or r == '']:
                    if f not in hit:
                        del idx[f]
                for f, e in hit.items():
                    old = idx.get(f)
                    idx[f] = dict(e, size=-1, mtime_ns=0, sha256='') if not old or old['id'] != e['id'] else old
            if worktree:
                for f, e in hit.items():
                    ne = self.write_entry(f, e)
                    if not staged and src_files is None:
                        idx[f] = ne
        self.write_index(idx)

    def _dirty(self):
        staged, unstaged, _ = self.status()
        return staged + unstaged

    def switch_to(self, target_commit, files_from=None, force=False):
        """Make the working folder and index match a commit's tree."""
        if not force and self._dirty():
            raise RepoError('you have uncommitted changes; commit them or use --force')
        old = self.read_index()
        new_files = self.commit_files(target_commit)
        for p in old:
            if p not in new_files and os.path.exists(self.abspath(p)):
                os.remove(self.abspath(p))
                self._prune_dirs(p)
        idx = {}
        for p, e in new_files.items():
            o = old.get(p)
            if o and o['id'] == e['id'] and os.path.exists(self.abspath(p)) and not self.file_changed(p, o):
                idx[p] = o
            else:
                idx[p] = self.write_entry(p, e)
        self.write_index(idx)

    def _prune_dirs(self, rel):
        d = os.path.dirname(self.abspath(rel))
        while d != self.root and os.path.isdir(d) and not os.listdir(d):
            os.rmdir(d)
            d = os.path.dirname(d)

    def switch(self, name, create=False, force=False, start=None):
        heads = self.refs('heads')
        if create:
            if name in heads:
                raise RepoError(f'branch {name} already exists')
            base = self.resolve(start) if start else self.head()
            if base:
                self.update_ref(f'refs/heads/{name}', base, f'branch: created from {start or "HEAD"}')
            self.set_head(f'ref: refs/heads/{name}', f'switch: to {name}')
            if base and base != self.head():
                self.switch_to(base, force=force)
            return
        if name not in heads:
            raise RepoError(f'no branch {name} (use -c to create it)')
        target = heads[name]
        if target != self.head():
            self.switch_to(target, force=force)
        self.set_head(f'ref: refs/heads/{name}', f'switch: moving to {name}')

    def checkout_detached(self, rev, force=False):
        cid = self.resolve(rev)
        self.switch_to(cid, force=force)
        self.set_head(cid, f'checkout: moving to {rev}')

    # ------------------------------------------------------------ history
    def ancestors(self, cid):
        seen, stack = set(), [cid]
        while stack:
            c = stack.pop()
            if c in seen:
                continue
            seen.add(c)
            stack.extend(self.commit(c)['parents'])
        return seen

    def merge_base(self, a, b):
        anc_a = self.ancestors(a)
        common = [c for c in self.ancestors(b) if c in anc_a]
        # best common ancestors: those that are not ancestors of another common one
        best = [c for c in common if not any(c != d and c in self.ancestors(d) for d in common)]
        return best[0] if best else None

    def log_iter(self, start, all_parents=True):
        seen, todo = set(), [start]
        out = []
        while todo:
            todo.sort(key=lambda c: self.commit(c)['committer']['time'])
            c = todo.pop()
            if c in seen:
                continue
            seen.add(c)
            cc = self.commit(c)
            out.append((c, cc))
            todo.extend(cc['parents'] if all_parents else cc['parents'][:1])
        return out

    # ------------------------------------------------------------ merge
    def merge(self, revs, strategy=None, message=None, log=print):
        head = self.head()
        if not head:
            raise RepoError('nothing to merge into yet')
        if self.merge_heads():
            raise RepoError('a merge is already in progress (commit or "seri merge --abort")')
        if self._dirty():
            raise RepoError('you have uncommitted changes; commit them first')
        others = [self.resolve(r) for r in revs]
        others = [o for o in others if o not in self.ancestors(head)]
        if not others:
            log('Already up to date.')
            return None
        if len(others) == 1 and head in self.ancestors(others[0]) and strategy is None:
            self.switch_to(others[0])
            self.move_head(others[0], f'merge {revs[0]}: Fast-forward')
            log(f'Fast-forward to {others[0][:10]}')
            return others[0]
        cur = self.commit_files(head)
        result = dict(cur)
        conflicts = {}
        if strategy != 'ours':
            sides_all = []
            for name, o in zip(revs, others):
                base = self.merge_base(head, o)
                sides_all.append((name, self.commit_files(base), self.commit_files(o)))
            paths = set(cur).union(*[set(bf) | set(of) for _, bf, of in sides_all])
            # spec B.6: a side that only re-stored the same content (blob <-> audio, other block lengths)
            # did not change it. Equal content on both sides is not a conflict; exec counts as a change.
            real = lambda b, t: self.change_of(b, t) not in (None, 'renormalized')
            for p in sorted(paths):
                changed = {}
                ours_changed = False
                for name, bf, of in sides_all:
                    b, t = bf.get(p), of.get(p)
                    if real(b, t) and not (self.same_content(t, cur.get(p)) and
                                           bool((t or {}).get('exec')) == bool((cur.get(p) or {}).get('exec'))):
                        changed[name] = (b, t)
                    if real(b, cur.get(p)):
                        ours_changed = True
                if not changed:
                    continue
                versions = []
                for _, t in changed.values():
                    if not any(self.same_content(t, v) and bool((t or {}).get('exec')) == bool((v or {}).get('exec'))
                               for v in versions):
                        versions.append(t)
                if not ours_changed and len(versions) == 1:
                    t = next(iter(changed.values()))[1]
                    if t:
                        result[p] = t                         # only one side changed it
                    else:
                        result.pop(p, None)
                    continue
                r = result.get(p)
                merged_ok = r is not None and r['kind'] == 'blob'
                for name, (b, t) in changed.items():
                    if not merged_ok:
                        break
                    if not (b and t and b['kind'] == t['kind'] == 'blob'):
                        merged_ok = False
                        break
                    m = self._merge_text(b['id'], r['id'], t['id'])
                    if m is None:
                        merged_ok = False
                        break
                    r = {'kind': 'blob', 'id': self.store.put_blob(m), 'exec': r['exec']}
                if merged_ok:
                    result[p] = r
                    continue
                conflicts[p] = {'ours': cur.get(p)}
                conflicts[p].update({name: t for name, (b, t) in changed.items()})
        idx = {}
        for p, e in result.items():
            idx[p] = self.write_entry(p, e) if (cur.get(p) or {}).get('id') != e['id'] or \
                not os.path.exists(self.abspath(p)) else self.read_index().get(p) or self.write_entry(p, e)
        for p in cur:
            if p not in result and os.path.exists(self.abspath(p)):
                os.remove(self.abspath(p))
        for p, sides in conflicts.items():
            if p in idx:
                idx[p]['conflict'] = True
            else:
                ours = sides['ours']
                idx[p] = {'kind': 'blob', 'id': '0' * 64, 'exec': False, 'size': -1, 'mtime_ns': 0, 'sha256': '',
                          'conflict': True}
            idx[p]['sides'] = {k: v for k, v in sides.items()}
            if self.config['merge.sideFiles']:
                stem, ext = os.path.splitext(p)
                for name, e in sides.items():
                    if e and name != 'ours':
                        self.write_entry(f'{stem}~{name}{ext}', e, verify=True)
        self.write_index(idx)
        open(self._p('MERGE_HEAD'), 'w', newline='\n').write(''.join(o + '\n' for o in others))
        msg = message or f'Merge {", ".join(revs)}'
        open(self._p('MERGE_MSG'), 'w', encoding='utf-8').write(msg)
        if conflicts:
            for p in conflicts:
                log(f'CONFLICT: {p} was changed differently on {", ".join(n for n in conflicts[p] if n != "ours")}')
            log('Choose with "seri checkout --ours|--theirs=<branch> <path>" or "seri add" a new export, then commit.')
            return None
        cid, _ = self.do_commit(msg)
        return cid

    def _merge_text(self, b, o, t):
        """Line-based three-way merge (non-overlapping changes); None if the changes overlap or not text."""
        import difflib
        try:
            B, O, T = (self.store.read(x)[1].decode('utf-8').splitlines(True) for x in (b, o, t))
        except UnicodeDecodeError:
            return None

        def changes(new):
            sm = difflib.SequenceMatcher(None, B, new, autojunk=False)
            return [(i1, i2, new[j1:j2]) for tag, i1, i2, j1, j2 in sm.get_opcodes() if tag != 'equal']
        co, ct = changes(O), changes(T)
        for a1, a2, _ in co:
            for b1, b2, _ in ct:
                if a1 < b2 and b1 < a2 or (a1 == a2 == b1 == b2) or (a1 == b1):
                    return None
        out, pos = [], 0
        for i1, i2, rep in sorted(co + ct, key=lambda c: c[0]):
            out += B[pos:i1] + rep
            pos = i2
        out += B[pos:]
        return ''.join(out).encode('utf-8')

    def resolve_conflict(self, paths, side):
        """seri checkout --ours / --theirs=<branch> <paths>"""
        idx = self.read_index()
        for p in paths:
            r = self.rel(p)
            e = idx.get(r)
            if not e or not e.get('conflict'):
                raise RepoError(f'{p} is not in conflict')
            sides = e['sides']
            if side not in sides:
                raise RepoError(f'{p}: no side named {side} (choose from {", ".join(sides)})')
            chosen = sides[side]
            if chosen is None:
                del idx[r]
                if os.path.exists(self.abspath(r)):
                    os.remove(self.abspath(r))
            else:
                idx[r] = self.write_entry(r, chosen)
            self._clean_side_files(r)
        self.write_index(idx)

    def _clean_side_files(self, only=None):
        idx = self.read_index()
        for p, e in list(idx.items()):
            if only and p != only:
                continue
            if 'sides' in e and (only or not e.get('conflict')):
                stem, ext = os.path.splitext(p)
                for name in e['sides']:
                    f = self.abspath(f'{stem}~{name}{ext}')
                    if name != 'ours' and os.path.exists(f):
                        os.remove(f)
                if not e.get('conflict') or only:
                    e.pop('sides', None)
                    e.pop('conflict', None)
        self.write_index(idx)

    def merge_abort(self):
        if not self.merge_heads():
            raise RepoError('no merge in progress')
        idx = self.read_index()
        for p, e in idx.items():
            if 'sides' in e:
                stem, ext = os.path.splitext(p)
                for name in e['sides']:
                    f = self.abspath(f'{stem}~{name}{ext}')
                    if name != 'ours' and os.path.exists(f):
                        os.remove(f)
        for f in ('MERGE_HEAD', 'MERGE_MSG'):
            os.remove(self._p(f)) if os.path.exists(self._p(f)) else None
        self.switch_to(self.head(), force=True)

    # ------------------------------------------------------------ gc / fsck
    def reachable(self, expire_days=None):
        """Every object needed by the refs, HEAD, index and recent reflog entries,
        including the bases that stored deltas depend on."""
        expire_days = self.config['gc.reflogExpireDays'] if expire_days is None else expire_days
        roots = set(self.refs('heads').values()) | set(self.refs('tags').values()) | set(self.refs('remotes').values())
        if self.head():
            roots.add(self.head())
        roots |= set(self.merge_heads())
        cutoff = time.time() - expire_days * 86400
        for dp, _, fs in os.walk(self._p('logs')):
            for f in fs:
                for line in open(os.path.join(dp, f), encoding='utf-8'):
                    parts = line.split('\t')[0].split()
                    if len(parts) >= 3 and int(parts[2]) >= cutoff:
                        roots |= {x for x in parts[:2] if x != '0' * 64}
        live, stack = set(), [r for r in roots if self.store.has(r)]
        for e in self.read_index().values():
            for oid in [e['id']] + [s['id'] for s in (e.get('sides') or {}).values() if s]:
                if self.store.has(oid):
                    stack.append(oid)
        while stack:
            oid = stack.pop()
            if oid in live:
                continue
            live.add(oid)
            h, _ = self.store.header(oid)
            stack.extend(h['deps'])                              # delta / bindelta bases
            t = h['type']
            if t in ('commit', 'tree', 'audio', 'tag'):
                o = self.obj(oid)
                if t == 'commit':
                    stack += [o['tree']] + o['parents']
                elif t == 'tree':
                    stack += [e['id'] for e in o['entries']]
                elif t == 'audio':
                    stack += [i for b in o['blocks'] for i in b] + ([o['parts']] if o['parts'] else [])
                else:
                    stack.append(o['object'])
        return live

    def gc(self, log=print, prune_days=None):
        prune_days = self.config['gc.pruneExpireDays'] if prune_days is None else prune_days
        live = self.reachable()
        unknown = []
        for oid in self.store.ids():                             # spec B.7: understand everything first
            try:
                h, _ = self.store.header(oid)
                t, c = self.store.read(oid)
                if t not in ('blob', 'pcm', 'audio', 'tree', 'commit', 'tag'):
                    raise ObjectError(f'unknown object type {t!r}')
                if t == 'audio':
                    A.check_audio(json.loads(c))
                elif t != 'blob':
                    check(t, c)
            except (StorageError, ObjectError, ValueError) as e:
                unknown.append(f'{oid[:10]} ({e})')
        if unknown:
            raise RepoError('gc stopped before deleting anything: these objects cannot be read by this seri '
                            '(a newer seri may be needed): ' + ', '.join(unknown[:10]) +
                            (f' and {len(unknown) - 10} more' if len(unknown) > 10 else ''))
        cutoff = time.time() - prune_days * 86400
        removed = freed = 0
        for oid in list(self.store.ids()):
            if oid in live:
                continue
            p = self.store.path(oid)
            if os.path.getmtime(p) < cutoff:
                freed += os.path.getsize(p)
                os.remove(p)
                removed += 1
        log(f'  {len(live)} objects kept, {removed} removed ({freed:,} bytes freed)')
        return removed

    def fsck(self, log=print):
        bad, kinds = 0, {}
        for oid in self.store.ids():
            try:
                t, c = self.store.read(oid)
                check(t, c)
                kinds[t] = kinds.get(t, 0) + 1
            except (StorageError, ObjectError) as e:
                bad += 1
                log(f'  BAD {oid[:12]}: {e}')
        try:
            live = self.reachable(expire_days=10 ** 6)
            missing = [o for o in live if not self.store.has(o)]
        except (StorageError, ObjectError) as e:
            missing = [str(e)]
        for m in missing:
            bad += 1
            log(f'  MISSING {m}')
        with tempfile.TemporaryDirectory() as td:
            for name, cid in list(self.refs('heads').items()) + [('tag ' + n, o) for n, o in self.refs('tags').items()]:
                try:
                    cid = self.resolve(name.replace('tag ', '')) if name.startswith('tag ') else cid
                    for p, e in self.commit_files(cid).items():
                        if e['kind'] == 'audio':
                            a = self.obj(e['id'], 'audio')
                            sha = A.write_file(self.store, a, os.path.join(td, 'x'))
                            if a['file']['exact'] == 'bytes' and sha != a['file']['sha256']:
                                raise Corrupt(f'{p}: rebuilt file does not match')
                except (StorageError, ObjectError, RepoError) as e:
                    bad += 1
                    log(f'  BAD {name}: {e}')
        log(f'  {sum(kinds.values())} objects ({", ".join(f"{v} {k}" for k, v in sorted(kinds.items()))}), {bad} problems')
        return bad == 0

    def size(self):
        return sum(os.path.getsize(self.store.path(o)) for o in self.store.ids())
