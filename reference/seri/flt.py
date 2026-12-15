"""float32 差分 `fdelta`（仕様 B.3・B.5「float32 の差分」）の基準実装。

値 x（binary32 のビット列 u）を、整数の層 I(x) と、I から決まる候補集合の中での順位 rank に分ける。
  I(x) = RN_even(x * 2^23) を [-2^23, 2^23-1] に収めたもの（NaN は 0、+-inf は端）
  rank = 候補集合 C(I) の中での x の位置（C(I) は I(x) = I となる全ビット列を決まった順に並べたもの）
gain 区間では x を  RN32(RN64(exact64(base[n]) * g_n)),  g_n = g0 (dg = +-0) / RN64(g0 + RN64(n * dg))
で予測する。numpy の float64 の要素ごとの演算は IEEE 754 の正しく丸められた積・和で、FMA への融合も
FTZ もしない。仕様の規範は整数だけの手順で、tests/spec_decoder.py がそれを独立に実装して照合する。
"""
import struct

import numpy as np
import zstandard

MAGIC = b'SFD1'
SAME, GAIN, SPLIT, LITERAL = 0, 1, 2, 3
MAX_SEGMENTS = 65536
I_MIN, I_MAX = -(1 << 23), (1 << 23) - 1
ZERO_GROUP = 0x34000000                 # I = 0: candidates of one sign
POS_INF = 0x7F800000


class FDeltaError(ValueError):
    pass


# ------------------------------------------------------------------ layers
def ilayer(u):
    """I(x) for binary32 bit patterns u (uint32 array) -> int64."""
    with np.errstate(invalid='ignore'):
        f = np.asarray(u, np.uint32).view(np.float32).astype(np.float64)
        v = np.rint(f * 8388608.0)                              # exact: float32 -> float64, *2^23, RN-even
    v = np.where(np.isnan(v), 0.0, v)
    return np.clip(v, I_MIN, I_MAX).astype(np.int64)


def _ubits(v):
    """Bits of a positive float32 value that is exactly representable."""
    return int(np.float32(v).view(np.uint32))


def candidate_range(k):
    """For I = +-k (k >= 1): (lo, hi) of the magnitude bits (sign removed) of the candidates."""
    odd = k & 1
    lo = _ubits((2 * k - 1) / 16777216.0) + odd
    hi = POS_INF if k == 1 << 23 or k == I_MAX else _ubits((2 * k + 1) / 16777216.0) - odd
    return lo, hi


def width_of(i):
    """W(I): number of candidates (python int)."""
    if i == 0:
        return 2 * ZERO_GROUP
    lo, hi = candidate_range(abs(i))
    return hi - lo + 1


def _zero_rank(u):
    mag, neg = u & 0x7FFFFFFF, u >> 31
    r = mag if mag <= 0x33800000 else 0x33800001 + (mag - 0x7F800001)
    return r + neg * ZERO_GROUP


def _zero_bits(r):
    neg, r = divmod(r, ZERO_GROUP)
    mag = r if r <= 0x33800000 else 0x7F800001 + (r - 0x33800001)
    return (neg << 31) | mag


def to_rank(u, i):
    """Ranks of bit patterns u (uint32) given their I (int64). Raises if some u is not in C(I)."""
    u = np.asarray(u, np.uint32).astype(np.int64)
    out = np.empty(len(u), np.int64)
    for n in range(len(u)):                                     # reference: clarity over speed
        out[n] = _rank1(int(u[n]), int(i[n]))
    return out


def _rank1(u, i):
    if i == 0:
        mag = u & 0x7FFFFFFF
        if not (mag <= 0x33800000 or 0x7F800001 <= mag <= 0x7FFFFFFF):
            raise FDeltaError('value is not in the candidate set of I = 0')
        return _zero_rank(u)
    if (u >> 31) != (i < 0):
        raise FDeltaError('sign does not match I')
    lo, hi = candidate_range(abs(i))
    mag = u & 0x7FFFFFFF
    if not lo <= mag <= hi:
        raise FDeltaError('value is not in the candidate set of I')
    return mag - lo


def from_rank(r, i):
    if i == 0:
        if not 0 <= r < 2 * ZERO_GROUP:
            raise FDeltaError('rank out of range')
        return _zero_bits(r)
    lo, hi = candidate_range(abs(i))
    if not 0 <= r <= hi - lo:
        raise FDeltaError('rank out of range')
    return ((1 << 31) if i < 0 else 0) | (lo + r)


