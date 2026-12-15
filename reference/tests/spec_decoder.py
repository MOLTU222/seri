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


# ------------------------------------------------ B.5 float: exact integer arithmetic (no floats)
F32 = (23, 8, 127)                                   # fraction bits, exponent bits, bias
F64 = (52, 11, 1023)


def unpack_fp(bits, fmt):
    """(kind, sign, M, E): kind 'num' for finite (value = (-1)^sign * M * 2^E), 'inf', 'nan'."""
    q, ew, bias = fmt
    sign = bits >> (q + ew)
    e = (bits >> q) & ((1 << ew) - 1)
    frac = bits & ((1 << q) - 1)
    if e == (1 << ew) - 1:
        return ('nan' if frac else 'inf'), sign, 0, 0
    if e == 0:
        return 'num', sign, frac, 1 - bias - q
    return 'num', sign, frac | (1 << q), e - bias - q


def round_fp(sign, M, E, fmt):
    """Bits of RN-even((-1)^sign * M * 2^E) in fmt; overflow gives infinity."""
    q, ew, bias = fmt
    if M == 0:
        return sign << (q + ew)
    lead = E + M.bit_length() - 1
    quantum = max(lead, 1 - bias) - q                  # subnormals share the smallest quantum
    r = quantum - E
    if r <= 0:
        Q = M << -r
    else:
        Q, rest, half = M >> r, M & ((1 << r) - 1), 1 << (r - 1)
        if rest > half or (rest == half and Q & 1):
            Q += 1
    if Q >> (q + 1):                                   # rounding carried into a new binade
        Q >>= 1
        quantum += 1
    if Q < 1 << q:
        biased, frac = 0, Q
    else:
        biased, frac = quantum + q + bias, Q - (1 << q)
    if biased >= (1 << ew) - 1:
        return (sign << (q + ew)) | (((1 << ew) - 1) << q)
    return (sign << (q + ew)) | (biased << q) | frac


def fmul(a, b):
    """exact product of two unpacked numbers -> (sign, M, E)"""
    return a[1] ^ b[1], a[2] * b[2], a[3] + b[3]


def fadd(a, b):
    """exact sum of two finite numbers -> (sign, M, E); exact cancellation gives +0, -0 + -0 gives -0"""
    (sa, ma, ea), (sb, mb, eb) = a, b
    e = min(ea, eb)
    va = (-1 if sa else 1) * (ma << (ea - e))
    vb = (-1 if sb else 1) * (mb << (eb - e))
    v = va + vb
    if v == 0:
        return (1 if sa and sb else 0), 0, 0
    return (1 if v < 0 else 0), abs(v), e


def num(t):
    return t[1], t[2], t[3]


def gain_rule(base_bits, n, g0, dg):
    """B.5 gain: returns predicted binary32 bits, or None where the prediction is not defined."""
    b = unpack_fp(base_bits, F32)
    if b[0] != 'num':
        return None
    G0 = unpack_fp(g0, F64)
    if dg & ((1 << 63) - 1) == 0:
        g = g0
    else:
        DG = unpack_fp(dg, F64)
        t = round_fp(*fmul(('num', 0, n, 0), DG), F64)
        T = unpack_fp(t, F64)
        if T[0] != 'num':
            return None
        g = round_fp(*fadd(num(G0), num(T)), F64)
    G = unpack_fp(g, F64)
    if G[0] != 'num':
        return None
    p = round_fp(*fmul(b, G), F64)
    P_ = unpack_fp(p, F64)
    if P_[0] != 'num':
        return None
    out = round_fp(*num(P_), F32)
    if unpack_fp(out, F32)[0] != 'num':
        return None
    return out


def ilayer1(bits):
    """B.5 integer layer: RN-even(x * 2^23) clipped to 24 bits; NaN -> 0, +-inf -> the ends."""
    k, s_, M, E = unpack_fp(bits, F32)
    if k == 'nan':
        return 0
    if k == 'inf':
        return LO if s_ else HI
    E += 23
    if E >= 0:
        v = M << E
    else:
        r = -E
        v, rest, half = M >> r, M & ((1 << r) - 1), 1 << (r - 1)
        if rest > half or (rest == half and v & 1):
            v += 1
    v = -v if s_ else v
    return max(LO, min(HI, v))


