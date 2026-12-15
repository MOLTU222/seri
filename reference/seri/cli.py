"""seri command line (spec: "コマンド一覧")."""
import argparse
import datetime
import os
import sys

from . import __version__
from . import remote as RM
from . import repo as R
from .describe import describe_audio
from .objects import ObjectError
from .storage import StorageError


def _short(oid):
    return oid[:10]


def _when(p):
    t = datetime.datetime.fromtimestamp(p['time'], datetime.timezone.utc)
    sign = 1 if p['tz'][0] == '+' else -1
    off = datetime.timedelta(hours=int(p['tz'][1:3]), minutes=int(p['tz'][3:5])) * sign
    return (t + off).strftime('%Y-%m-%d %H:%M:%S ') + p['tz']


def _audio_line(r, e):
    if e['kind'] != 'audio':
        return ''
    a = r.obj(e['id'], 'audio')
    f = a['format']
    return f' ({f["kind"]} {"float " if f["sample"] == "f" else ""}{f["bits"]} bit, {f["channels"]} ch, ' \
           f'{f["rate"]} Hz, {a["frames"] / f["rate"]:.1f} s)'


def cmd_init(a):
    r = R.Repo.init(a.dir or '.', bare=a.bare)
    print(f'Initialized empty {"bare " if a.bare else ""}seri repository in {r.gitdir}')


def cmd_remote(a):
    r = R.Repo.find()
    rem = r.config['remotes']
    if a.action == 'add':
        if a.name in rem:
            sys.exit(f'seri: remote {a.name} already exists')
        rem[a.name] = a.url if RM.parse_url(a.url)[0] == 'ssh' else os.path.abspath(a.url)
    elif a.action in ('remove', 'rm'):
        rem.pop(a.name, None)
        for b in list(r.refs('remotes')):
            if b.startswith(a.name + '/'):
                r.delete_ref(f'refs/remotes/{b}')
    else:
        for n, u in rem.items():
            print(f'{n}\t{u}')
        return
    r.save_config()


def cmd_clone(a):
    dest = a.dir or os.path.basename(a.url.rstrip('/').split(':')[-1]).removesuffix('.seri') or 'repo'
    RM.clone(a.url, dest)


def cmd_fetch(a):
    RM.fetch(R.Repo.find(), a.remote)


def cmd_pull(a):
    cid = RM.pull(R.Repo.find(), a.remote, a.branch)
    if cid:
        print(f'now at {_short(cid)}')


def cmd_push(a):
    if a.delete:
        if not a.branch:
            sys.exit('seri: push --delete <remote> <branch or tag>')
        RM.push_delete(R.Repo.find(), a.remote, a.branch)
        return
    RM.push(R.Repo.find(), a.remote, a.branch, a.force, a.tags)


def cmd_serve(a):
    RM.Server(R.Repo(a.path)).serve(sys.stdin.buffer, sys.stdout.buffer)


def cmd_add(a):
    r = R.Repo.find()
    r.add(a.paths, renormalize=a.renormalize, effort=a.effort, block_seconds=a.block, carry_seconds=a.carry,
          restart_blocks=a.restart)


def cmd_rm(a):
    R.Repo.find().rm(a.paths, cached=a.cached)


def cmd_mv(a):
    R.Repo.find().mv(a.src, a.dst)


def cmd_status(a):
    r = R.Repo.find()
    ref = r.head_ref()
    print(f'On branch {ref.split("/", 2)[2]}' if ref else f'HEAD detached at {_short(r.head())}')
    if r.merge_heads():
        print('You are in the middle of a merge.')
    staged, unstaged, untracked = r.status()
    conflicts = [p for p, e in r.read_index().items() if e.get('conflict')]
    if conflicts:
        print('\nUnmerged paths (choose with "seri checkout --ours|--theirs=<branch> <path>"):')
        for p in conflicts:
            print(f'\tboth modified:   {p}')
    if staged:
        print('\nChanges to be committed:')
        for k, p in staged:
            if p not in conflicts:
                print(f'\t{k + ":":12s} {p}')
    if unstaged:
        print('\nChanges not staged for commit (use "seri add"):')
        for k, p in unstaged:
            print(f'\t{k + ":":12s} {p}')
    if getattr(r, 'side_files', None):
        print('\nFiles to compare during the merge (removed when you choose; do not add them):')
        for p in r.side_files:
            print(f'\t{p}')
    if untracked:
        print('\nUntracked files (use "seri add"):')
        for p in untracked:
            print(f'\t{p}')
    if not (staged or unstaged or untracked or conflicts):
        print('nothing to commit, working tree clean')


