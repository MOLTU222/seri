"""Update 8: content equality across representations, safe gc and transfers, files being written.

    python tests/mixed_test.py            (SERI_BIN = another implementation's executable to test it)

Each check prints [ok] or [FAIL]; the exit code is the number of failures.
"""
import os
import shutil
import struct
import subprocess
import sys
import tempfile

import numpy as np
import soundfile as sf
import zstandard

HERE = os.path.dirname(os.path.abspath(__file__))
SERI = os.environ.get('SERI_BIN') or os.path.join(HERE, '..', 'bin', 'seri')
CMD = [SERI] if os.environ.get('SERI_BIN') else [sys.executable, SERI]
fails = 0


def run(*args, cwd, ok=True):
    p = subprocess.run(CMD + list(args), cwd=cwd, capture_output=True, text=True, encoding='utf-8', errors='replace')
    if ok and p.returncode:
        raise SystemExit(f'seri {" ".join(args)} failed:\n{p.stdout}{p.stderr}')
    return p


def check(name, cond, detail=''):
    global fails
    print(f'[{"ok" if cond else "FAIL"}] {name}' + (f'   {detail}' if detail and not cond else ''))
    fails += not cond


def wav(path, seed=1, n=48000):
    rng = np.random.default_rng(seed)
    x = (np.sin(np.arange(n) * 0.05) * 0.3 + rng.standard_normal(n) * 0.01)
    sf.write(path, x, 48000, subtype='PCM_24')


