"""Audio files as objects (spec: "中間表現", "オブジェクトとID" audio).

audio object (canonical JSON):
  format  {kind: wav|rf64|bw64|w64|aiff|aifc-le|caf|flac, sample: i|f, bits, channels, rate, [prefix, payload], [order]}  how to rebuild
  parts   blob id of the bytes around the samples (wav/aiff headers, metadata, padding) or null (flac)
  frames  samples per channel
  block, carry, restart   block settings used (samples, samples, blocks); block is the nominal length
  blocks  [[pcm id per channel] per block]
  lens    [length of each block in samples]  -- blocks may differ in length (content-defined cuts later)
  file    {sha256, size, exact: bytes|samples}   the original file; exact=samples means only the
          samples are guaranteed (FLAC is re-encoded on checkout)
"""
import time

import re
import numpy as np
from scipy.signal import fftconvolve

from . import engine as E
from . import formats as F
from .objects import PCM, ObjectError, is_id

HOP = 480


def _int(v):
    """A JSON integer (true/false are not integers)."""
    return isinstance(v, int) and not isinstance(v, bool)


def check_audio(a):
    need = {'format', 'parts', 'frames', 'block', 'carry', 'restart', 'blocks', 'lens', 'file'}
    if set(a) != need:
        raise ObjectError('bad audio object')
    f = a['format']
    kind = f.get('kind')
    keys = {'kind', 'sample', 'bits', 'channels', 'rate'}
    if kind != 'flac':
        keys |= {'prefix', 'payload'} | ({'order'} if kind == 'caf' else set())
    if kind not in ('wav', 'rf64', 'bw64', 'w64', 'aiff', 'aifc-le', 'caf', 'flac') or set(f) != keys:
        raise ObjectError('bad audio format')
    if kind == 'caf' and f['order'] not in ('le', 'be'):
        raise ObjectError('bad audio format')
    s, b = f.get('sample'), f.get('bits')
    if not ((s == 'i' and b in (8, 16, 24, 32)) or (s == 'f' and b in (32, 64))):
        raise ObjectError('bad audio sample type')
    if kind == 'flac' and (s != 'i' or b not in (16, 24)):
        raise ObjectError('bad audio sample type')
    ch = f.get('channels')
    if not _int(ch) or not 1 <= ch <= 64 or not _int(a['frames']) or not _int(a['block']) or a['block'] < 1:
        raise ObjectError('bad audio shape')
    if (a['parts'] is None) != (f['kind'] == 'flac') or (a['parts'] is not None and not is_id(a['parts'])):
        raise ObjectError('bad audio parts')
    lens = a['lens']
    if (not isinstance(lens, list) or len(lens) != len(a['blocks']) or
            not all(_int(v) and v >= 1 for v in lens) or sum(lens) != a['frames']):
        raise ObjectError('bad audio block lengths')
    if any(len(b) != ch or not all(is_id(i) for i in b) for b in a['blocks']):
        raise ObjectError('bad audio block table')
    fl = a['file']
    if (not isinstance(fl, dict) or set(fl) != {'sha256', 'size', 'exact'} or not isinstance(fl['sha256'], str) or
            not re.fullmatch(r'[0-9a-f]{64}', fl['sha256']) or not _int(fl['size']) or fl['size'] < 0 or
            fl['exact'] not in ('bytes', 'samples')):
        raise ObjectError('bad audio file record')


def block_starts(a):
    """Start frame of every block, plus the total at the end."""
    return np.concatenate([[0], np.cumsum(a['lens'])]).astype(np.int64).tolist()


def _features(chans):
    x = np.sum(np.stack([np.asarray(c, np.float64) for c in chans]), axis=0)
    n = len(x) // HOP
    if n == 0:
        return np.zeros(0)
    e = np.sqrt(np.mean(x[:n * HOP].reshape(n, HOP) ** 2, axis=1))
    return np.log(e + 1.0)


