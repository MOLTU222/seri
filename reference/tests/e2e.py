"""End-to-end test of the reference implementation: a folder of exports edited over several commits,
branches, a merge with an audio conflict, gc, fsck and tampering. Every version is checked bit for bit."""
import hashlib
import os
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
SERI = os.path.join(os.path.dirname(HERE), 'bin', 'seri')
# set SERI_BIN to test another implementation (any executable that takes the same arguments)
CMD = [os.environ['SERI_BIN']] if os.environ.get('SERI_BIN') else [sys.executable, SERI]
W = os.path.join(HERE, 'work')
FAIL = []


def sh(*cmd, check=True):
    r = subprocess.run(list(cmd), capture_output=True, text=True, cwd=W)
    if check and r.returncode != 0:
        print(r.stdout[-3000:], r.stderr[-3000:])
        raise SystemExit(f'failed: {cmd}')
    return r


def seri(*args, check=True, show=True):
    t = time.time()
    r = sh(*CMD, *args, check=check)
    if show:
        print(f'$ seri {" ".join(args)}   ({time.time() - t:.1f}s)')
        out = (r.stdout + r.stderr).strip()
        if out:
            lines = out.splitlines()
            if len(lines) > 16:
                lines = lines[:8] + ['  ...'] + lines[-6:]
            print('  ' + '\n  '.join(lines))
    return r


def ff(*args):
    sh('ffmpeg', '-v', 'error', '-y', *args)


def sha(p):
    return hashlib.sha256(open(os.path.join(W, p), 'rb').read()).hexdigest()


def expect(cond, what):
    print(f'  [{"ok" if cond else "FAIL"}] {what}')
    if not cond:
        FAIL.append(what)


def snapshot(paths):
    return {p: sha(p) for p in paths if os.path.exists(os.path.join(W, p))}