# ------------------------------------------------- truncated binary bit stream
class BitWriter:
    def __init__(self):
        self.acc, self.n, self.out = 0, 0, bytearray()

    def put(self, v, nbits):
        for k in range(nbits - 1, -1, -1):                      # most significant bit first
            self.acc = (self.acc << 1) | ((v >> k) & 1)
            self.n += 1
            if self.n == 8:
                self.out.append(self.acc)
                self.acc, self.n = 0, 0

    def done(self):
        if self.n:
            self.out.append(self.acc << (8 - self.n))
        return bytes(self.out)


class BitReader:
    def __init__(self, data):
        self.d, self.pos = data, 0                              # pos in bits

    def get(self, nbits):
        v = 0
        for _ in range(nbits):
            byte = self.pos >> 3
            if byte >= len(self.d):
                raise FDeltaError('rank stream truncated')
            v = (v << 1) | ((self.d[byte] >> (7 - (self.pos & 7))) & 1)
            self.pos += 1
        return v

    def finish(self):
        """Only zero padding to the next byte may follow."""
        if (self.pos + 7) >> 3 != len(self.d):
            raise FDeltaError('extra bytes after the rank stream')
        if self.pos & 7 and self.d[-1] & ((1 << (8 - (self.pos & 7))) - 1):
            raise FDeltaError('non-zero padding in the rank stream')


def put_rank(w, r, W):
    if W == 1:
        return
    b = W.bit_length() - 1
    cut = (1 << (b + 1)) - W
    if r < cut:
        w.put(r, b)
    else:
        w.put(r + cut, b + 1)


def get_rank(rd, W):
    if W == 1:
        return 0
    b = W.bit_length() - 1
    cut = (1 << (b + 1)) - W
    v = rd.get(b)
    if v >= cut:
        v = ((v << 1) | rd.get(1)) - cut
    return v


def pack_ranks(u, i):
    w = BitWriter()
    for n in range(len(u)):
        ii = int(i[n])
        put_rank(w, _rank1(int(u[n]), ii), width_of(ii))
    return w.done()


def unpack_ranks(data, i):
    rd = BitReader(data)
    out = np.empty(len(i), np.uint32)
    for n in range(len(i)):
        ii = int(i[n])
        out[n] = from_rank(get_rank(rd, width_of(ii)), ii)
    rd.finish()
    if not np.array_equal(ilayer(out), np.asarray(i, np.int64)):
        raise FDeltaError('decoded value does not have the declared I')
    return out


# -------------------------------------------------------------------- gain
def gain_predict(base, g0bits, dgbits, n0=0, count=None):
    """Predicted binary32 bits (uint32) and a mask of positions where the prediction is defined
    (finite base, finite g, finite result)."""
    b = np.asarray(base, np.uint32).view(np.float32).astype(np.float64)
    g0 = np.array([g0bits], np.uint64).view(np.float64)[0]
    dg = np.array([dgbits], np.uint64).view(np.float64)[0]
    n = np.arange(len(b), dtype=np.float64)
    with np.errstate(all='ignore'):
        if dgbits & 0x7FFFFFFFFFFFFFFF == 0:
            g = np.full(len(b), g0)
        else:
            g = g0 + n * dg                                     # two separate RN64 steps
        p = b * g                                               # RN64
        pred = p.astype(np.float32)                             # RN32
    ok = np.isfinite(b) & np.isfinite(g) & np.isfinite(p) & np.isfinite(pred)
    return pred.view(np.uint32), ok


def _f64bits(v):
    return int(np.array([v], np.float64).view(np.uint64)[0])


