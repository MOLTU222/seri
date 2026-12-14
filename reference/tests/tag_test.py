"""Tags and ref names, the same as Git: list / pattern / -n, lightweight and annotated, -f, -d,
invalid names, and pushing tags (one, --tags, rejected when different, --force, --delete).
Set SERI_BIN to test another implementation."""
import os
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
SERI = os.path.join(HERE, '..', 'bin', 'seri')
CMD = [os.environ['SERI_BIN']] if os.environ.get('SERI_BIN') else [sys.executable, SERI]
W = os.path.join(HERE, 'work_tags')
fails = 0


def seri(*a, cwd=None, ok=True):
    r = subprocess.run([*CMD, *a], cwd=cwd or os.path.join(W, 'a'), capture_output=True, text=True)
    if ok and r.returncode:
        print(r.stdout, r.stderr)
        raise SystemExit(f'seri {" ".join(a)} failed')
    return r


def expect(cond, what):
    global fails
    print(f'  [{"ok" if cond else "FAIL"}] {what}')
    fails += 0 if cond else 1


shutil.rmtree(W, ignore_errors=True)
os.makedirs(os.path.join(W, 'a'))
A = os.path.join(W, 'a')
seri('init')
open(os.path.join(A, 'memo.txt'), 'w').write('one\n')
seri('add', 'memo.txt'); seri('commit', '-m', 'first')
open(os.path.join(A, 'memo.txt'), 'w').write('two\n')
seri('add', 'memo.txt'); seri('commit', '-m', 'second take')

seri('tag', 'take1', 'HEAD~1')
seri('tag', '-m', 'mastered for release', 'v1.0')
seri('tag', 'v1.1-rc')
expect(seri('tag').stdout.split() == ['take1', 'v1.0', 'v1.1-rc'], 'tag lists names in order')
expect(seri('tag', '-l', 'v1.*').stdout.split() == ['v1.0', 'v1.1-rc'], 'tag -l with a pattern')
n = seri('tag', '-n').stdout
expect('mastered for release' in n and 'second take' in n, 'tag -n shows the first line of the message')
expect(seri('tag', 'take1', ok=False).returncode != 0, 'creating an existing tag fails')
expect(seri('tag', '-a', 'v2', ok=False).returncode != 0, 'an annotated tag needs -m')
before = seri('show', 'take1').stdout
seri('tag', '-f', 'take1')
expect(seri('show', 'take1').stdout != before, 'tag -f moves an existing tag')
for bad in ('bad..name', '-x', 'a b', 'x.lock', 'a/.b', 'end/', 'q?', '@'):
    expect(seri('tag', bad, ok=False).returncode != 0, f'invalid tag name refused: {bad!r}')
expect(seri('branch', 'bad..name', ok=False).returncode != 0, 'invalid branch name refused')
seri('tag', '-m', '', 'empty-note')
expect(open(os.path.join(A, '.seri', 'refs', 'tags', 'empty-note'), 'rb').read() !=
       open(os.path.join(A, '.seri', 'refs', 'heads', 'main'), 'rb').read(), 'tag -m "" makes an annotated tag')
seri('tag', 'mix.tmp')
expect('mix.tmp' in seri('tag').stdout.split(), 'a tag named mix.tmp is listed')
raw = open(os.path.join(A, '.seri', 'refs', 'tags', 'mix.tmp'), 'rb').read()
expect(len(raw) == 65 and raw.endswith(b'\n') and b'\r' not in raw, 'ref files are 64 hex digits and one LF')
seri('tag', '-d', 'empty-note', 'mix.tmp')
r = seri('tag', '-d', 'v1.1-rc')
expect('Deleted tag' in r.stdout and 'v1.1-rc' not in seri('tag').stdout, 'tag -d deletes')
expect(seri('tag', '-d', 'nope', ok=False).returncode != 0, 'tag -d of a missing tag fails')

# ---- with a remote
S = os.path.join(W, 'shared.seri')
seri('init', '--bare', S, cwd=W)
seri('remote', 'add', 'origin', S)
seri('push', 'origin', 'main')
seri('push', 'origin', 'v1.0')
seri('clone', S, os.path.join(W, 'b'), cwd=W)
B = os.path.join(W, 'b')
expect(seri('tag', cwd=B).stdout.split() == ['v1.0'], 'push <tag> sends just that tag')
seri('push', '--tags')
seri('fetch', cwd=B)
expect(seri('tag', cwd=B).stdout.split() == ['take1', 'v1.0'], 'push --tags sends the rest')
seri('tag', '-f', 'take1', 'HEAD~1')
r = seri('push', '--tags', ok=False)
expect(r.returncode != 0 and 'take1' in (r.stdout + r.stderr), 'a tag that differs on the remote is rejected')
seri('push', '--tags', '--force')
seri('tag', '-d', 'take1', cwd=B)
seri('fetch', cwd=B)
expect(seri('show', 'take1', cwd=B).stdout == seri('show', 'take1').stdout, 'push --force replaced the tag')
seri('push', '--delete', 'origin', 'take1')
seri('tag', '-d', 'take1', cwd=B)
seri('fetch', cwd=B)
expect('take1' not in seri('tag', cwd=B).stdout, 'push --delete removes a tag on the remote')
seri('branch', 'tmp')
seri('push', 'origin', 'tmp')
seri('push', '--delete', 'origin', 'tmp')
seri('fetch', cwd=B)
expect(seri('branch', '-r', cwd=B, ok=False).returncode != 0 or 'tmp' not in seri('branch', cwd=B).stdout,
       'push --delete removes a branch on the remote')
expect(seri('push', '--delete', 'origin', 'nothing', ok=False).returncode != 0, 'deleting a missing remote ref fails')
seri('fsck'); seri('fsck', cwd=B)
print(f'\n{fails} failures')
sys.exit(1 if fails else 0)