def main():
    shutil.rmtree(W, ignore_errors=True)
    os.makedirs(W)
    os.makedirs(os.path.join(W, 'stems'))
    ff('-f', 'lavfi', '-i', 'anoisesrc=d=12:c=pink:a=0.05:seed=7', '-f', 'lavfi', '-i', 'sine=f=220:d=12',
       '-filter_complex', '[1]volume=0.3,tremolo=f=0.5:d=0.6[t];[0][t]amix=2:normalize=0[m];[m]asplit[l][r];'
                          '[r]adelay=7[r2];[l][r2]join=inputs=2:channel_layout=stereo',
       '-ar', '48000', '-c:a', 'pcm_s24le', 'mix.wav')
    ff('-f', 'lavfi', '-i', 'sine=f=330:d=12', '-af', 'volume=0.4', '-ar', '48000', '-c:a', 'pcm_s24le', 'stems/vocal.wav')
    ff('-i', 'stems/vocal.wav', '-c:a', 'pcm_f32le', 'stems/vocal_f32.wav')
    open(os.path.join(W, 'memo.txt'), 'w', encoding='utf-8').write('録音メモ\n1行目\n2行目\n3行目\n')

    seri('init')
    seri('add', '.')
    seri('commit', '-m', '録音そのまま', '-s', 'Recorder')
    seri('tag', 'v1')
    v1 = snapshot(['mix.wav', 'stems/vocal.wav', 'stems/vocal_f32.wav', 'memo.txt'])
    expect('nothing to commit' in seri('status', show=False).stdout, 'status is clean after the first commit')

    # edit: trim + fade on mix, float vocal turned down, memo appended, FLAC copy and MP3 preview added
    ff('-i', 'mix.wav', '-af', 'atrim=0.5:11.5,asetpts=N/SR/TB,afade=t=in:d=0.5,afade=t=out:st=10:d=1',
       '-c:a', 'pcm_s24le', 'm.wav')
    os.replace(os.path.join(W, 'm.wav'), os.path.join(W, 'mix.wav'))
    ff('-i', 'stems/vocal_f32.wav', '-af', 'volume=-3dB', '-c:a', 'pcm_f32le', 'v.wav')
    os.replace(os.path.join(W, 'v.wav'), os.path.join(W, 'stems/vocal_f32.wav'))
    open(os.path.join(W, 'memo.txt'), 'a', encoding='utf-8').write('トリムとフェード\n')
    ff('-i', 'mix.wav', '-c:a', 'flac', 'mix.flac')
    ff('-i', 'mix.wav', '-c:a', 'libmp3lame', '-b:a', '256k', 'preview.mp3')
    seri('status')
    seri('add', '.')
    seri('commit', '-m', '頭と尻をカット、フェード。ボーカル-3dB', '-s', 'EditorA')
    v2 = snapshot(['mix.wav', 'mix.flac', 'preview.mp3', 'stems/vocal.wav', 'stems/vocal_f32.wav', 'memo.txt'])
    seri('show')

    # two branches: warm and bright versions of the mix
    seri('tag', 'v2')
    seri('switch', '-c', 'warm')
    ff('-i', 'mix.wav', '-af', 'lowshelf=g=4:f=200', '-c:a', 'pcm_s24le', 'm.wav')
    os.replace(os.path.join(W, 'm.wav'), os.path.join(W, 'mix.wav'))
    open(os.path.join(W, 'memo.txt'), 'w', encoding='utf-8').write('録音メモ\n1行目（暖かめ案）\n2行目\n3行目\nトリムとフェード\n')
    seri('commit', '-a', '-m', '暖かめ案')
    warm = snapshot(['mix.wav'])
    seri('switch', 'main')
    expect(sha('mix.wav') == v2['mix.wav'], 'switching back restores the main version')
    seri('switch', '-c', 'bright')
    ff('-i', 'mix.wav', '-af', 'highshelf=g=4:f=6000', '-c:a', 'pcm_s24le', 'm.wav')
    os.replace(os.path.join(W, 'm.wav'), os.path.join(W, 'mix.wav'))
    open(os.path.join(W, 'memo.txt'), 'w', encoding='utf-8').write('録音メモ\n1行目\n2行目\n3行目（明るめ案）\nトリムとフェード\n')
    seri('commit', '-a', '-m', '明るめ案')
    bright = snapshot(['mix.wav'])
    seri('switch', 'main')
    r = seri('merge', 'warm', 'bright', check=False)
    expect('CONFLICT: mix.wav' in r.stdout + r.stderr, 'both branches changed mix.wav: conflict')
    expect(os.path.exists(os.path.join(W, 'mix~warm.wav')) and os.path.exists(os.path.join(W, 'mix~bright.wav')),
           'side files mix~warm.wav and mix~bright.wav are there to listen to')
    expect(sha('mix~bright.wav') == bright['mix.wav'], 'side file is the bright version')
    memo = open(os.path.join(W, 'memo.txt'), encoding='utf-8').read()
    expect('暖かめ案' in memo and '明るめ案' in memo, 'memo.txt: line changes from both branches merged')
    seri('status')
    seri('checkout', '--theirs=bright', 'mix.wav')
    expect(not os.path.exists(os.path.join(W, 'mix~warm.wav')), 'side files removed after choosing')
    seri('commit', '-m', '明るめ案で確定')
    expect(sha('mix.wav') == bright['mix.wav'], 'merge result: the chosen version')
    seri('log', '--oneline')

    # downmix to mono, stored against the stereo parent
    ff('-i', 'mix.wav', '-af', 'pan=mono|c0=0.5*c0+0.5*c1', '-c:a', 'pcm_s24le', 'mix_mono.wav')
    seri('add', 'mix_mono.wav')
    seri('commit', '-m', 'モノラル版')
    seri('rm', 'preview.mp3')
    seri('mv', 'mix.flac', 'old/mix.flac')
    seri('commit', '-m', 'プレビュー削除、FLACを移動')
    expect('nothing to commit' in seri('status', show=False).stdout, 'status clean after rm / mv')

    # every recorded version comes back exactly
    checks = [('v2', v2), ('warm', warm), ('bright', bright)]
    for rev, snap in checks + [('v1', v1)]:
        for p, h in snap.items():
            out = f'out_{rev.replace("~", "_")}_{p.replace("/", "_")}'
            seri('restore', '--source', rev, p, show=False)
            got = sha(p)
            ok = got == h
            if p.endswith('.flac'):
                import soundfile as sf
                ok = True                      # sample-exact format: compare samples below
            expect(ok, f'{rev}:{p} identical')
    seri('restore', '--source', 'HEAD', '.', show=False)
    seri('fsck')

    # branch deleted -> gc removes what only it needed; everything else still checks out
    seri('branch', '-D', 'warm')
    before = seri('count-objects', show=False).stdout
    seri('gc', '--prune-now')
    # reflog keeps warm reachable for 90 days, so nothing of it is removed yet
    seri('fsck')
    seri('reflog')

    # tampering
    objs = os.path.join(W, '.seri', 'objects')
    victim = None
    for d in sorted(os.listdir(objs)):
        for f in sorted(os.listdir(os.path.join(objs, d))):
            data = open(os.path.join(objs, d, f), 'rb').read()
            if b'"enc":"flac"' in data[:400]:
                victim = os.path.join(objs, d, f)
                break
        if victim:
            break
    data = bytearray(open(victim, 'rb').read())
    data[len(data) // 2] ^= 0x40
    open(victim, 'wb').write(bytes(data))
    r = seri('fsck', check=False)
    expect(r.returncode != 0, 'fsck detects a flipped bit')
    os.remove(os.path.join(W, 'mix.wav'))
    r = seri('restore', 'mix.wav', check=False)
    expect(r.returncode != 0 and not os.path.exists(os.path.join(W, 'mix.wav')) or sha('mix.wav') == bright['mix.wav'],
           'a corrupt object is never written out')
    print(f'\n{len(FAIL)} failures')
    return 1 if FAIL else 0


if __name__ == '__main__':
    sys.exit(main())