def fit_gain(base, x):
    """Writer: candidate (g0bits, dgbits) pairs for a segment, best first. Interval intersection
    for a constant gain, least squares for a ramp. Callers verify bit by bit."""
    b = np.asarray(base, np.uint32).view(np.float32).astype(np.float64)
    y = np.asarray(x, np.uint32).view(np.float32)
    m = np.isfinite(b) & np.isfinite(y) & (b != 0) & (y != 0)
    out = []
    if m.sum() == 0:
        return out
    yd = y[m].astype(np.float64)
    lo_n = np.nextafter(y[m], np.float32(-np.inf)).astype(np.float64)
    hi_n = np.nextafter(y[m], np.float32(np.inf)).astype(np.float64)
    a, b_ = (yd + lo_n) / 2 / b[m], (yd + hi_n) / 2 / b[m]
    lo, hi = np.minimum(a, b_), np.maximum(a, b_)
    L, H = lo.max(), hi.min()
    if L <= H:
        out.append((_f64bits((L + H) / 2), 0))
    out.append((_f64bits(float(np.median(yd / b[m]))), 0))
    nn = np.nonzero(m)[0].astype(np.float64)
    if len(nn) >= 2:
        r = yd / b[m]
        s, c = np.polyfit(nn, r, 1)
        if s != 0:
            out.append((_f64bits(c), _f64bits(s)))
    return out


# ------------------------------------------------------------ the record
def _uleb(v):
    out = bytearray()
    while True:
        byte = v & 0x7F
        v >>= 7
        out.append(byte | (0x80 if v else 0))
        if not v:
            return bytes(out)


def _read_uleb(d, p, end):
    v, shift = 0, 0
    for k in range(5):
        if p >= end:
            raise FDeltaError('gap truncated')
        byte = d[p]
        p += 1
        v |= (byte & 0x7F) << shift
        shift += 7
        if not byte & 0x80:
            if k and byte == 0:
                raise FDeltaError('gap not in the shortest form')
            return v, p
    raise FDeltaError('gap longer than 5 bytes')


def encode_segment(mode, x, base_seg, enc_int=None):
    """Bytes of one segment (mode, len, payload_len, data) or None if this mode cannot express it."""
    n = len(x)
    if mode == SAME:
        if not np.array_equal(x, base_seg):
            return None
        data = b''
    elif mode == LITERAL:
        data = np.asarray(x, '<u4').tobytes()
    elif mode == GAIN:
        best = None
        for g0, dg in fit_gain(base_seg, x):
            pred, ok = gain_predict(base_seg, g0, dg)
            exc = np.nonzero(~(ok & (pred == x)))[0]
            if best is None or len(exc) < len(best[2]):
                best = (g0, dg, exc)
        if best is None:
            return None
        g0, dg, exc = best
        if len(exc) > n // 2:
            return None
        gaps, prev = bytearray(), -1
        for e in exc:
            gaps += _uleb(int(e) - prev - 1)
            prev = int(e)
        data = struct.pack('<QQI', g0, dg, len(exc)) + bytes(gaps) + np.asarray(x[exc], '<u4').tobytes()
    elif mode == SPLIT:
        ix, ib = ilayer(x), ilayer(base_seg)
        try:
            srd = enc_int(ix, ib)
        except (ValueError, IndexError):                         # e.g. too short for the integer encoder
            srd = None
        if srd is None:
            return None
        data = struct.pack('<I', len(srd)) + srd + pack_ranks(x, ix)
    else:
        raise ValueError(mode)
    return struct.pack('<BII', mode, n, len(data)) + data


def build(segments, compress):
    body = struct.pack('<I', len(segments)) + b''.join(segments)
    if compress:
        z = zstandard.ZstdCompressor(level=19).compress(body)
        if len(z) < len(body):
            return MAGIC + struct.pack('<BI', 1, len(body)) + z
    return MAGIC + struct.pack('<BI', 0, len(body)) + body


