"""A decoder written only from the spec's appendix B (no code from seri is imported).
Run against tests/vectors: every "good" record must decode to content matching its id,
every "bad" record must be refused. This checks that appendix B is complete and correct."""
import hashlib
import io
import json
import os
import struct
import sys

import numpy as np
import soundfile as sf
import zstandard

V = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'vectors')
P = 48004
LO, HI = -8388608, 8388607


_C = r"""
#include <stdint.h>
void dense(int64_t *out, int64_t pos, int64_t n, const int64_t *ga, int64_t L, const int64_t *acc0,
           const int64_t *r, int q) {
    for (int64_t j = 0; j < n; j++) {
        int64_t acc = acc0[j];
        for (int64_t k = 1; k <= L; k++) acc += ga[k - 1] * out[pos + j - k];
        int64_t v = (acc + ((int64_t)1 << (q - 1))) >> q;
        if (v < -8388608) v = -8388608;
        if (v > 8388607) v = 8388607;
        out[pos + j] = v + r[j];
    }
}
"""


def _clib():
    import ctypes
    import subprocess
    import tempfile
    d = tempfile.mkdtemp()
    open(os.path.join(d, 'd.c'), 'w').write(_C)
    subprocess.run(['cc', '-O2', '-shared', '-fPIC', '-o', os.path.join(d, 'd.so'), os.path.join(d, 'd.c')], check=True)
    return ctypes.CDLL(os.path.join(d, 'd.so'))


class Refused(Exception):
    pass


def oid(t, c):
    return hashlib.sha256(f'{t} {len(c)}\0'.encode() + c).hexdigest()


def flac(b):
    if not b:
        return np.zeros(0, np.int64)
    x, _ = sf.read(io.BytesIO(b), dtype='int32')
    return x.astype(np.int64) >> 8


def zd(b, dict_content=None):
    d = zstandard.ZstdCompressionDict(dict_content, dict_type=zstandard.DICT_TYPE_RAWCONTENT) if dict_content else None
    try:
        o = zstandard.ZstdDecompressor(dict_data=d).decompressobj()
        out = o.decompress(b)
    except zstandard.ZstdError as e:
        raise Refused(f'zstd {e}')
    if not o.eof or o.unused_data:
        raise Refused('not exactly one zstd frame')
    return out


def pcm_content(kind, bits, x):
    body = np.asarray(x).astype('<i4' if kind == 'i' else '<u4').tobytes()
    return kind.encode() + bytes([bits]) + struct.pack('<Q', len(x)) + body


def pcm_parse(c):
    kind, bits, n = chr(c[0]), c[1], struct.unpack('<Q', c[2:10])[0]
    return kind, bits, np.frombuffer(c[10:], '<i4' if kind == 'i' else '<u4').astype(np.int64)


