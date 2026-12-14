"""push / pull / clone / fetch between three people, over a folder path and over (simulated) SSH."""
import hashlib
import os
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
SERI = os.path.join(os.path.dirname(HERE), 'bin', 'seri')
# set SERI_BIN to test another implementation (any executable that takes the same arguments)
CMD = [os.environ['SERI_BIN']] if os.environ.get('SERI_BIN') else [sys.executable, SERI]
W = os.path.join(HERE, 'work_remote')
FAIL = []
ENV = dict(os.environ)


def run(cwd, *args, check=True, show=True):
    r = subprocess.run([*CMD, *args], cwd=cwd, capture_output=True, text=True, env=ENV)
    if show:
        print(f'[{os.path.basename(cwd)}] $ seri {" ".join(args)}')
        out = (r.stdout + r.stderr).strip()
        if out:
            print('    ' + '\n    '.join(out.splitlines()[-6:]))
    if check and r.returncode != 0:
        raise SystemExit('failed')
    return r


def ff(cwd, *args):
    subprocess.run(['ffmpeg', '-v', 'error', '-y', *args], cwd=cwd, check=True)


def sha(p):
    return hashlib.sha256(open(p, 'rb').read()).hexdigest()


def expect(cond, what):
    print(f'  [{"ok" if cond else "FAIL"}] {what}')
    if not cond:
        FAIL.append(what)


def du(d):
    return sum(os.path.getsize(os.path.join(p, f)) for p, _, fs in os.walk(d) for f in fs)


def main():
    shutil.rmtree(W, ignore_errors=True)
    alice, bob, carol, shared = (os.path.join(W, n) for n in ('alice', 'bob', 'carol', 'shared.seri'))
    os.makedirs(alice)
    ff(alice, '-f', 'lavfi', '-i', 'anoisesrc=d=40:c=pink:a=0.05:seed=1', '-f', 'lavfi', '-i', 'sine=f=220:d=40',
       '-filter_complex', '[0][1]amix=2:normalize=0,aformat=channel_layouts=stereo', '-ar', '48000',
       '-c:a', 'pcm_s24le', 'mix.wav')
    open(os.path.join(alice, 'memo.txt'), 'w').write('memo\nline 1\nline 2\nline 3\n')
    run(alice, 'init')
    run(alice, 'add', '.')
    run(alice, 'commit', '-m', 'first take')
    run(W, 'init', '--bare', 'shared.seri')
    run(alice, 'remote', 'add', 'origin', shared)
    run(alice, 'push')
    expect(du(os.path.join(shared, 'objects')) > 0, 'bare repository received the objects')

    run(W, 'clone', shared, 'bob')
    expect(sha(os.path.join(bob, 'mix.wav')) == sha(os.path.join(alice, 'mix.wav')), 'clone: mix.wav identical')
    ff(bob, '-i', 'mix.wav', '-af', "volume=enable='between(t,10,10.5)':volume=0.2", '-c:a', 'pcm_s24le', 'm.wav')
    os.replace(os.path.join(bob, 'm.wav'), os.path.join(bob, 'mix.wav'))
    run(bob, 'commit', '-a', '-m', 'bob: dip at 0:10')
    before = du(os.path.join(shared, 'objects'))
    run(bob, 'push')
    sent = du(os.path.join(shared, 'objects')) - before
    expect(sent < 0.01 * os.path.getsize(os.path.join(bob, 'mix.wav')),
           f'push of a small edit sent {sent:,} bytes (file is {os.path.getsize(os.path.join(bob, "mix.wav")):,})')

    run(alice, 'pull')
    expect(sha(os.path.join(alice, 'mix.wav')) == sha(os.path.join(bob, 'mix.wav')), 'pull: fast-forward to bob')

    # concurrent work on different files
    open(os.path.join(alice, 'memo.txt'), 'a').write('alice: approved\n')
    run(alice, 'commit', '-a', '-m', 'alice: memo')
    run(alice, 'push')
    ff(bob, '-i', 'mix.wav', '-af', 'volume=-1dB', '-c:a', 'pcm_s24le', 'm.wav')
    os.replace(os.path.join(bob, 'm.wav'), os.path.join(bob, 'mix.wav'))
    run(bob, 'commit', '-a', '-m', 'bob: -1 dB')
    r = run(bob, 'push', check=False)
    expect(r.returncode != 0 and 'pull first' in r.stderr, 'push refused when the remote has new commits')
    run(bob, 'pull')
    expect('alice: approved' in open(os.path.join(bob, 'memo.txt')).read(), 'pull merged alice\'s memo')
    run(bob, 'push')
    run(bob, 'log', '--oneline')

    # over SSH (simulated: the "ssh" program runs the command locally)
    fake = os.path.join(W, 'fake_ssh')
    open(fake, 'w').write('#!/bin/sh\nshift\nexec sh -c "$1"\n')
    os.chmod(fake, 0o755)
    ENV['SERI_SSH'] = fake
    ENV['SERI_REMOTE_COMMAND'] = ' '.join(CMD)
    run(W, 'clone', f'studio-nas:{shared}', 'carol')
    expect(sha(os.path.join(carol, 'mix.wav')) == sha(os.path.join(bob, 'mix.wav')), 'clone over SSH: identical')
    open(os.path.join(carol, 'notes.txt'), 'w').write('carol was here\n')
    run(carol, 'add', 'notes.txt')
    run(carol, 'commit', '-m', 'carol: notes')
    run(carol, 'push')
    run(alice, 'pull')
    expect(os.path.exists(os.path.join(alice, 'notes.txt')), 'alice got carol\'s push')
    run(alice, 'fsck')

    # a damaged object on the remote is refused, nothing is kept
    objs = os.path.join(shared, 'objects')
    for d in sorted(os.listdir(objs)):
        for f in os.listdir(os.path.join(objs, d)):
            p = os.path.join(objs, d, f)
            data = bytearray(open(p, 'rb').read())
            if b'"enc":"flac"' in data[:300]:
                data[len(data) // 2] ^= 1
                open(p, 'wb').write(bytes(data))
                break
        else:
            continue
        break
    ENV.pop('SERI_SSH')
    r = run(W, 'clone', shared, 'dave', check=False)
    expect(r.returncode != 0, 'clone from a damaged remote fails')
    dave_objs = os.path.join(W, 'dave', '.seri', 'objects')
    expect(not os.path.exists(dave_objs) or du(dave_objs) == 0, 'and keeps nothing it could not verify')
    print(f'\n{len(FAIL)} failures')
    return 1 if FAIL else 0


if __name__ == '__main__':
    sys.exit(main())