def cmd_commit(a):
    r = R.Repo.find()
    if a.all:
        staged, unstaged, _ = r.status()
        if unstaged:
            r.add([p for _, p in unstaged])
    msg = a.message
    if msg is None:
        p = r._p('MERGE_MSG')
        msg = open(p, encoding='utf-8').read() if os.path.exists(p) else None
    if msg is None:
        sys.exit('seri: give a message with -m')
    cid, c = r.do_commit(msg, a.software or '', a.author, a.allow_empty, sign=a.sign)
    ref = r.head_ref()
    print(f'[{ref.split("/", 2)[2] if ref else "detached"} {_short(cid)}] {msg.splitlines()[0] if msg else ""}')


def cmd_log(a):
    r = R.Repo.find()
    start = r.resolve(a.rev)
    for cid, c in r.log_iter(start, not a.first_parent)[:a.n or None]:
        if a.oneline:
            print(f'{_short(cid)} {c["message"].splitlines()[0] if c["message"] else ""}')
            continue
        print(f'commit {cid}')
        if len(c['parents']) > 1:
            print('Merge:  ' + ' '.join(_short(p) for p in c['parents']))
        au = c['author']
        print(f'Author: {au["name"]}' + (f' <{au["email"]}>' if au['email'] else ''))
        print(f'Date:   {_when(au)}')
        if c['software']:
            print(f'Software: {c["software"]}')
        print()
        for line in (c['message'] or '').splitlines():
            print(f'    {line}')
        print()


def _changes(r, old_files, new_files):
    out = []
    for p in sorted(set(old_files) | set(new_files)):
        o, n = old_files.get(p), new_files.get(p)
        if o and n and o['id'] == n['id']:
            continue
        c = r.change_of(o, n)
        if c is None:
            continue
        out.append((p, o, n) if c != 'renormalized' else (p, o, dict(n, renormalized=True)))
    return out


def _print_changes(r, changes, detail=True):
    for p, o, n in changes:
        if not n:
            print(f'  deleted   {p}')
            continue
        if n.get('renormalized'):
            print(f'  renormalized  {p}{_audio_line(r, n)} (same content, stored another way)')
            continue
        print(f'  {"modified" if o else "new file"}  {p}{_audio_line(r, n)}')
        if detail and n['kind'] == 'audio':
            old = r.obj(o['id'], 'audio') if o and o['kind'] == 'audio' else None
            new = r.obj(n['id'], 'audio')
            per = describe_audio(r, new, old)
            for ch, lines in per.items():
                if len(per) > 1:
                    print(f'      channel {ch + 1}:')
                for line in lines:
                    print(f'        {line}')


def cmd_show(a):
    r = R.Repo.find()
    cid = r.resolve(a.rev)
    c = r.commit(cid)
    print(f'commit {cid}')
    au = c['author']
    print(f'Author: {au["name"]}' + (f' <{au["email"]}>' if au['email'] else ''))
    print(f'Date:   {_when(au)}')
    if c['software']:
        print(f'Software: {c["software"]}')
    print()
    for line in (c['message'] or '').splitlines():
        print(f'    {line}')
    print()
    old = r.commit_files(c['parents'][0]) if c['parents'] else {}
    _print_changes(r, _changes(r, old, r.commit_files(cid)), not a.stat)


def cmd_diff(a):
    r = R.Repo.find()
    if len(a.revs) == 2:
        old, new = (r.commit_files(r.resolve(x)) for x in a.revs)
    elif len(a.revs) == 1:
        old, new = r.commit_files(r.resolve(a.revs[0])), r.index_files()
    else:
        old, new = r.commit_files(r.head()), r.index_files()
    _print_changes(r, _changes(r, old, new), not a.stat)


def cmd_restore(a):
    R.Repo.find().restore(a.paths, a.source, a.staged, worktree=not a.staged or a.worktree)