def window_spec(a, ch, s, e):
    """Frames [s, e) of channel ch of audio object a, as a window over its blocks."""
    s, e = max(0, s), min(a['frames'], e)
    if e <= s:
        return None
    import bisect
    st = block_starts(a)
    j0, j1 = bisect.bisect_right(st, s) - 1, bisect.bisect_right(st, e - 1) - 1
    return {'cat': [a['blocks'][j][ch] for j in range(j0, j1 + 1)], 'off': s - st[j0], 'len': e - s}


def iter_blocks(store, a):
    for ids, n in zip(a['blocks'], a['lens']):
        xs = [store.pcm(i).x for i in ids]
        if any(len(x) != n for x in xs):
            raise ObjectError('block length does not match the audio object')
        yield xs


class Reference:
    """A stored audio object used as a source of delta bases, aligned to the new file."""

    def __init__(self, label, store, obj):
        self.label, self.store, self.a = label, store, obj
        self.starts = None

    def usable(self, src):
        f = self.a['format']
        if f['rate'] != src.rate:
            return False
        if f['sample'] == 'f' and f['bits'] == 32:             # float32: same-position fdelta only
            return src.sample == 'f' and src.bits == 32
        return f['sample'] == 'i' and f['bits'] <= 24

    @property
    def is_float(self):
        return self.a['format']['sample'] == 'f'

    def plan(self, src, L, margin=0):
        fn = np.concatenate([_features(src.read(s, min(s + L, src.frames))) for s in range(0, src.frames, L)] or [np.zeros(0)])
        fp = np.concatenate([_features(ch) for ch in iter_blocks(self.store, self.a)] or [np.zeros(0)])
        Lf = L // HOP
        starts, prev = [], None
        for i in range((src.frames + L - 1) // L):
            seg = fn[i * Lf:(i + 1) * Lf]
            expect = i * Lf if prev is None else prev + Lf
            k = expect
            if len(seg) > 10 and len(fp) > len(seg) and np.std(seg) > 1e-3:
                x = seg - seg.mean()
                c = fftconvolve(fp, x[::-1], mode='valid')
                cs = np.concatenate([[0.0], np.cumsum(fp)])
                cs2 = np.concatenate([[0.0], np.cumsum(fp * fp)])
                m = len(seg)
                mu = (cs[m:] - cs[:-m]) / m
                var = np.maximum((cs2[m:] - cs2[:-m]) / m - mu * mu, 1e-12)
                r = c / (np.sqrt(var) * np.std(seg) * m)
                best = int(np.argmax(r))
                e_ = min(max(expect, 0), len(r) - 1)
                if r[best] > 0.3 and r[e_] < r[best] - 0.05:
                    # clear jump: start from the best match, but keep "continues where the last block
                    # ended" as a second candidate (tried only when the first gives a poor diff)
                    starts.append([best * HOP] + ([e_ * HOP] if abs(best - e_) * HOP > margin else []))
                    prev = best
                    continue
                elif r[best] > 0.3 and abs(best - e_) * HOP > margin:
                    # close call between "continues where the last block ended" and "best match":
                    # try both (the in-block aligner only resyncs within the window)
                    starts.append([e_ * HOP, best * HOP])
                    prev = k
                    continue
            starts.append([k * HOP])
            prev = k
        self.starts = starts

    def same_block(self, i, c, n):
        """float32: the reference's block i of channel c, if it is a float32 block of the same length."""
        a = self.a
        f = a['format']
        if f.get('sample') != 'f' or f.get('bits') != 32 or i >= len(a['blocks']) or c >= len(a['blocks'][i]):
            return None
        return a['blocks'][i][c] if a['lens'][i] == n else None

    def windows(self, i, n, margin):
        """For new block i of length n: one {channel: window} per candidate start in the reference."""
        if self.is_float:
            return [{}]
        ch = self.a['format']['channels']
        return [{c: window_spec(self.a, c, s - margin, s + n + margin) for c in range(ch)} for s in self.starts[i]]


def build(store, src, refs, cfg, log=print):
    """Store the samples of an opened audio file; returns the audio object (dict)."""
    rate = src.rate
    L = max(int(round(cfg['block_seconds'] * rate)), min(rate, src.frames) or 1)
    C = min(int(round(cfg['carry_seconds'] * rate)), E.PREFIX - 2, L)
    R = int(cfg['restart_blocks'])
    M = int(cfg['margin_seconds'] * rate)
    budget_f = cfg['budget_factor']
    refs = [r for r in refs if r.usable(src)]
    t0 = time.time()
    for r in refs:
        if not r.is_float:
            r.plan(src, L, M)
    if refs:
        log(f'    aligned against {", ".join(r.label for r in refs)} ({time.time() - t0:.1f} s)')
    nblk = (src.frames + L - 1) // L
    blocks, prev, stored = [], [None] * src.channels, 0
    for i in range(nblk):
        s, e = i * L, min((i + 1) * L, src.frames)
        chans = src.read(s, e)
        if not src.packs_exactly(s, e, chans):
            raise F.FormatError('samples do not repack to the same bytes')
        restart = R <= 0 or i % R == 0
        ids, notes = [], []
        wins = [(r, w) for r in refs for w in r.windows(i, e - s, M)]
        for c, x in enumerate(chans):
            pcm = PCM(src.sample, src.bits, x)
            cands = []
            for r, w in wins:
                rch = len(w)
                order = ([c] if c < rch else []) + [j for j in range(rch) if j != c]
                for j in order[:2]:
                    if w[j]:
                        cands.append((f'{r.label} ch{j + 1}', w[j]))
                if rch >= 2 and src.channels < rch and w[0] and w[1]:
                    cands.append((f'{r.label} (ch1+ch2)/2', {'mix': [w[0], w[1]]}))
            firsts = [next(w for rr, w in wins if rr is r) for r in refs]
            if len(refs) >= 2 and firsts[0].get(0) and firsts[1].get(0):
                cands.append((f'({refs[0].label}+{refs[1].label})/2', {'mix': [firsts[0][0], firsts[1][0]]}))
            hist = None
            if C and not restart and prev[c] is not None and src.sample == 'i':
                pid, px = prev[c]
                h = min(C, len(px))
                hist = ({'cat': [pid], 'off': len(px) - h, 'len': h}, px[-h:])
            fb = []
            if src.sample == 'f' and src.bits == 32:
                fb = [(f'{r.label} ch{c + 1}', r.same_block(i, c, len(x))) for r in refs]
                fb = [(lab, b) for lab, b in fb if b]
            oid, n, note = store.put_pcm(pcm, cands, hist, budget_f * len(x) / rate, cfg['keyframe_interval'], fb)
            stored += n
            ids.append(oid)
            notes.append(f'ch{c + 1} {note}')
            prev[c] = (oid, pcm.x)
        blocks.append(ids)
        log(f'    block {i + 1}/{nblk} ({s / rate:.0f}-{e / rate:.0f} s): ' + ', '.join(notes))
    parts = store.put_blob(src.blob) if src.kind != 'flac' else None
    obj = {'format': src.record, 'parts': parts, 'frames': src.frames, 'block': L, 'carry': C, 'restart': R,
           'blocks': blocks, 'lens': [min(L, src.frames - i * L) for i in range(nblk)], 'file': {'sha256': src.meta['file_sha256'], 'size': src.meta['file_bytes'],
                                      'exact': src.meta['exact']}}
    check_audio(obj)
    return obj, stored


def write_file(store, a, path):
    """Rebuild the file; returns its sha256. Raises if a bytes-exact file does not match."""
    parts = store.read(a['parts'])[1] if a['parts'] else b''
    w = F.Writer(path, a['format'], parts)
    for chans in iter_blocks(store, a):
        w.write(chans)
    return w.close()