def f32bits_exact(m, e):
    return round_fp(0, m, e, F32)                       # exact for the values used here


def cand(i):
    """(lo, hi) magnitude bits of the candidates of I = i (i != 0), B.5"""
    k = abs(i)
    lo = f32bits_exact(2 * k - 1, -24) + (k & 1)
    hi = 0x7F800000 if k in (1 << 23, HI) else f32bits_exact(2 * k + 1, -24) - (k & 1)
    return lo, hi


ZG = 0x34000000


def width(i):
    if i == 0:
        return 2 * ZG
    lo, hi = cand(i)
    return hi - lo + 1


def from_rank(r, i):
    if i == 0:
        neg, r = divmod(r, ZG)
        mag = r if r <= 0x33800000 else 0x7F800001 + (r - 0x33800001)
        return (neg << 31) | mag
    lo, hi = cand(i)
    if r > hi - lo:
        raise Refused('rank out of range')
    return (0x80000000 if i < 0 else 0) | (lo + r)


def read_ranks(data, ints):
    pos, out = 0, []

    def bitsget(nb):
        nonlocal pos
        v = 0
        for _ in range(nb):
            if pos >> 3 >= len(data):
                raise Refused('ranks truncated')
            v = (v << 1) | ((data[pos >> 3] >> (7 - (pos & 7))) & 1)
            pos += 1
        return v
    for i in ints:
        W = width(i)
        r = 0
        if W > 1:
            b = W.bit_length() - 1
            cut = (1 << (b + 1)) - W
            r = bitsget(b)
            if r >= cut:
                r = ((r << 1) | bitsget(1)) - cut
        u = from_rank(r, i)
        if ilayer1(u) != i:
            raise Refused('rank gives another I')
        out.append(u)
    if (pos + 7) >> 3 != len(data) or (pos & 7 and data[-1] & ((1 << (8 - (pos & 7))) - 1)):
        raise Refused('rank padding')
    return out


def uleb(b, p, end):
    v = 0
    for k in range(5):
        if p >= end:
            raise Refused('gap truncated')
        c = b[p]
        p += 1
        v |= (c & 0x7F) << (7 * k)
        if not c & 0x80:
            if k and c == 0:
                raise Refused('gap not shortest')
            return v, p
    raise Refused('gap too long')


def fdelta(base, blob, depth):
    """B.3/B.5 fdelta: base is a list of binary32 bit patterns."""
    if blob[:4] != b'SFD1' or len(blob) < 9:
        raise Refused('fdelta magic')
    flags, dlen = struct.unpack('<BI', blob[4:9])
    if flags == 0:
        body = blob[9:]
    elif flags == 1:
        body = zd(blob[9:])
    else:
        raise Refused('fdelta flags')
    if len(body) != dlen or len(body) < 4:
        raise Refused('fdelta length')
    N = len(base)
    count = struct.unpack('<I', body[:4])[0]
    if not 1 <= count <= min(N, 65536):
        raise Refused('segment count')
    out, p = [], 4
    for _ in range(count):
        if p + 9 > len(body):
            raise Refused('segment header')
        mode, ln, plen = struct.unpack('<BII', body[p:p + 9])
        p += 9
        end = p + plen
        s0 = len(out)
        if ln < 1 or s0 + ln > N or end > len(body):
            raise Refused('segment range')
        bs = base[s0:s0 + ln]
        if mode == 0:
            if plen:
                raise Refused('same with data')
            out += bs
        elif mode == 3:
            if plen != 4 * ln:
                raise Refused('literal length')
            out += list(struct.unpack(f'<{ln}I', body[p:end]))
        elif mode == 1:
            if plen < 20:
                raise Refused('gain length')
            g0, dg, ne = struct.unpack('<QQI', body[p:p + 20])
            for v in (g0, dg):
                if (v >> 52) & 0x7FF == 0x7FF:
                    raise Refused('non-finite gain')
            q, prev, idx = p + 20, -1, []
            for _ in range(ne):
                gap, q = uleb(body, q, end)
                prev += 1 + gap
                if prev >= ln:
                    raise Refused('exception position')
                idx.append(prev)
            if end - q != 4 * ne:
                raise Refused('exception words')
            words = dict(zip(idx, struct.unpack(f'<{ne}I', body[q:end])))
            for n_ in range(ln):
                if n_ in words:
                    out.append(words[n_])
                else:
                    v = gain_rule(bs[n_], n_, g0, dg)
                    if v is None:
                        raise Refused('undefined prediction outside the exceptions')
                    out.append(v)
        elif mode == 2:
            if plen < 4:
                raise Refused('split length')
            il = struct.unpack('<I', body[p:p + 4])[0]
            if 4 + il > plen:
                raise Refused('split range')
            R = np.array([ilayer1(v) for v in bs], np.int64)
            ix = diff(R, body[p + 4:p + 4 + il], None)
            if len(ix) != ln or (len(ix) and (ix.min() < LO or ix.max() > HI)):
                raise Refused('split integers')
            out += read_ranks(body[p + 4 + il:end], [int(v) for v in ix])
        else:
            raise Refused('segment mode')
        p = end
    if len(out) != N or p != len(body):
        raise Refused('segments do not cover the block')
    return out