root = tempfile.mkdtemp(prefix='seri-mixed-')
try:
    w = os.path.join(root, 'w')
    os.makedirs(w)
    run('init', cwd=w)
    run('config', 'user.name', 'T', cwd=w)
    run('config', 'user.email', 't@example.com', cwd=w)
    open(os.path.join(w, 'readme.txt'), 'w').write('x\n')
    run('add', 'readme.txt', cwd=w)
    run('commit', '-m', 'start', cwd=w)

    # 1. the same WAV recorded as audio on one branch and as a blob on another
    run('switch', '-c', 'other', cwd=w)
    wav(os.path.join(w, 'take.wav'))
    open(os.path.join(w, '.seriattributes'), 'w').write('*.wav -audio\n')
    run('add', 'take.wav', cwd=w)
    os.remove(os.path.join(w, '.seriattributes'))
    run('commit', '-m', 'take as blob', cwd=w)
    run('switch', 'main', cwd=w)
    wav(os.path.join(w, 'take.wav'))
    run('add', 'take.wav', cwd=w)
    run('commit', '-m', 'take as audio', cwd=w)
    d = run('diff', 'main', 'other', cwd=w).stdout
    check('diff between blob and audio of the same bytes shows no change', 'modified' not in d and 'take.wav' not in d.replace('renormalized', '') or 'renormalized' in d, d)
    m = run('merge', 'other', '-m', 'merge', cwd=w, ok=False)
    check('merge of the same content added on both sides does not conflict', m.returncode == 0 and 'CONFLICT' not in m.stdout + m.stderr,
          m.stdout + m.stderr)
    s = run('status', cwd=w).stdout
    check('status is clean after that merge', 'nothing to commit' in s, s)

    # 2. a new .seriattributes alone does not change a tracked file
    open(os.path.join(w, '.seriattributes'), 'w').write('*.wav -audio\n')
    os.utime(os.path.join(w, 'take.wav'))                       # touched, same bytes
    run('add', 'take.wav', cwd=w)
    s = run('status', cwd=w).stdout
    check('add keeps the current representation when the content is the same', 'take.wav' not in s, s)
    run('add', '--renormalize', 'take.wav', cwd=w)
    s = run('status', cwd=w).stdout
    check('add --renormalize re-stores it and status says renormalized, not modified',
          'renormalized' in s and 'modified' not in s, s)
    d = run('diff', cwd=w).stdout
    check('diff of a renormalized file does not report a content change', 'modified' not in d, d)
    run('commit', '-m', 'as blob', cwd=w)
    os.remove(os.path.join(w, '.seriattributes'))

    # 3. other block lengths are the same content
    run('add', '--renormalize', '--block', '0.5', 'take.wav', cwd=w)
    s = run('status', cwd=w).stdout
    check('different block lengths are a renormalization', 'renormalized' in s and 'modified' not in s, s)
    run('commit', '-m', 'blocks', cwd=w)

    # 3b. FLAC is kept byte for byte by default: a title-only edit is a change and restores exactly
    def flac(path, title):
        x = np.sin(np.arange(48000) * 0.03) * 0.3
        with sf.SoundFile(path, 'w', 48000, 1, 'PCM_24', format='FLAC') as f:
            f.title = title
            f.write(x)
    fp = os.path.join(w, 'master.flac')
    flac(fp, 'Blue')
    blue = open(fp, 'rb').read()
    a = run('add', 'master.flac', cwd=w).stdout
    check('FLAC is stored as the file itself by default (not as audio samples)', 'audio' not in a and 'flac 24' not in a, a)
    run('commit', '-m', 'blue', cwd=w)
    flac(fp, 'Amber')
    s = run('status', cwd=w).stdout
    check('a FLAC whose title alone changed is reported as modified', 'master.flac' in s and 'modified' in s, s)
    run('add', 'master.flac', cwd=w)
    run('commit', '-m', 'amber', cwd=w)
    run('restore', '--source', 'HEAD~1', 'master.flac', cwd=w, ok=False)
    check('the old FLAC comes back byte for byte', open(fp, 'rb').read() == blue)
    run('restore', '--source', 'HEAD', 'master.flac', cwd=w, ok=False)
    open(os.path.join(w, '.seriattributes'), 'w').write('*.flac samples\n')
    flac(os.path.join(w, 'stem.flac'), 'Stem')
    a = run('add', 'stem.flac', cwd=w).stdout
    check("'samples' in .seriattributes opts a FLAC into sample-level storage (audio)", 'audio' in a or 'flac' in a, a)
    os.remove(os.path.join(w, '.seriattributes'))
    run('commit', '-m', 'flac checks', cwd=w)

    # 4. gc never deletes an object it cannot understand
    content = b'{}'
    import hashlib
    oid = hashlib.sha256(f'array {len(content)}\0'.encode() + content).hexdigest()
    head = b'{"deps":[],"enc":"raw","p":{},"type":"array"}'
    rec = b'SRO1' + struct.pack('<I', len(head)) + head + zstandard.ZstdCompressor().compress(content)
    od = os.path.join(w, '.seri', 'objects', oid[:2])
    os.makedirs(od, exist_ok=True)
    open(os.path.join(od, oid[2:]), 'wb').write(rec)
    g = run('gc', cwd=w, ok=False)
    check('gc stops when an object has an unknown type', g.returncode != 0, g.stdout + g.stderr)
    check('... and deletes nothing', os.path.exists(os.path.join(od, oid[2:])))

    # 5. a transfer that would bring an unknown type is refused and changes no ref
    os.remove(os.path.join(od, oid[2:]))
    clone = os.path.join(root, 'c')
    run('clone', w, clone, cwd=root)

    def put(otype, content):                             # write a raw record by hand (spec B.2)
        import hashlib, json as J
        oid_ = hashlib.sha256(f'{otype} {len(content)}\0'.encode() + content).hexdigest()
        h = J.dumps({'deps': [], 'enc': 'raw', 'p': {}, 'type': otype}, separators=(',', ':'), sort_keys=True).encode()
        d_ = os.path.join(w, '.seri', 'objects', oid_[:2])
        os.makedirs(d_, exist_ok=True)
        open(os.path.join(d_, oid_[2:]), 'wb').write(b'SRO1' + struct.pack('<I', len(h)) + h +
                                                      zstandard.ZstdCompressor().compress(content))
        return oid_
    import json as J
    arr = put('array', b'{}')
    tree = put('tree', J.dumps({'entries': [{'exec': False, 'id': arr, 'kind': 'array', 'name': 'data.arr'}]},
                               separators=(',', ':'), sort_keys=True).encode())
    who = {'email': 't@example.com', 'name': 'T', 'time': 1797000000, 'tz': '+0900'}
    parent = run('log', '--format=%H', '-n', '1', cwd=w, ok=False).stdout.strip() or None
    cm = put('commit', J.dumps({'author': who, 'committer': who, 'message': 'future\n', 'parents': [],
                                'software': '', 'tree': tree}, separators=(',', ':'), sort_keys=True,
                               ensure_ascii=False).encode())
    open(os.path.join(w, '.seri', 'refs', 'heads', 'future'), 'w', newline='\n').write(cm + '\n')
    before = sorted(os.listdir(os.path.join(clone, '.seri', 'refs', 'remotes', 'origin'))) \
        if os.path.isdir(os.path.join(clone, '.seri', 'refs', 'remotes', 'origin')) else []
    f = run('fetch', 'origin', cwd=clone, ok=False)
    after = sorted(os.listdir(os.path.join(clone, '.seri', 'refs', 'remotes', 'origin'))) \
        if os.path.isdir(os.path.join(clone, '.seri', 'refs', 'remotes', 'origin')) else []
    check('fetching a branch with an unknown object kind is refused', f.returncode != 0, f.stdout + f.stderr)
    check('... and no remote-tracking ref was added', 'future' not in after, str(after))
    g = run('gc', cwd=w, ok=False)
    check('gc in the source also stops (it cannot follow the unknown kind)', g.returncode != 0, g.stdout + g.stderr)
    os.remove(os.path.join(w, '.seri', 'refs', 'heads', 'future'))
finally:
    shutil.rmtree(root, ignore_errors=True)

# 6. (reference API) a file that changes while it is read is not recorded
sys.path.insert(0, os.path.join(HERE, '..'))
if not os.environ.get('SERI_BIN'):
    from seri import repo as R
    root = tempfile.mkdtemp(prefix='seri-write-')
    try:
        R.Repo.init(root)
        r = R.Repo(root)
        p = os.path.join(root, 'mix.wav')
        wav(p, n=96000)
        state = {'done': False}

        def log(msg):
            if 'mix.wav' in msg and not state['done']:       # "the DAW writes more" while seri reads
                state['done'] = True
                with open(p, 'ab') as f:
                    f.write(b'\0' * 64)
        try:
            r.add([p], log=log)
            ok = False
        except R.RepoError as e:
            ok = 'changed while it was being read' in str(e)
        check('a file that changes while seri reads it is refused', ok)
        check('... and the index does not have it', 'mix.wav' not in r.read_index())
    finally:
        shutil.rmtree(root, ignore_errors=True)
print(f'{fails} failed')
sys.exit(fails)
