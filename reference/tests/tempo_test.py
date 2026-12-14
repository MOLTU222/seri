"""Time changes with --effort max: varispeed and atempo of a 70 s file, through the real commands.
Reference implementation only (the size check is about this encoder, not the format)."""
import os, shutil, subprocess, sys
HERE = os.path.dirname(os.path.abspath(__file__))
SERI = os.path.join(HERE, '..', 'bin', 'seri')
CMD = [os.environ['SERI_BIN']] if os.environ.get('SERI_BIN') else [sys.executable, SERI]
W = os.path.join(HERE, 'work_tempo')
fails = 0

def run(*a, **k):
    return subprocess.run(list(a), cwd=W, capture_output=True, text=True, **k)

def seri(*a):
    r = run(*CMD, *a)
    if r.returncode:
        print(r.stdout, r.stderr)
        raise SystemExit(f'seri {" ".join(a)} failed')
    return r

def ff(*a):
    subprocess.run(['ffmpeg', '-v', 'error', '-y', *a], cwd=W, check=True)

def size():
    return int(seri('count-objects').stdout.split()[2].replace(',', ''))

def expect(ok, what):
    global fails
    print(f'  [{"ok" if ok else "FAIL"}] {what}')
    fails += 0 if ok else 1

shutil.rmtree(W, ignore_errors=True)
os.makedirs(W)
# 66 s of synthetic music (melodic and percussive sections, not periodic)
import numpy as np, soundfile as sf
sys.path.insert(0, os.path.join(HERE, '..', '..'))
rng = np.random.default_rng(7)
t = np.arange(66 * 48000) / 48000
x = np.zeros_like(t)
for k in range(140):                                   # notes: random pitch, start, length, decay
    f0, t0, d = 110 * 2 ** (rng.integers(0, 36) / 12), rng.uniform(0, 65), rng.uniform(0.2, 1.5)
    m = (t >= t0) & (t < t0 + d)
    tt = t[m] - t0
    x[m] += 0.15 * np.exp(-3 * tt) * (np.sin(2 * np.pi * f0 * tt) + 0.4 * np.sin(4 * np.pi * f0 * tt))
for t0 in np.cumsum(rng.uniform(0.15, 0.6, 200)):      # hits: filtered noise bursts
    i = int(t0 * 48000)
    if i < len(x) - 4800:
        x[i:i + 4800] += 0.2 * rng.standard_normal(4800) * np.exp(-np.arange(4800) / 600)
sf.write(os.path.join(W, 'song.wav'), x / np.max(np.abs(x)) * 0.5, 48000, subtype='PCM_24')
seri('init'); seri('add', 'song.wav'); seri('commit', '-m', 'original')
cases = [('varispeed -3%', ['-af', 'asetrate=46560,aresample=48000']),
         ('atempo 3% faster', ['-af', 'atempo=1.03'])]
for name, af in cases:
    ff('-i', 'song.wav', *af, '-c:a', 'pcm_s24le', 'new.wav')
    whole = len(subprocess.run(['ffmpeg', '-v', 'error', '-i', 'new.wav', '-c:a', 'flac', '-f', 'flac', '-'], cwd=W,
                               capture_output=True).stdout)
    seri('switch', '-c', name.replace(' ', '_').replace('%', 'pc'))
    os.replace(os.path.join(W, 'new.wav'), os.path.join(W, 'song.wav'))
    before = size()
    seri('add', '--effort', 'max', 'song.wav')
    seri('commit', '-m', name)
    added = size() - before
    print(f'  {name}: stored {added:,} bytes = {100 * added / whole:.1f}% of FLAC')
    limit = 0.6 if 'varispeed' in name else 0.95       # WSOLA helps speech and drums more than held chords
    expect(added < limit * whole, f'{name}: smaller than {int(limit * 100)}% of FLAC')
    seri('fsck')
    seri('switch', 'main')
    seri('restore', '--source', 'main', 'song.wav')
print(f'\n{fails} failures')
sys.exit(1 if fails else 0)