def pcm_check(c):
    """B.1 pcm: i (1..32 bits, 4 bytes) or f (32 bits, 4 bytes / 64 bits, 8 bytes); nothing else."""
    if len(c) < 10:
        raise Refused('pcm short')
    kind, bits, n = chr(c[0]), c[1], struct.unpack('<Q', c[2:10])[0]
    if not ((kind == 'i' and 1 <= bits <= 32) or (kind == 'f' and bits in (32, 64))):
        raise Refused('pcm type')
    w = 8 if bits == 64 else 4
    if len(c) != 10 + w * n:
        raise Refused('pcm length')
    if kind == 'i' and n:
        x = np.frombuffer(c[10:], '<i4').astype(np.int64)
        if x.min() < -(1 << (bits - 1)) or x.max() >= 1 << (bits - 1):
            raise Refused('pcm range')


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
        w = 8 if prm['bits'] == 64 else 4                # B.3: as many planes as bytes per sample
        u = zd(body)
        if len(u) != w * n:
            raise Refused('len')
        c = prm['kind'].encode() + bytes([prm['bits']]) + struct.pack('<Q', n) + \
            np.frombuffer(u, np.uint8).reshape(w, n).T.copy().tobytes()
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
    elif enc == 'fdelta':
        if set(prm) != {'base', 'depth', 'n'} or h['deps'] != [prm['base']] or not 1 <= prm['depth'] <= 64:
            raise Refused('fdelta parameters')
        bt, bc = read(prm['base'], depth + 1)
        if bt != 'pcm' or bc[0:2] != b'f\x20' or struct.unpack('<Q', bc[2:10])[0] != prm['n']:
            raise Refused('fdelta base')
        base = list(struct.unpack(f'<{prm["n"]}I', bc[10:]))
        c = b'f\x20' + struct.pack('<Q', prm['n']) + struct.pack(f'<{prm["n"]}I', *fdelta(base, body, depth))
    else:
        raise Refused('enc')
    if t not in ('blob', 'pcm', 'audio', 'tree', 'commit', 'tag'):
        raise Refused('unknown object type')          # array, image, ... are reserved, not readable in v1.0
    if t == 'pcm':
        pcm_check(c)
    if oid(t, c) != i:
        raise Refused('id mismatch')
    if t in ('audio', 'tree', 'commit', 'tag'):
        obj = json.loads(c)
        if json.dumps(obj, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode() != c:
            raise Refused('JSON not canonical')
        if t == 'tree':
            for e in obj.get('entries', []):
                if e.get('kind') not in ('blob', 'audio', 'tree'):
                    raise Refused('tree entry kind')
        if t == 'audio':                               # B.6: format kinds
            f = obj.get('format', {})
            kinds = ('wav', 'rf64', 'bw64', 'w64', 'aiff', 'aifc-le', 'caf', 'flac')
            want = {'kind', 'sample', 'bits', 'channels', 'rate'}
            if f.get('kind') != 'flac':
                want |= {'prefix', 'payload'} | ({'order'} if f.get('kind') == 'caf' else set())
            if f.get('kind') not in kinds or set(f) != want or (f.get('kind') == 'caf' and f['order'] not in ('le', 'be')):
                raise Refused('audio format')
            if not ((f['sample'] == 'i' and f['bits'] in (8, 16, 24, 32)) or (f['sample'] == 'f' and f['bits'] in (32, 64))):
                raise Refused('audio sample type')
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