def cmd_checkout(a):
    r = R.Repo.find()
    if a.ours or a.theirs:
        r.resolve_conflict(a.target, 'ours' if a.ours else a.theirs)
        return
    if len(a.target) == 1 and not a.paths_mode:
        t = a.target[0]
        if t in r.refs('heads'):
            r.switch(t, force=a.force)
            print(f'Switched to branch {t}')
            return
        try:
            r.checkout_detached(t, force=a.force)
            print(f'HEAD is now at {_short(r.head())} (detached)')
            return
        except R.RepoError:
            if not os.path.exists(t) and t not in r.read_index():
                raise
    r.restore(a.target)


def cmd_switch(a):
    r = R.Repo.find()
    if a.create:
        R.Repo.check_ref_name(a.branch, 'branch name')
    r.switch(a.branch, create=a.create, force=a.force, start=a.start)
    print(f'Switched to {"a new " if a.create else ""}branch {a.branch}')


def cmd_branch(a):
    r = R.Repo.find()
    if a.delete:
        if a.name not in r.refs('heads'):
            sys.exit(f'seri: no branch {a.name}')
        if r.head_ref() == f'refs/heads/{a.name}':
            sys.exit('seri: cannot delete the branch you are on')
        tip = r.refs('heads')[a.name]
        if not a.force and tip not in r.ancestors(r.head()):
            sys.exit(f'seri: branch {a.name} is not merged (use -D to delete anyway)')
        r.delete_ref(f'refs/heads/{a.name}')
        print(f'Deleted branch {a.name} (was {_short(tip)})')
    elif a.name:
        R.Repo.check_ref_name(a.name, 'branch name')
        if a.name in r.refs('heads'):
            sys.exit(f"seri: a branch named '{a.name}' already exists")
        r.update_ref(f'refs/heads/{a.name}', r.resolve(a.start), f'branch: created from {a.start or "HEAD"}')
    else:
        cur = r.head_ref()
        for n, oid in r.refs('heads').items():
            print(f'{"*" if cur == "refs/heads/" + n else " "} {n:20s} {_short(oid)}')


def cmd_merge(a):
    r = R.Repo.find()
    if a.abort:
        r.merge_abort()
        return
    cid = r.merge(a.revs, a.strategy, a.message)
    if cid:
        print(f'Merge made: {_short(cid)}')


def cmd_tag(a):
    """Same as git tag: list (-l PATTERN, -n), create (lightweight, or annotated with -a/-m), -f, -d."""
    import fnmatch
    r = R.Repo.find()
    tags = r.refs('tags')
    if a.delete:
        if not a.names:
            sys.exit('seri: tag -d needs a tag name')
        missing = False
        for n in a.names:
            if n not in tags:
                print(f"error: tag '{n}' not found.", file=sys.stderr)
                missing = True
                continue
            r.delete_ref(f'refs/tags/{n}')
            print(f"Deleted tag '{n}' (was {_short(tags[n])})")
        if missing:
            sys.exit(1)
        return
    if a.lines is not None and a.lines < 0:
        sys.exit('seri: -n needs a number of lines >= 0')
    if a.list or not a.names:
        pats = a.names or ['*']
        for n, oid in tags.items():
            if not any(fnmatch.fnmatchcase(n, p) for p in pats):
                continue
            if a.lines is None or a.lines == 0:            # -n0 shows names only, as in Git
                print(n)
                continue
            msg = r.obj(oid).get('message', '')
            lines = msg.strip().splitlines()[:a.lines] or ['']
            print(f'{n:15s} {lines[0]}')
            for more in lines[1:]:
                print(f'{"":15s}     {more}')
        return
    if len(a.names) > 2:
        sys.exit('seri: too many arguments (tag <name> [<commit>])')
    name = a.names[0]
    R.Repo.check_ref_name(name, 'tag name')
    if name in tags and not a.force:
        sys.exit(f"seri: tag '{name}' already exists")
    target = r.resolve(a.names[1] if len(a.names) > 1 else None)
    sign = a.sign or (r.config['tag.gpgSign'] and (a.annotate or a.message is not None))
    if (a.annotate or sign) and a.message is None:
        sys.exit('seri: an annotated or signed tag needs a message (-m)')
    if a.message is not None:                       # -m "" still makes an annotated tag, as in Git
        t_obj = {'object': target, 'type': 'commit', 'tag': name, 'tagger': r.person(), 'message': a.message}
        if sign:
            t_obj['sig'] = r.make_sig(t_obj)
        t = r.store.put_json('tag', t_obj)
        r.update_ref(f'refs/tags/{name}', t, 'tag')
    else:
        r.update_ref(f'refs/tags/{name}', target, 'tag')
    if name in tags and tags[name] != r.read_ref(f'refs/tags/{name}'):
        print(f"Updated tag '{name}' (was {_short(tags[name])})")


