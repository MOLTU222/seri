"""Long-audio test: a 10-minute stereo 24-bit recording edited the usual ways.
Reports time, peak memory and stored size per commit, and checks every version bit for bit."""
import hashlib
import os
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
SERI = os.environ.get('SERI_BIN') or os.path.join(os.path.dirname(HERE), 'bin', 'seri')
W = os.path.join(HERE, 'work_long')
D = int(os.environ.get('LONG_SECONDS', 600))
ROWS = []
INS = (D // 60) * 30


def sh(*cmd):
    r = subprocess.run(list(cmd), capture_output=True, text=True, cwd=W)
    if r.returncode != 0:
        print(r.stdout[-3000:], r.stderr[-3000:])
        raise SystemExit(f'failed: {cmd}')
    return r


def seri(*args):
    wrap = ('import atexit,resource,runpy,sys;'
            'atexit.register(lambda: print("PEAK", resource.getrusage(resource.RUSAGE_SELF).ru_maxrss, file=sys.stderr));'
            f'sys.argv=["seri"]+sys.argv[1:];runpy.run_path({SERI!r}, run_name="__main__")')
    t = time.time()
    r = sh(sys.executable, '-c', wrap, *args)
    dt = time.time() - t
    peak = [int(l.split()[1]) // 1024 for l in r.stderr.splitlines() if l.startswith('PEAK')]
    return r.stdout, dt, peak[-1] if peak else 0


def ff(*args):
    sh('ffmpeg', '-v', 'error', '-y', *args)


def sha(p):
    h = hashlib.sha256()
    with open(os.path.join(W, p), 'rb') as f:
        for c in iter(lambda: f.read(1 << 22), b''):
            h.update(c)
    return h.hexdigest()


def size_objects():
    tot = 0
    for dp, _, fs in os.walk(os.path.join(W, '.seri', 'objects')):
        tot += sum(os.path.getsize(os.path.join(dp, f)) for f in fs)
    return tot


def put(src, dst='song.wav'):
    os.replace(os.path.join(W, src), os.path.join(W, dst))


def main():
    shutil.rmtree(W, ignore_errors=True)
    os.makedirs(W)
    print(f'making a {D // 60}-minute stereo 24-bit recording ...', flush=True)
    ff('-f', 'lavfi', '-i', f'anoisesrc=d={D}:c=pink:a=0.04:seed=5', '-f', 'lavfi', '-i', f'sine=f=196:d={D}',
       '-f', 'lavfi', '-i', f'sine=f=293:d={D}',
       '-filter_complex', '[1]volume=0.35,tremolo=f=0.7:d=0.7,vibrato=f=0.2:d=0.02[a];[2]volume=0.3,tremolo=f=1.3:d=0.6[b];'
                          '[0][a]amix=inputs=2:normalize=0[l];[0][b]amix=inputs=2:normalize=0[r];'
                          '[l][r]join=inputs=2:channel_layout=stereo',
       '-ar', '48000', '-c:a', 'pcm_s24le', 'song.wav')
    seri('init')
    shas = {}
    steps = [
        ('録音そのまま', None),
        ('2:10のノイズを0.3秒だけ下げた', lambda: ff('-i', 'song.wav', '-af', "volume=enable='between(t,130,130.3)':volume=0.1",
                                              '-c:a', 'pcm_s24le', 'x.wav')),
        ('0:20から3秒カット', lambda: ff('-i', 'song.wav', '-af', "aselect='not(between(t,20,23))',asetpts=N/SR/TB",
                                     '-c:a', 'pcm_s24le', 'x.wav')),
        (f'{INS // 60}:{INS % 60:02d}に5秒の新しい音を挿入', lambda: ff('-i', 'song.wav', '-f', 'lavfi', '-i', 'sine=f=440:d=5:r=48000',
                                         '-filter_complex', f'[0]atrim=0:{INS},asetpts=N/SR/TB[a];[0]atrim={INS},asetpts=N/SR/TB[c];'
                                         '[1]volume=0.3,aformat=channel_layouts=stereo[b];[a][b][c]concat=n=3:v=0:a=1',
                                         '-c:a', 'pcm_s24le', 'x.wav')),
        ('全体を-2dB', lambda: ff('-i', 'song.wav', '-af', 'volume=-2dB', '-c:a', 'pcm_s24le', 'x.wav')),
        ('モノラル化', lambda: ff('-i', 'song.wav', '-af', 'pan=mono|c0=0.5*c0+0.5*c1', '-c:a', 'pcm_s24le', 'x.wav')),
    ]
    prev_size = 0
    for i, (msg, make) in enumerate(steps):
        if make:
            make()
            put('x.wav')
        fsize = os.path.getsize(os.path.join(W, 'song.wav'))
        shas[i] = sha('song.wav')
        out, dt, peak = seri('add', 'song.wav')
        seri('commit', '-m', msg)
        seri('tag', f'v{i}')
        s = size_objects()
        ROWS.append((msg, fsize, s - prev_size, dt, peak))
        print(f'  {msg}: stored {s - prev_size:,} bytes for {fsize:,} ({100 * (s - prev_size) / fsize:.2f}%), '
              f'{dt:.0f} s, peak {peak} MB', flush=True)
        prev_size = s
    print('checking every version ...', flush=True)
    ok = True
    for i in range(len(steps)):
        out, dt, peak = seri('restore', '--source', f'v{i}', 'song.wav')
        same = sha('song.wav') == shas[i]
        ok &= same
        print(f'  v{i}: {"identical" if same else "DIFFERENT"}  ({dt:.1f} s, peak {peak} MB)', flush=True)
    out, dt, peak = seri('fsck')
    print('  fsck:', out.strip().splitlines()[-2].strip(), f'({dt:.0f} s, peak {peak} MB)')
    total_files = sum(r[1] for r in ROWS)
    print(f'\ntotal: originals {total_files:,} bytes, repository {size_objects():,} bytes '
          f'({100 * size_objects() / total_files:.1f}%)')
    print(f'all versions exact: {ok}')
    return 0 if ok else 1


if __name__ == '__main__':
    sys.exit(main())