def decode(blob, base, dec_int):
    """Samples (uint32) from an fdelta body. base: the base block's bits (uint32, same length).
    dec_int(srd1_bytes, int_window) -> int64 samples (the existing diff decoder)."""
    if blob[:4] != MAGIC or len(blob) < 9:
        raise FDeltaError('not an fdelta body')
    flags, dlen = struct.unpack_from('<BI', blob, 4)
    payload = blob[9:]
    if flags == 0:
        body = payload
    elif flags == 1:
        try:
            d = zstandard.ZstdDecompressor().decompressobj()
            body = d.decompress(payload)
            if not d.eof or d.unused_data or len(body) > dlen:
                raise FDeltaError('zstd: not exactly one frame of the declared size')
        except zstandard.ZstdError as e:
            raise FDeltaError(f'zstd: {e}')
    else:
        raise FDeltaError('unknown flags')
    if len(body) != dlen:
        raise FDeltaError('decoded length mismatch')
    N = len(base)
    if len(body) < 4:
        raise FDeltaError('truncated')
    count = struct.unpack_from('<I', body)[0]
    if not 1 <= count <= min(N, MAX_SEGMENTS):
        raise FDeltaError('bad segment count')
    out = np.empty(N, np.uint32)
    p, pos = 4, 0
    for _ in range(count):
        if p + 9 > len(body):
            raise FDeltaError('segment header truncated')
        mode, ln, plen = struct.unpack_from('<BII', body, p)
        p += 9
        end = p + plen
        if ln < 1 or pos + ln > N or end > len(body):
            raise FDeltaError('segment out of range')
        bs = base[pos:pos + ln]
        if mode == SAME:
            if plen:
                raise FDeltaError('same segment with data')
            seg = bs
        elif mode == LITERAL:
            if plen != 4 * ln:
                raise FDeltaError('literal length mismatch')
            seg = np.frombuffer(body[p:end], '<u4')
        elif mode == GAIN:
            if plen < 20:
                raise FDeltaError('gain segment truncated')
            g0, dg, ne = struct.unpack_from('<QQI', body, p)
            for v in (g0, dg):
                if (v >> 52) & 0x7FF == 0x7FF:
                    raise FDeltaError('non-finite gain parameter')
            q, prev, idx = p + 20, -1, []
            for _ in range(ne):
                gap, q = _read_uleb(body, q, end)
                prev = prev + 1 + gap
                if prev >= ln:
                    raise FDeltaError('exception position out of range')
                idx.append(prev)
            if end - q != 4 * ne:
                raise FDeltaError('exception words do not match the count')
            pred, ok = gain_predict(bs, g0, dg)
            seg = pred.copy()
            if ne:
                seg[idx] = np.frombuffer(body[q:end], '<u4')
            mask = np.ones(ln, bool)
            mask[idx] = False
            if not ok[mask].all():
                raise FDeltaError('non-finite prediction outside the exceptions')
        elif mode == SPLIT:
            if plen < 4:
                raise FDeltaError('split segment truncated')
            ilen = struct.unpack_from('<I', body, p)[0]
            if 4 + ilen > plen:
                raise FDeltaError('split integer part out of range')
            ix = dec_int(body[p + 4:p + 4 + ilen], ilayer(bs))
            if len(ix) != ln or (len(ix) and (ix.min() < I_MIN or ix.max() > I_MAX)):
                raise FDeltaError('split integer layer out of range')
            seg = unpack_ranks(body[p + 4 + ilen:end], ix)
        else:
            raise FDeltaError('unknown segment mode')
        out[pos:pos + ln] = seg
        pos += ln
        p = end
    if pos != N or p != len(body):
        raise FDeltaError('segments do not cover the block exactly')
    return out


def encode(x, base, enc_int, block=4096):
    """Writer: choose a mode per piece of `block` samples, then merge neighbours of the same kind.
    Returns the fdelta body, or None if nothing beats a keyframe-sized literal."""
    x, base = np.asarray(x, np.uint32), np.asarray(base, np.uint32)
    N = len(x)
    pieces = []
    for s in range(0, N, block):
        e = min(N, s + block)
        best = None
        for mode in (SAME, GAIN, SPLIT, LITERAL):
            seg = encode_segment(mode, x[s:e], base[s:e], enc_int)
            if seg is not None and (best is None or len(seg) < len(best[1])):
                best = (mode, seg)
            if mode == SAME and seg is not None:
                break
        pieces.append((s, e, best[0], best[1]))
    # merge runs of SAME, and try runs of SPLIT / GAIN as one segment
    segs, k = [], 0
    while k < len(pieces):
        j = k
        while j + 1 < len(pieces) and pieces[j + 1][2] == pieces[k][2]:
            j += 1
        s, e, mode = pieces[k][0], pieces[j][1], pieces[k][2]
        parts = [pp[3] for pp in pieces[k:j + 1]]
        if j > k:
            whole = encode_segment(mode, x[s:e], base[s:e], enc_int)
            if whole is not None and len(whole) <= sum(len(q) for q in parts):
                parts = [whole]
        segs += parts
        k = j + 1
    if len(segs) > MAX_SEGMENTS:
        return None
    return build(segs, compress=True)