def cmd_verify(a):
    """verify-commit / verify-tag: check SSH signatures against gpg.ssh.allowedSignersFile."""
    r = R.Repo.find()
    bad = False
    for n in a.names:
        if a.verb == 'verify-tag':
            oid = r.refs('tags').get(n)
            if not oid or r.store.type_of(oid) != 'tag':
                print(f"error: {n}: not an annotated tag", file=sys.stderr)
                bad = True
                continue
        else:
            oid = r.resolve(n)
            if r.store.type_of(oid) == 'tag':
                oid = r.obj(oid)['object']
        ok, text = r.verify_sig(oid)
        print(text, file=sys.stderr)
        bad |= not ok
    if bad:
        sys.exit(1)


def cmd_reflog(a):
    r = R.Repo.find()
    p = r._p('logs', 'HEAD')
    if not os.path.exists(p):
        return
    lines = open(p, encoding='utf-8').read().splitlines()[::-1]
    for i, line in enumerate(lines):
        head, msg = line.split('\t', 1)
        print(f'{head.split()[1][:10]} HEAD@{{{i}}}: {msg}')


def cmd_gc(a):
    R.Repo.find().gc(prune_days=0 if a.prune_now else None)


def cmd_fsck(a):
    ok = R.Repo.find().fsck()
    print('ok' if ok else 'problems found')
    sys.exit(0 if ok else 1)


def cmd_config(a):
    r = R.Repo.find()
    if not a.key:
        inv = {v: k for k, v in R.DOTTED.items()}
        for name in R.CONFIG_KEYS:
            v = r.config[name]
            print(f'{inv[name]}={str(v).lower() if isinstance(v, bool) else v}')
        return
    name = R.DOTTED.get(a.key)
    if name is None or name == 'format':
        sys.exit(f'seri: unknown setting {a.key}')
    if a.value is None:
        print(r.config[name])
        return
    r.config[name] = R._parse_value(name, a.value)
    r.save_config()


def cmd_count(a):
    r = R.Repo.find()
    n = sum(1 for _ in r.store.ids())
    print(f'{n} objects, {r.size():,} bytes')


