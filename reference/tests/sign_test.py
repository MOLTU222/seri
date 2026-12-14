"""SSH signatures (SSHSIG, namespace "seri") on commits and tags, repository format extensions,
and variable-length block tables. Set SERI_BIN to test another implementation."""
import os, shutil, subprocess, sys
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives import serialization as S

HERE = os.path.dirname(os.path.abspath(__file__))
SERI = os.path.join(HERE, '..', 'bin', 'seri')
CMD = [os.environ['SERI_BIN']] if os.environ.get('SERI_BIN') else [sys.executable, SERI]
W = os.path.join(HERE, 'work_sign')
fails = 0


def seri(*a, ok=True, cwd=None):
    r = subprocess.run([*CMD, *a], cwd=cwd or os.path.join(W, 'a'), capture_output=True, text=True)
    if ok and r.returncode:
        print(r.stdout, r.stderr)
        raise SystemExit(f'seri {" ".join(a)} failed')
    return r


def expect(c, what):
    global fails
    print(f'  [{"ok" if c else "FAIL"}] {what}')
    fails += 0 if c else 1


def keypair(name):
    k = Ed25519PrivateKey.generate()
    p = os.path.join(W, name)
    open(p, 'wb').write(k.private_bytes(S.Encoding.PEM, S.PrivateFormat.OpenSSH, S.NoEncryption()))
    pub = k.public_key().public_bytes(S.Encoding.OpenSSH, S.PublicFormat.OpenSSH).decode()
    return p, pub


shutil.rmtree(W, ignore_errors=True)
A = os.path.join(W, 'a')
os.makedirs(A)
key, pub = keypair('id_me')
other, opub = keypair('id_other')
open(os.path.join(W, 'allowed'), 'w').write(f'me@example.com {pub}\n')
seri('init')
cfg = open(os.path.join(A, '.seri', 'config')).read()
expect('[extensions]' in cfg and 'objectformat = sha256' in cfg, 'new repositories record extensions.objectformat = sha256')
for k, v in (('user.name', 'Me'), ('user.email', 'me@example.com'), ('user.signingKey', key),
             ('gpg.ssh.allowedSignersFile', os.path.join(W, 'allowed'))):
    seri('config', k, v)
open(os.path.join(A, 'memo.txt'), 'w').write('one\n')
seri('add', 'memo.txt')
seri('commit', '-S', '-m', 'signed')
r = seri('verify-commit', 'HEAD', ok=False)
expect(r.returncode == 0 and 'Good' in r.stderr, 'verify-commit accepts a good signature')
open(os.path.join(A, 'memo.txt'), 'w').write('two\n')
seri('add', 'memo.txt')
seri('commit', '-m', 'unsigned')
expect(seri('verify-commit', 'HEAD', ok=False).returncode != 0, 'verify-commit fails on an unsigned commit')
seri('tag', '-s', '-m', 'release', 'v1')
expect(seri('verify-tag', 'v1', ok=False).returncode == 0, 'verify-tag accepts a signed tag')
seri('config', 'user.signingKey', other)
seri('commit', '-S', '--allow-empty', '-m', 'wrong key')
expect(seri('verify-commit', 'HEAD', ok=False).returncode != 0, 'a key not in the allowed signers is refused')
seri('config', 'commit.gpgSign', 'true')
seri('config', 'user.signingKey', key)
seri('commit', '--allow-empty', '-m', 'signed by config')
expect(seri('verify-commit', 'HEAD', ok=False).returncode == 0, 'commit.gpgSign signs without -S')
seri('fsck')
# an unknown extension stops seri before it touches the repository
cfgp = os.path.join(A, '.seri', 'config')
txt = open(cfgp).read().replace('[extensions]', '[extensions]\n\tfuturething = yes', 1)
open(cfgp, 'w').write(txt)
r = seri('log', ok=False)
expect(r.returncode != 0 and 'futurething' in r.stderr, 'an unknown extension is refused with its name')
open(cfgp, 'w').write(txt.replace('\tfuturething = yes\n', ''))
expect(seri('log', ok=False).returncode == 0, 'without it the repository opens again')
# a remote that needs an unknown extension is refused before anything is sent
B = os.path.join(W, 'shared.seri')
seri('init', '--bare', B, cwd=W)
bc = os.path.join(B, 'config')
btxt = open(bc).read()
open(bc, 'w').write(btxt.replace('[extensions]', '[extensions]\n\tfuturething = yes', 1))
seri('remote', 'add', 'origin', B)
r = seri('push', 'origin', 'main', ok=False)
expect(r.returncode != 0 and 'futurething' in r.stderr, 'push to a remote with an unknown extension is refused')
print(f'\n{fails} failures')
sys.exit(1 if fails else 0)