def read(i, depth=0):
    if depth > 64:
        raise Refused('too deep')
    p = os.path.join(V, 'objects', i[:2], i[2:])
    data = open(p, 'rb').read()
    if data[:4] != b'SRO1':
        raise Refused('magic')
    hl = struct.unpack('<I', data[4:8])[0]
    if hl > 4 << 20 or 8 + hl > len(data):
        raise Refused('header length')
    h = json.loads(data[8:8 + hl])
    body = data[8 + hl:]
    t, enc, prm = h['type'], h['enc'], h['p']
    if enc == 'raw':
        c = zd(body)
    elif enc == 'bindelta':
        if h['deps'] != [prm['base']]:
            raise Refused('deps')
        c = zd(body, read(prm['base'], depth + 1)[1])
    elif enc == 'flac':
        x = flac(body)
        if len(x) != prm['n']:
            raise Refused('len')
        c = pcm_content('i', prm['bits'], x)
    elif enc == 'planes':
        n = prm['n']
        u = zd(body)
        if len(u) != 4 * n:
            raise Refused('len')
        c = prm['kind'].encode() + bytes([prm['bits']]) + struct.pack('<Q', n) + \
            np.frombuffer(u, np.uint8).reshape(4, n).T.copy().tobytes()
    elif enc == 'f32int':
        k = flac(body)
        if len(k) != prm['n']:
            raise Refused('len')
        f = (k.astype(np.float64) / (1 << prm['s'])).astype(np.float32).view(np.uint32)
        c = pcm_content('f', 32, f)
    elif enc == 'delta':
        if not 1 <= prm['depth'] <= 64:
            raise Refused('depth')
        R = window(prm['base'], depth)
        hist = window(prm['hist'], depth) if prm.get('hist') else None
        ids = set(wids(prm['base'])) | (set(wids(prm['hist'])) if prm.get('hist') else set())
        if ids != set(h['deps']):
            raise Refused('deps')
        x = diff(R, body, hist)
        lim = 1 << (prm['bits'] - 1)
        if len(x) and (x.min() < -lim or x.max() >= lim):
            raise Refused('out of range')
        c = pcm_content('i', prm['bits'], x)
    else:
        raise Refused('enc')
    if oid(t, c) != i:
        raise Refused('id mismatch')
    if t in ('audio', 'tree', 'commit', 'tag'):
        obj = json.loads(c)
        if json.dumps(obj, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode() != c:
            raise Refused('JSON not canonical')
        if t == 'audio':                               # B.6: block lengths
            lens = obj.get('lens')
            if (not isinstance(lens, list) or len(lens) != len(obj.get('blocks', [])) or
                    not all(type(v) is int and v >= 1 for v in lens) or sum(lens) != obj.get('frames')):
                raise Refused('audio lens')
            fl = obj.get('file')
            if not isinstance(fl, dict) or fl.get('exact') not in ('bytes', 'samples'):
                raise Refused('audio file.exact')
        if t in ('commit', 'tag') and 'sig' in obj:    # B.6: optional signature {format, value}
            sg = obj['sig']
            if not isinstance(sg, dict) or set(sg) != {'format', 'value'} or not all(isinstance(v, str) for v in sg.values()) \
                    or not sg['format']:
                raise Refused('signature field')
    return t, c


def wids(w):
    return wids(w['mix'][0]) + wids(w['mix'][1]) if 'mix' in w else list(w['cat'])


def window(w, depth):
    if 'mix' in w:
        a, b = window(w['mix'][0], depth), window(w['mix'][1], depth)
        n = min(len(a), len(b))
        return (a[:n] + b[:n]) >> 1
    x = np.concatenate([pcm_parse(read(i, depth + 1)[1])[2] for i in w['cat']])
    if w['off'] < 0 or w['len'] < 0 or w['off'] + w['len'] > len(x):
        raise Refused('window range')
    return x[w['off']:w['off'] + w['len']]


def at(x, i):
    return int(x[i]) if 0 <= i < len(x) else 0


def rnd(v, q):
    return (v + (1 << (q - 1))) >> q


def clip(v):
    return min(max(v, LO), HI)


def diff(R, blob, hist):
    if blob[:4] != b'SRD1':
        raise Refused('diff magic')
    lh, lr, ll, lf = struct.unpack('<IIII', blob[4:20])
    if 20 + lh + lr + ll + lf != len(blob):
        raise Refused('diff lengths')
    head = json.loads(zd(blob[20:20 + lh]))
    KEYS = {0: (set(), set()), 1: ({'g', 'K'}, set()), 2: ({'ma', 'ar'}, {'lt'}), 3: ({'ma', 'ar', 'g', 'K'}, {'lt'}),
            4: (set(), set()), 5: ({'D', 'ma1', 'lt'}, set()), 6: ({'taps'}, set()),
            7: ({'ma', 'ar', 'mp'}, set())}
    for op in head['ops']:
        if op['t'] == 'ADD':
            if set(op) != {'t', 'n'}:
                raise Refused('ADD fields')
            continue
        req, opt = KEYS[op['m']]
        extra = set(op) - {'t', 'n', 'b', 'm', 'src'}
        if not req <= extra or not extra <= req | opt:
            raise Refused('op fields')
        if 'src' in op and (op['src'] != 1 or op['m'] not in (0, 1, 2, 3) or not ({'fir', 'rs', 'ola'} & set(head))):
            raise Refused('src')
    if not set(head) <= {'ops', 'fir', 'dense', 'res', 'rs', 'ola'} or len({'fir', 'dense', 'rs', 'ola'} & set(head)) > 1:
        raise Refused('header fields')
    p = 20 + lh
    if 'res' in head:
        if head['res'] != 'zstd':
            raise Refused('residual coding')
        nres = sum(o['n'] for o in head['ops'] if o['t'] == 'COPY')
        raw = zd(blob[p:p + lr])
        if len(raw) != 3 * nres:
            raise Refused('residual length')
        b = np.frombuffer(raw, np.uint8).astype(np.int64)
        u = b[:nres] | (b[nres:2 * nres] << 8) | (b[2 * nres:] << 16)
        res = (u >> 1) ^ -(u & 1)
    else:
        res = flac(blob[p:p + lr])
    lit, aux = flac(blob[p + lr:p + lr + ll]), flac(blob[p + lr + ll:p + lr + ll + lf])
    total = sum(o['n'] for o in head['ops'])
    out = [0] * (P + total)
    if hist is not None and len(hist):
        H = min(len(hist), P - 2)
        out[P - H:P] = [int(v) for v in hist[-H:]]
    Y = None
    if 'fir' in head:
        N, q = head['fir']['N'], head['fir']['q']
        if len(aux) != N:
            raise Refused('aux length')
        h = aux.astype(np.int64)
        x = np.concatenate([np.zeros(N // 2 - 1, np.int64), R, np.zeros(N // 2, np.int64)])
        acc = np.array([int(np.dot(h, x[i:i + N])) for i in range(len(R))], dtype=object) if len(R) < 0 else \
            np.convolve(x, h[::-1], mode='valid')[:len(R)]
        Y = np.clip((acc + (1 << (q - 1))) >> q, LO, HI)
    Rl = [int(v) for v in R]
    atR = lambda i: Rl[i] if 0 <= i < len(Rl) else 0
    if 'rs' in head:                                   # B.4 "resampling source", sample by sample
        h = head['rs']
        if set(h) != {'T', 'P', 'q', 'r', 'c', 'n'}:
            raise Refused('rs fields')
        T, Pp, q, rr, c, n = h['T'], h['P'], h['q'], h['r'], h['c'], h['n']
        if not (2 <= T <= 64 and T % 2 == 0 and 4 <= Pp <= 1024 and Pp & (Pp - 1) == 0 and 1 <= q <= 30
                and 2 ** 31 <= rr <= 2 ** 33 and abs(c) <= (len(R) + 65536) * 2 ** 32 and 0 <= n):
            raise Refused('rs range')
        if len(aux) != (Pp + 1) * T:
            raise Refused('rs table length')
        tab = [[int(aux[ph * T + k]) for k in range(T)] for ph in range(Pp + 1)]
        sh = 32 - (Pp.bit_length() - 1)
        Yl = []
        for i in range(n):
            pos = c + i * rr
            p = pos >> 32
            f = pos - (p << 32)
            ph, fr = f >> sh, f & ((1 << sh) - 1)
            acc = 0
            for k in range(T):
                hk = tab[ph][k] + (((tab[ph + 1][k] - tab[ph][k]) * fr) >> sh)
                acc += hk * atR(p - T // 2 + 1 + k)
            Yl.append(min(max((acc + (1 << (q - 1))) >> q, LO), HI))
        Y = np.array(Yl, dtype=np.int64)
    if 'ola' in head:                                  # B.4 "overlap-add source"
        h = head['ola']
        if set(h) != {'N', 'q', 't0', 'n', 's'}:
            raise Refused('ola fields')
        N, q, t0, n, st = h['N'], h['q'], h['t0'], h['n'], h['s']
        H = N // 2
        if not (64 <= N <= 16384 and N & (N - 1) == 0 and 1 <= q <= 30 and -N < t0 <= 0 and 0 <= n
                and len(st) <= n // H + 3 and all(abs(v) <= len(R) + 2 * N for v in st)):
            raise Refused('ola range')
        if len(aux) != H + 1:
            raise Refused('ola window length')
        w = [int(aux[m]) if m <= H else int(aux[N - m]) for m in range(N)]
        acc = [0] * n
        for k, sk in enumerate(st):
            tk = t0 + k * H
            for i in range(max(tk, 0), min(tk + N, n)):
                acc[i] += w[i - tk] * atR(sk + i - tk)
        Y = np.array([min(max((v + (1 << (q - 1))) >> q, LO), HI) for v in acc], dtype=np.int64)
    a = ri = li = 0
    for op in head['ops']:
        n = op['n']
        o = P + a
        if op['t'] == 'ADD':
            out[o:o + n] = [int(v) for v in lit[li:li + n]]
            li += n
            a += n
            continue
        r = res[ri:ri + n]
        ri += n
        m, b = op['m'], op['b']
        S = Y if op.get('src') else R
        if m in (1, 3):
            g, K = op['g'], op['K']

            def G(j):
                return (g[j // K] * (K - j % K) + g[j // K + 1] * (j % K)) // K
        if m == 0:
            for j in range(n):
                out[o + j] = clip(at(S, b + j)) + int(r[j])
        elif m == 1:
            for j in range(n):
                out[o + j] = clip((G(j) * at(S, b + j) + (1 << 27)) >> 28) + int(r[j])
        elif m in (2, 3):
            ma, ar, lt = op['ma'], op['ar'], op.get('lt', [])
            T = [at(S, b - 16 + i) for i in range(n + 32)]
            if m == 3:
                for i in range(n + 32):
                    gi = g[0] if i < 16 else (g[-1] if i >= n + 16 else G(i - 16))
                    T[i] = (gi * T[i] + (1 << 27)) >> 28
            for j in range(n):
                acc = sum(ma[k] * T[j + k] for k in range(33))
                acc += sum(ar[k] * out[o + j - 1 - k] for k in range(16))
                acc += sum(c * out[o + j - off] for off, c in lt)
                out[o + j] = clip(rnd(acc, 26)) + int(r[j])
        elif m == 4:
            d = head['dense']
            ga = np.ascontiguousarray(aux.astype(np.int64))
            acc0 = np.ascontiguousarray(np.array([d['ma'] * at(R, b + d['D'] + j) for j in range(n)], np.int64))
            arr = np.ascontiguousarray(np.array(out, np.int64))
            rr = np.ascontiguousarray(r.astype(np.int64))
            lib = _clib()
            lib.dense(arr.ctypes.data_as(__import__('ctypes').c_void_p), __import__('ctypes').c_int64(o),
                      __import__('ctypes').c_int64(n), ga.ctypes.data_as(__import__('ctypes').c_void_p),
                      __import__('ctypes').c_int64(len(ga)), acc0.ctypes.data_as(__import__('ctypes').c_void_p),
                      rr.ctypes.data_as(__import__('ctypes').c_void_p), __import__('ctypes').c_int(d['q']))
            out[o:o + n] = [int(v) for v in arr[o:o + n]]
        elif m == 5:
            D, ma1, lt = op['D'], op['ma1'], op['lt']
            for j in range(n):
                acc = ma1 * at(R, b + D + j) + sum(c * out[o + j - off] for off, c in lt)
                out[o + j] = clip(rnd(acc, 26)) + int(r[j])
        elif m == 7:                                   # B.5 model 7: ARX + memory polynomial
            ma, ar, mp = op['ma'], op['ar'], op['mp']
            if not (len(ma) == 33 and len(ar) == 16 and len(mp) == 56 and
                    all(type(c) is int and abs(c) <= 1 << 30 for c in ma + ar + mp)):
                raise Refused('model 7 fields')

            def terms(x):                              # odd p=2..5 then even p=2..5
                a_ = abs(x)
                o_, e_, odd, even = x, a_, [], []
                for _p in range(2, 6):
                    o_, e_ = (o_ * a_) >> 23, (e_ * a_) >> 23
                    odd.append(o_)
                    even.append(e_)
                return odd + even
            Tm = [terms(at(R, b - 3 + i)) for i in range(n + 6)]
            for j in range(n):
                acc = sum(ma[k] * at(R, b - 16 + j + k) for k in range(33))
                acc += sum(ar[k] * out[o + j - 1 - k] for k in range(16))
                for f in range(8):
                    acc += sum(mp[f * 7 + k] * Tm[j + k][f] for k in range(7))
                out[o + j] = clip(rnd(acc, 26)) + int(r[j])
        elif m == 6:
            for j in range(n):
                acc = sum(c * at(R, b - k + j) for k, c in op['taps'])
                out[o + j] = clip(rnd(acc, 26)) + int(r[j])
        else:
            raise Refused('model')
        a += n
    if ri != len(res) or li != len(lit):
        raise Refused('stream counts')
    return np.array(out[P:], np.int64)


def main():
    m = json.load(open(os.path.join(V, 'manifest.json'), encoding='utf-8'))
    fails = 0
    for g in m['good']:
        try:
            t, c = read(g['id'])
            ok = oid(t, c) == g['id']
        except Exception as e:
            ok = False
            print('   ', type(e).__name__, e)
        fails += not ok
        print(f'[{"ok" if ok else "FAIL"}] {g["enc"]:9s} {g["note"]}', flush=True)
    for b in m['bad']:
        try:
            read(b['id'])
            ok = False
        except Exception:
            ok = True
        fails += not ok
        print(f'[{"ok" if ok else "FAIL"}] refused: {b["why"]}')
    print(f'{fails} failures')
    return 1 if fails else 0


if __name__ == '__main__':
    sys.exit(main())