def main(argv=None):
    p = argparse.ArgumentParser(prog='seri', description='version control for exported audio')
    p.add_argument('--version', action='version', version=f'seri {__version__}')
    sub = p.add_subparsers(dest='cmd', required=True)
    s = sub.add_parser('init'); s.add_argument('dir', nargs='?'); s.add_argument('--bare', action='store_true')
    s.set_defaults(fn=cmd_init)
    s = sub.add_parser('remote'); s.add_argument('action', nargs='?', choices=['add', 'remove', 'rm', '-v'])
    s.add_argument('name', nargs='?'); s.add_argument('url', nargs='?'); s.set_defaults(fn=cmd_remote)
    s = sub.add_parser('clone'); s.add_argument('url'); s.add_argument('dir', nargs='?'); s.set_defaults(fn=cmd_clone)
    s = sub.add_parser('fetch'); s.add_argument('remote', nargs='?', default='origin'); s.set_defaults(fn=cmd_fetch)
    s = sub.add_parser('pull'); s.add_argument('remote', nargs='?', default='origin'); s.add_argument('branch', nargs='?')
    s.set_defaults(fn=cmd_pull)
    s = sub.add_parser('push'); s.add_argument('remote', nargs='?', default='origin'); s.add_argument('branch', nargs='?')
    s.add_argument('-f', '--force', action='store_true'); s.add_argument('--tags', action='store_true')
    s.add_argument('-d', '--delete', action='store_true'); s.set_defaults(fn=cmd_push)
    s = sub.add_parser('serve'); s.add_argument('path'); s.set_defaults(fn=cmd_serve)
    s = sub.add_parser('add'); s.add_argument('paths', nargs='+'); s.add_argument('--renormalize', action='store_true')
    s.add_argument('--effort', choices=['fast', 'max']); s.add_argument('--block', type=float)
    s.add_argument('--carry', type=float); s.add_argument('--restart', type=int); s.set_defaults(fn=cmd_add)
    s = sub.add_parser('rm'); s.add_argument('paths', nargs='+'); s.add_argument('--cached', action='store_true')
    s.set_defaults(fn=cmd_rm)
    s = sub.add_parser('mv'); s.add_argument('src'); s.add_argument('dst'); s.set_defaults(fn=cmd_mv)
    s = sub.add_parser('status'); s.set_defaults(fn=cmd_status)
    s = sub.add_parser('commit'); s.add_argument('-m', '--message'); s.add_argument('-s', '--software')
    s.add_argument('-a', '--all', action='store_true'); s.add_argument('--author')
    s.add_argument('--allow-empty', action='store_true')
    s.add_argument('-S', '--gpg-sign', dest='sign', action='store_true', default=None)
    s.add_argument('--no-gpg-sign', dest='sign', action='store_false'); s.set_defaults(fn=cmd_commit)
    for verb in ('verify-commit', 'verify-tag'):
        s = sub.add_parser(verb); s.add_argument('names', nargs='+'); s.add_argument('-v', '--verbose', action='store_true')
        s.set_defaults(fn=cmd_verify, verb=verb)
    s = sub.add_parser('log'); s.add_argument('rev', nargs='?'); s.add_argument('--oneline', action='store_true')
    s.add_argument('-n', type=int); s.add_argument('--first-parent', action='store_true'); s.set_defaults(fn=cmd_log)
    s = sub.add_parser('show'); s.add_argument('rev', nargs='?'); s.add_argument('--stat', action='store_true')
    s.set_defaults(fn=cmd_show)
    s = sub.add_parser('diff'); s.add_argument('revs', nargs='*'); s.add_argument('--stat', action='store_true')
    s.set_defaults(fn=cmd_diff)
    s = sub.add_parser('restore'); s.add_argument('paths', nargs='+'); s.add_argument('--source', '-s')
    s.add_argument('--staged', action='store_true'); s.add_argument('--worktree', action='store_true')
    s.set_defaults(fn=cmd_restore)
    s = sub.add_parser('checkout'); s.add_argument('target', nargs='+'); s.add_argument('-f', '--force', action='store_true')
    s.add_argument('--ours', action='store_true'); s.add_argument('--theirs')
    s.set_defaults(fn=cmd_checkout, paths_mode=False)
    s = sub.add_parser('switch'); s.add_argument('branch'); s.add_argument('-c', '--create', action='store_true')
    s.add_argument('start', nargs='?'); s.add_argument('-f', '--force', action='store_true'); s.set_defaults(fn=cmd_switch)
    s = sub.add_parser('branch'); s.add_argument('name', nargs='?'); s.add_argument('start', nargs='?')
    s.add_argument('-d', dest='delete', action='store_true'); s.add_argument('-D', dest='force', action='store_true')
    s.set_defaults(fn=cmd_branch)
    s = sub.add_parser('merge'); s.add_argument('revs', nargs='*'); s.add_argument('-s', '--strategy', choices=['ours'])
    s.add_argument('-m', '--message'); s.add_argument('--abort', action='store_true'); s.set_defaults(fn=cmd_merge)
    s = sub.add_parser('tag'); s.add_argument('names', nargs='*')
    s.add_argument('-m', '--message'); s.add_argument('-a', '--annotate', action='store_true')
    s.add_argument('-f', '--force', action='store_true'); s.add_argument('-d', '--delete', action='store_true')
    s.add_argument('-l', '--list', action='store_true'); s.add_argument('-s', '--sign', action='store_true')
    s.add_argument('-n', dest='lines', nargs='?', const=1, type=int); s.set_defaults(fn=cmd_tag)
    s = sub.add_parser('reflog'); s.set_defaults(fn=cmd_reflog)
    s = sub.add_parser('gc'); s.add_argument('--prune-now', action='store_true'); s.set_defaults(fn=cmd_gc)
    s = sub.add_parser('fsck'); s.set_defaults(fn=cmd_fsck)
    s = sub.add_parser('config'); s.add_argument('key', nargs='?'); s.add_argument('value', nargs='?')
    s.set_defaults(fn=cmd_config)
    s = sub.add_parser('count-objects'); s.set_defaults(fn=cmd_count)
    a = p.parse_args(argv)
    if a.cmd == 'branch' and a.force:
        a.delete = True
    try:
        a.fn(a)
    except (R.RepoError, RM.RemoteError, StorageError, ObjectError, OSError) as e:
        sys.exit(f'seri: {e}')
