"""audiohist: WAV with an embedded, losslessly decodable edit history.

File layout (RIFF/WAVE):
  fmt , LIST/INFO (ISFT = software), data (= newest version, plays anywhere),
  hist: reverse diffs. Version k-1 is rebuilt from version k, back to the oldest.

A diff rebuilds the old version A from the start, reading the newer version B
forward only:
  COPY n, b0, model -> predict A from B starting at b0, then add the residual
  ADD  n            -> literal samples (material not usable from B)
A jump of b0 past the previous COPY's end is an implicit SKIP. No backward
references: moved blocks become SKIP + ADD (left for future optimisation).

The three methods under test:
  1. forward resync (the COPY/ADD/SKIP walk above)
  2. time-varying gain: piecewise-linear knots every 50 ms
  3. linear filter estimation: ARX = 33-tap FIR on B + 16 feedback taps on A's past
Models per <=2 s segment: 0 identity, 1 gain, 2 ARX, 3 gain then ARX.
Decoding is integer-only (numpy int64 + a tiny C loop), so it is bit-exact.
Residuals and literals are coded with FLAC.
"""
import ctypes
import hashlib
import io
import json
import zstandard
import os
import struct
import time

import numpy as np
import soundfile as sf
from scipy.linalg import solve_banded, solve_toeplitz
from scipy.signal import fftconvolve, lfilter

FULL = 1 << 23
LO, HI = -FULL, FULL - 1
BIG, SUB = 4096, 512
P_AR, H_MA, ARX_Q, ARX_CLAMP = 16, 16, 26, 16.0
MP_ORDERS, MP_H = (2, 3, 4, 5), 3            # model 7: x|x|^(p-1) terms at offsets -3..3
MP_N = 2 * len(MP_ORDERS) * (2 * MP_H + 1)        # odd terms x|x|^(p-1), then even terms |x|^p
GAIN_K, GAIN_Q = 2400, 28
GAIN_KS = (2400, 480, 120)   # candidate knot spacings: 50 ms, 10 ms, 2.5 ms
SEG_MAX = 96000
sw = np.lib.stride_tricks.sliding_window_view

_HERE = os.path.dirname(os.path.abspath(__file__))
_SO = os.path.join(_HERE, 'libarx.so')
if not os.path.exists(_SO) or os.path.getmtime(_SO) < os.path.getmtime(os.path.join(_HERE, 'arx.c')):
    import subprocess
    subprocess.run(['cc', '-O3', '-shared', '-fPIC', '-o', _SO, os.path.join(_HERE, 'arx.c')], check=True)
_lib = ctypes.CDLL(_SO)

SETTINGS = {'effort': 'fast'}            # 'fast': core models; 'max': also long FIR, dense feedback, ARX+long delays
_P = ctypes.c_void_p
_lib.arx_decode.argtypes = [_P, _P, ctypes.c_int, _P, _P, ctypes.c_int64, ctypes.c_int, ctypes.c_int64, ctypes.c_int64]
_lib.arx_decode_lt.argtypes = [_P, _P, ctypes.c_int, _P, _P, ctypes.c_int, _P, _P, ctypes.c_int64, ctypes.c_int,
                               ctypes.c_int64, ctypes.c_int64]
_lib.fir_int.argtypes = [_P, _P, ctypes.c_int64, _P, ctypes.c_int64, ctypes.c_int]
_lib.fir_acc.argtypes = [_P, _P, ctypes.c_int64, _P, ctypes.c_int64]
_lib.ar_dense_decode.argtypes = [_P, _P, ctypes.c_int64, _P, _P, ctypes.c_int64, ctypes.c_int, ctypes.c_int64, ctypes.c_int64]

LT_W, LT_MAXJ, LT_DMAX = 2, 6, 48000     # long-lag taps: +-2 samples around up to 6 delays of up to 1 s
DENSE_L = 32768                          # dense feedback length (0.68 s) for reverb-like filters
MAGIC = b'SRD1'


def canonical_json(obj):
    return json.dumps(obj, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode()


PREFIX = max(LT_DMAX + LT_W + 2, DENSE_L + 2)   # zeros kept before the decoded signal
FIR_NS = (4096, 16384)                   # lengths tried for the long FFT-estimated FIR (85 ms, 340 ms)


def sha(x):
    return hashlib.sha256(np.asarray(x, dtype='<i4').tobytes()).hexdigest()


def _seg(x, lo, hi):
    """x[lo:hi] with zeros outside the array."""
    out = np.zeros(hi - lo, dtype=x.dtype)
    s, e = max(lo, 0), min(hi, len(x))
    if e > s:
        out[s - lo:e - lo] = x[s:e]
    return out


# ---------------------------------------------------------------- alignment
def _match_rms(a, b, pa, pb, n):
    """ARX and AR-only residual rms (in LSB) for predicting a[pa:pa+n] from b at pb."""
    if pb < 0 or pb + n > len(b) or n < 64:
        return np.inf, 0.0
    x = a[pa:pa + n]
    Xar = sw(_seg(a, pa - P_AR, pa + n - 1), P_AR)[:n]
    Xma = sw(_seg(b, pb - H_MA, pb + n + H_MA), 2 * H_MA + 1)[:n]
    e1 = x - Xar @ np.linalg.lstsq(Xar, x, rcond=None)[0]
    X = np.hstack([Xar, Xma])
    e2 = x - X @ np.linalg.lstsq(X, x, rcond=None)[0]
    return np.sqrt(e2 @ e2 / n) * FULL, np.sqrt(e1 @ e1 / n) * FULL


def _match(a, b, pa, pb, n):
    """B at pb explains A at pa: residual near the quantisation floor, or far below A's own predictability."""
    e2, e1 = _match_rms(a, b, pa, pb, n)
    return e2 <= 2.0 or e2 <= 0.3 * e1


def _whitener(a, order=16):
    x = a[:min(len(a), 480000)]
    r = np.array([np.dot(x[:len(x) - k], x[k:]) for k in range(order + 1)])
    if r[0] <= 1e-20:                                   # silence: nothing to whiten
        return np.array([1.0])
    try:
        c = solve_toeplitz(r[:-1] + 1e-6 * r[0] + 1e-20, r[1:])
    except np.linalg.LinAlgError:
        return np.array([1.0])
    return np.concatenate([[1.0], -c])


def _peaks(x, y, lo, k=5):
    """Top-k positions in y (>= lo) where y best correlates with x."""
    seg = y[lo:]
    n = len(x)
    if len(seg) < n or np.dot(x, x) < 1e-20:
        return []
    c = fftconvolve(seg, x[::-1], mode='valid')
    e = np.concatenate([[0.0], np.cumsum(seg * seg)])
    win = np.maximum(e[n:] - e[:-n], 0)
    r = np.abs(c) / (np.sqrt(win * np.dot(x, x)) + 1e-30)
    r[win < 1e-10 * n] = 0.0                            # silent windows cannot be a match
    out = []
    for l in np.argsort(r)[::-1][:200]:
        if len(out) >= k or r[l] < 0.3:
            break
        if all(abs(l - o) > 64 for o in out):
            out.append(int(l))
    return [lo + l for l in out]


def align(A, B, deadline=None):
    """Forward-only resync. Returns runs (a0, n, b0 or None).

    deadline: time.time() value after which no more searches are made (the offset is kept)."""
    a, b = A / FULL, B / FULL
    w = _whitener(a)
    wa, wb = lfilter(w, [1], a), lfilter(w, [1], b)
    na, nb = len(a), len(b)
    runs = []

    def emit(a0, n, b0):
        if n <= 0:
            return
        last = runs[-1] if runs else None
        if last and last[0] + last[1] == a0 and (
                (b0 is None and last[2] is None) or
                (b0 is not None and last[2] is not None and last[2] + last[1] == b0)):
            last[1] += n
        else:
            runs.append([a0, n, b0])

    pa = pb = 0
    while pa < na:
        if pb >= nb:
            emit(pa, na - pa, None)
            break
        n = min(BIG, na - pa, nb - pb)
        if _match(a, b, pa, pb, n):
            emit(pa, n, pb)
            pa, pb = pa + n, pb + n
            continue
        while pa < na and pb < nb:                      # localise the break
            m = min(SUB, na - pa, nb - pb)
            if m < 64 or not _match(a, b, pa, pb, m):
                break
            emit(pa, m, pb)
            pa, pb = pa + m, pb + m
        if pa >= na or pb >= nb:
            continue
        # resync in both directions; candidates from whitened correlation, verified by prediction
        if deadline is not None and time.time() > deadline:
            step = min(SUB, na - pa, nb - pb)          # out of time budget: keep the offset
            emit(pa, step, pb)
            pa, pb = pa + step, pb + step
            continue
        n = min(BIG, na - pa)
        skip = None
        for qb in _peaks(wa[pa:pa + n], wb, pb):
            nxt = min(BIG, na - pa - n, nb - qb - n)
            if _match(a, b, pa, qb, n) and (nxt < 64 or _match(a, b, pa + n, qb + n, nxt)):
                skip = qb - pb
                break
        m = min(BIG, nb - pb)
        add = None
        for qa in _peaks(wb[pb:pb + m], wa, pa):
            nxt = min(BIG, nb - pb - m, na - qa - m)
            if _match(a, b, qa, pb, m) and (nxt < 64 or _match(a, b, qa + m, pb + m, nxt)):
                add = qa - pa
                break
        if skip is not None and (add is None or skip <= add) and skip > 0:
            pb += skip
        elif add is not None and add > 0:
            emit(pa, add, None)
            pa += add
        else:                                            # nothing found: keep the offset for a whole
            step = min(BIG, na - pa, nb - pb)            # BIG step (the segment coder may still choose ADD)
            emit(pa, step, pb)
            pa, pb = pa + step, pb + step
    return [tuple(r) for r in runs]


# ------------------------------------------------------- integer predictors
def gain_samples(gq, n, K=GAIN_K):
    j = np.arange(n, dtype=np.int64)
    k, f = j // K, j % K
    return (gq[k] * (K - f) + gq[k + 1] * f) // K


def _source(Bi, b0, n, gq, pad, K=GAIN_K):
    """B over [b0-pad, b0+n+pad), zero outside B, optionally shaped by the gain curve."""
    y = _seg(Bi, b0 - pad, b0 + n + pad)
    if gq is not None:
        g = np.concatenate([np.full(pad, gq[0]), gain_samples(gq, n, K), np.full(pad, gq[-1])]).astype(np.int64)
        y = (g * y + (1 << (GAIN_Q - 1))) >> GAIN_Q
    return y


def simple_predict(Bi, b0, n, gq, K=GAIN_K):
    return np.clip(_source(Bi, b0, n, gq, 0, K), LO, HI)


def arx_ma(Bi, b0, n, mq, gq, K=GAIN_K):
    return np.correlate(_source(Bi, b0, n, gq, H_MA, K), mq, mode='valid')   # scaled by 2^ARX_Q


def arx_predict_enc(Ai, a0, n, Bi, b0, mq, aq, gq, K=GAIN_K, lt=None):
    """Encoder side: same integer arithmetic as the C decoder, using the true past of A."""
    acc = arx_ma(Bi, b0, n, mq, gq, K)
    acc = acc + np.convolve(_seg(Ai, a0 - P_AR, a0 + n), aq)[P_AR - 1:P_AR - 1 + n]
    for off, coef in (lt or []):
        acc = acc + coef * _seg(Ai, a0 - off, a0 - off + n)
    return np.clip((acc + (1 << (ARX_Q - 1))) >> ARX_Q, LO, HI)


def mp_phi(x):
    """Odd terms o_p = (o_{p-1}*|x|) >> 23 from o_1 = x, then even terms e_p = (e_{p-1}*|x|) >> 23 from e_1 = |x|."""
    x = np.asarray(x, np.int64)
    a = np.abs(x)
    odd, even = [], []
    co, ce = x, a
    for p in range(2, MP_ORDERS[-1] + 1):
        co, ce = (co * a) >> 23, (ce * a) >> 23
        if p in MP_ORDERS:
            odd.append(co)
            even.append(ce)
    return odd + even


def mp_acc(Bi, b0, n, mpq):
    """Sum over orders p and offsets k of mp[(p-2)*7 + k+3] * phi_p(B[b0+i+k]), scaled by 2^ARX_Q."""
    phis = mp_phi(_seg(Bi, b0 - MP_H, b0 + n + MP_H))
    w = 2 * MP_H + 1
    acc = np.zeros(n, np.int64)
    for j, ph in enumerate(phis):
        acc += np.correlate(ph, np.asarray(mpq[j * w:(j + 1) * w], np.int64), mode='valid')
    return acc


def arx_mp_predict_enc(Ai, a0, n, Bi, b0, mq, aq, mpq):
    acc = arx_ma(Bi, b0, n, mq, None) + mp_acc(Bi, b0, n, mpq)
    acc = acc + np.convolve(_seg(Ai, a0 - P_AR, a0 + n), aq)[P_AR - 1:P_AR - 1 + n]
    return np.clip((acc + (1 << (ARX_Q - 1))) >> ARX_Q, LO, HI)


def fit_arx_mp(Ai, a0, n, Bi, b0):
    """ARX plus memory-polynomial terms (the power-amplifier predistortion model), one least-squares solve."""
    idx = np.arange(0, n, 4 if n > 16000 else 1)
    y = _seg(Bi, b0 - H_MA, b0 + n + H_MA).astype(np.float64)
    Ap = _seg(Ai, a0 - P_AR, a0 + n).astype(np.float64)
    phis = [p.astype(np.float64) for p in mp_phi(_seg(Bi, b0 - MP_H, b0 + n + MP_H))]
    cols = [sw(y, 2 * H_MA + 1)[idx], sw(Ap[:-1], P_AR)[idx][:, ::-1]] + [sw(p, 2 * MP_H + 1)[idx] for p in phis]
    X = np.hstack(cols) / FULL
    t = Ap[P_AR + idx] / FULL
    sc = 1 / np.sqrt(np.maximum(np.einsum('ij,ij->j', X, X), 1e-30))
    G = (X * sc).T @ (X * sc)
    G += 1e-10 * np.eye(len(G))
    c = sc * np.linalg.solve(G, (X * sc).T @ t)
    c = np.round(np.clip(c, -ARX_CLAMP, ARX_CLAMP) * (1 << ARX_Q)).astype(np.int64)
    nm = 2 * H_MA + 1
    return c[:nm], c[nm:nm + P_AR], c[nm + P_AR:]


# ------------------------------------------------------------ model fitting
def fit_gain(t, y, K=GAIN_K):
    n = len(y)
    nk = n // K + 2
    j = np.arange(n)
    k, f = j // K, (j % K) / K
    w0, w1 = 1 - f, f
    yy = y * y
    d = np.bincount(k, yy * w0 * w0, nk) + np.bincount(k + 1, yy * w1 * w1, nk)
    o = np.bincount(k, yy * w0 * w1, nk)[:nk - 1]
    rhs = np.bincount(k, t * y * w0, nk) + np.bincount(k + 1, t * y * w1, nk)
    lam = 1e-6 * (d.mean() + 1e-12)          # smoothness between neighbouring knots
    eps = 1e-12 * (d.mean() + 1e-12)
    dd = d + 2 * lam + eps
    dd[0] -= lam
    dd[-1] -= lam
    ab = np.zeros((3, nk))
    ab[0, 1:], ab[1], ab[2, :-1] = o - lam, dd, o - lam
    g = solve_banded((1, 1), ab, rhs + eps)
    return np.round(np.clip(g, 0, 16) * (1 << GAIN_Q)).astype(np.int64)


def fit_arx(Ai, a0, n, Bi, b0, gq, K=GAIN_K):
    idx = np.arange(0, n, 4 if n > 16000 else 1)
    y = _source(Bi, b0, n, gq, H_MA, K).astype(np.float64)
    Ap = _seg(Ai, a0 - P_AR, a0 + n).astype(np.float64)
    Xar = sw(Ap[:-1], P_AR)[idx][:, ::-1]               # A[n-1], A[n-2], ...
    Xma = sw(y, 2 * H_MA + 1)[idx]
    X = np.hstack([Xma, Xar]) / FULL
    t = Ap[P_AR + idx] / FULL
    G = X.T @ X
    G += (1e-10 * np.trace(G) / len(G) + 1e-15) * np.eye(len(G))
    c = np.linalg.solve(G, X.T @ t)
    c = np.round(np.clip(c, -ARX_CLAMP, ARX_CLAMP) * (1 << ARX_Q)).astype(np.int64)
    return c[:2 * H_MA + 1], c[2 * H_MA + 1:]


def fit_arx_lt(Ai, a0, n, Bi, b0, gq, K=GAIN_K):
    """ARX plus sparse long-lag feedback taps: delays are found one by one from the residual
    (the delay where the past of A best explains what is still unexplained), +-LT_W taps each."""
    step = 2 if n > 16000 else 1
    idx = np.arange(0, n, step)
    Af = Ai.astype(np.float64) / FULL
    y = _source(Bi, b0, n, gq, H_MA, K).astype(np.float64) / FULL
    Ap = _seg(Af, a0 - P_AR, a0 + n)
    t = Ap[P_AR + idx]
    hist = _seg(Af, a0 - LT_DMAX - LT_W, a0 + n)          # hist[j] = A[a0 - LT_DMAX - LT_W + j]
    base = [sw(y, 2 * H_MA + 1)[idx], sw(Ap[:-1], P_AR)[idx][:, ::-1]]

    def solve(X):
        G = X.T @ X
        G += (1e-10 * np.trace(G) / len(G) + 1e-15) * np.eye(len(G))
        return np.linalg.solve(G, X.T @ t)

    def col(off):                                          # A[a0 + i - off] at the fitted rows
        return hist[LT_DMAX + LT_W - off + idx]

    offs = []
    X = np.hstack(base)
    c = solve(X)
    e = t - X @ c
    win_e = np.concatenate([[0.0], np.cumsum(hist * hist)])
    for _ in range(LT_MAXJ):
        ef = np.zeros(n)
        ef[idx] = e
        cc = fftconvolve(hist, ef[::-1], mode='valid')     # cc[s] -> delay d = LT_DMAX + LT_W - s
        en = np.maximum(win_e[n:n + len(cc)] - win_e[:len(cc)], 1e-30)
        r = np.abs(cc) / np.sqrt(en)
        d = LT_DMAX + LT_W - np.arange(len(cc))
        r[(d < P_AR + LT_W + 1) | (d > LT_DMAX)] = 0
        for o in offs:
            r[np.abs(d - o) <= 2 * LT_W] = 0
        sbest = int(np.argmax(r))
        if r[sbest] <= 0:
            break
        dstar = int(d[sbest])
        trial = offs + [dstar + w for w in range(-LT_W, LT_W + 1)]
        X2 = np.hstack(base + [np.stack([col(o) for o in trial], axis=1)])
        c2 = solve(X2)
        e2 = t - X2 @ c2
        if e2 @ e2 > 0.97 * (e @ e):                      # less than 3 % better: stop
            break
        offs, c, e = trial, c2, e2
    if not offs:
        return None
    cq = np.round(np.clip(c, -ARX_CLAMP, ARX_CLAMP) * (1 << ARX_Q)).astype(np.int64)
    nm = 2 * H_MA + 1
    lt = [[int(o), int(v)] for o, v in zip(offs, cq[nm + P_AR:]) if v != 0]
    return cq[:nm], cq[nm:nm + P_AR], lt


# ----------------------------------------------- long FIR (FFT-estimated)
def estimate_fir(Ai, Bi, runs, N):
    """Wiener estimate of a long two-sided FIR g with A ~ g * B, from the COPY runs."""
    M = 2 * N
    win = np.hanning(M)
    Sbb = np.zeros(M // 2 + 1)
    Sba = np.zeros(M // 2 + 1, complex)
    for a0, n, b0 in runs:
        if b0 is None or n < M:
            continue
        for s0 in range(0, n - M + 1, N // 2):
            FA = np.fft.rfft(Ai[a0 + s0:a0 + s0 + M] / FULL * win)
            FB = np.fft.rfft(Bi[b0 + s0:b0 + s0 + M] / FULL * win)
            Sbb += np.abs(FB) ** 2
            Sba += np.conj(FB) * FA
    if Sbb.max() <= 0:
        return None
    g = np.fft.irfft(Sba / (Sbb + 1e-7 * Sbb.max()), M)
    g = np.roll(g, N // 2)[:N]                             # lags -N/2 .. N/2-1
    taper = np.ones(N)
    k = N // 16
    taper[:k] = np.hanning(2 * k)[:k]
    taper[-k:] = np.hanning(2 * k)[k:]
    g *= taper
    q = int(np.floor(np.log2((FULL - 1) / (np.max(np.abs(g)) + 1e-30))))
    q = max(1, min(q, 40))
    return np.round(g * (1 << q)).astype(np.int32)[::-1].copy(), q


def apply_fir(Bi, hq, q):
    """Integer long FIR (bit-exact, in C): y[i] = sum_j g[j] B[i + N/2 - j] / 2^q."""
    N = len(hq)
    pad = N // 2 - 1
    x = np.concatenate([np.zeros(pad), Bi, np.zeros(N - pad - 1)]).astype(np.int32)
    y = np.empty(len(Bi), np.int64)
    h = np.ascontiguousarray(hq, np.int32)                # keep a reference while C reads it
    _lib.fir_int(x.ctypes.data, h.ctypes.data, N, y.ctypes.data, len(Bi), q)
    return np.clip(y, LO, HI)


def estimate_dense(Ai, Bi, runs, L=DENSE_L):
    """Causal forward filter B[n] ~ sum_k g_k A[n-k] (least squares, Levinson, from the longest COPY run).
    With D = the first clearly non-zero tap (a latency), it becomes
    A[n] = (B[n+D] - sum_{k>D} g_k A[n+D-k]) / g_D: a dense feedback on the decoded past of A."""
    cand = [(n, a0, b0) for a0, n, b0 in runs if b0 is not None]
    if not cand:
        return None
    n, a0, b0 = max(cand)
    if n < 4 * L:
        return None
    a = Ai[a0:a0 + n] / FULL
    b = _seg(Bi, b0, b0 + n) / FULL
    nf = 1 << int(np.ceil(np.log2(2 * n)))
    FA, FB = np.fft.rfft(a, nf), np.fft.rfft(b, nf)
    raa = np.fft.irfft(np.abs(FA) ** 2, nf)[:L + 1]
    rab = np.fft.irfft(np.conj(FA) * FB, nf)[:L + 1]       # rab[j] = sum_n A[n-j] B[n]
    raa = raa.copy()
    raa[0] *= 1 + 1e-7
    try:
        g = solve_toeplitz(raa, rab)
    except np.linalg.LinAlgError:
        return None
    D = int(np.argmax(np.abs(g)))                         # the main (dry) tap; taps before it are dropped
    if D > L // 2 or not np.all(np.isfinite(g)):
        return None
    gd = g[D:]
    ma, ga = 1.0 / gd[0], -gd[1:] / gd[0]
    big = max(abs(ma), np.max(np.abs(ga)))
    q = int(np.floor(np.log2((FULL - 1) / big)))
    q = min(q, int(np.floor(61 - 23 - np.log2(np.sum(np.abs(ga)) + abs(ma) + 1e-30))))
    if q < 2:
        return None
    return {'q': q, 'D': D, 'ma': int(round(ma * (1 << q))), 'ga': np.round(ga * (1 << q)).astype(np.int32)}


def dense_ar_acc(Ai, ga):
    """sum_{k=1..L} ga[k-1] * A[n-k] for every n (integer, exact, in C)."""
    L = len(ga)
    x = np.concatenate([np.zeros(L), Ai[:-1] if len(Ai) else Ai]).astype(np.int32)
    y = np.empty(len(Ai), np.int64)
    h = np.ascontiguousarray(ga[::-1], np.int32)          # keep a reference while C reads it
    _lib.fir_acc(x.ctypes.data, h.ctypes.data, L, y.ctypes.data, len(Ai))
    return y


def fit_inv_sparse(Ai, a0, n, Bi, b0, maxj=8, W=LT_W, dmax_lat=2048):
    """Sparse forward model B[t] ~ sum_k g_k A[t-k] (main tap D, then a few delays found from whitened
    correlation), inverted into A[t] = (B[t+D] - sum_{k>D} g_k A[t+D-k]) / g_D. Few columns, so the
    least squares stay well conditioned even for tonal material."""
    step = 2 if n > 16000 else 1
    idx = np.arange(0, n, step)
    Af = Ai.astype(np.float64) / FULL
    Bf = Bi.astype(np.float64) / FULL
    PAD = LT_DMAX + W + 2
    hist = _seg(Af, a0 - PAD, a0 + n)                      # hist[PAD + i - k] = A[a0 + i - k]
    seg = Af[a0:a0 + n]
    w = _whitener(seg, 32)
    wa = lfilter(w, [1], hist)
    wb = lfilter(w, [1], _seg(Bf, b0 - 64, b0 + n))[64:]
    # latency D: where the whitened B best matches the whitened A in the recent past
    tail = wa[PAD - dmax_lat:PAD + n]
    cc = fftconvolve(tail, wb[::-1], mode='valid')        # cc[s] -> k = dmax_lat - s
    D = dmax_lat - int(np.argmax(np.abs(cc)))
    if D < 0:
        return None
    yfull = _seg(Bf, b0, b0 + n)
    y = yfull[idx]
    col = lambda k: hist[PAD - k + idx]
    allrows = np.arange(n)
    offs = [D, D + 1, D + 2]

    def resid_full(ks, g):                                 # residual at every sample, for the delay search
        return yfull - np.stack([hist[PAD - kk + allrows] for kk in ks], axis=1) @ g

    def solve(ks):
        X = np.stack([col(k) for k in ks], axis=1)
        G = X.T @ X
        G += (1e-12 * np.trace(G) / len(G) + 1e-18) * np.eye(len(G))
        g = np.linalg.solve(G, X.T @ y)
        return g, y - X @ g

    g, e = solve(offs)
    win = np.concatenate([[0.0], np.cumsum(wa * wa)])
    for _ in range(maxj):
        we = lfilter(w, [1], resid_full(offs, g))
        cc = fftconvolve(wa, we[::-1], mode='valid')       # cc[s] -> k = PAD - s
        k = PAD - np.arange(len(cc))
        en = np.maximum(win[n:n + len(cc)] - win[:len(cc)], 1e-30)
        r = np.abs(cc) / np.sqrt(en)
        r[(k <= D + 2) | (k > LT_DMAX)] = 0
        for o in offs:
            r[np.abs(k - o) <= W] = 0
        best = None
        for sb in np.argsort(r)[::-1][:400]:
            if r[sb] <= 0 or (best is not None and len(best[3]) >= 5):
                break
            kk = int(k[sb])
            if best is not None and any(abs(kk - c) <= 2 * W for c in best[3]):
                continue
            trial = offs + [kk + j for j in range(-W, W + 1) if kk + j > D + 2 and kk + j not in offs]
            g2, e2 = solve(trial)
            seen = [kk] if best is None else best[3] + [kk]
            if best is None or e2 @ e2 < best[0]:
                best = (e2 @ e2, trial, (g2, e2), seen)
            else:
                best = (best[0], best[1], best[2], seen)
        if best is None or best[0] > 0.97 * (e @ e):
            break
        offs, (g, e) = best[1], best[2]
    gD = g[0]
    if abs(gD) < 1.0 / ARX_CLAMP:
        return None
    ma = int(round(np.clip(1.0 / gD, -ARX_CLAMP, ARX_CLAMP) * (1 << ARX_Q)))
    lt = [[int(k - D), int(round(np.clip(-gk / gD, -ARX_CLAMP, ARX_CLAMP) * (1 << ARX_Q)))]
          for k, gk in zip(offs[1:], g[1:])]
    return D, ma, [t for t in lt if t[1] != 0]


def fit_fwd_sparse(Ai, a0, n, Bi, b0, maxj=8, W=LT_W, kmax=LT_DMAX):
    """Sparse two-sided MA on B: A[t] ~ sum_k g_k B[t-k] (e.g. an echo or a send effect added in the
    newer version). Delays are found greedily from whitened correlation, a few columns per delay."""
    step = 2 if n > 16000 else 1
    idx = np.arange(0, n, step)
    Af = Ai.astype(np.float64) / FULL
    Bf = Bi.astype(np.float64) / FULL
    PAD = kmax + W + 2
    hist = _seg(Bf, b0 - PAD, b0 + n + W + 2)              # hist[PAD + i - k] = B[b0 + i - k]
    tfull = Af[a0:a0 + n]
    t = tfull[idx]
    w = _whitener(tfull, 32)
    wb = lfilter(w, [1], hist)
    allrows = np.arange(n)
    col = lambda k, rows: hist[PAD - k + rows]
    offs = list(range(-W, W + 1))

    def solve(ks):
        X = np.stack([col(k, idx) for k in ks], axis=1)
        G = X.T @ X
        G += (1e-12 * np.trace(G) / len(G) + 1e-18) * np.eye(len(G))
        return np.linalg.solve(G, X.T @ t)

    g = solve(offs)
    e = t - np.stack([col(k, idx) for k in offs], axis=1) @ g
    head = wb[:PAD + n]
    win = np.concatenate([[0.0], np.cumsum(head * head)])
    for _ in range(maxj):
        ef = tfull - np.stack([col(k, allrows) for k in offs], axis=1) @ g
        we = lfilter(w, [1], ef)
        cc = fftconvolve(head, we[::-1], mode='valid')    # cc[s] -> k = PAD - s
        k = PAD - np.arange(len(cc))
        en = np.maximum(win[n:n + len(cc)] - win[:len(cc)], 1e-30)
        r = np.abs(cc) / np.sqrt(en)
        r[(k <= W) | (k > kmax)] = 0
        for o in offs:
            r[np.abs(k - o) <= W] = 0
        best = None
        tried = []
        for sb in np.argsort(r)[::-1][:400]:
            if r[sb] <= 0 or len(tried) >= 5:
                break
            kk = int(k[sb])
            if any(abs(kk - c) <= 2 * W for c in tried):
                continue
            tried.append(kk)
            trial = offs + [kk + j for j in range(-W, W + 1) if kk + j not in offs]
            g2 = solve(trial)
            e2 = t - np.stack([col(c, idx) for c in trial], axis=1) @ g2
            if best is None or e2 @ e2 < best[0]:
                best = (e2 @ e2, trial, g2)
        if best is None or best[0] > 0.97 * (e @ e):
            break
        offs, g = best[1], best[2]
        e = t - np.stack([col(c, idx) for c in offs], axis=1) @ g
    if len(offs) <= 2 * W + 1:
        return None
    return [[int(o), int(round(np.clip(v, -ARX_CLAMP, ARX_CLAMP) * (1 << ARX_Q)))] for o, v in zip(offs, g) if round(v * (1 << ARX_Q)) != 0]


def fwd_sparse_predict(Bi, b0, n, taps):
    acc = np.zeros(n, np.int64)
    for k, coef in taps:
        acc = acc + coef * _seg(Bi, b0 - k, b0 - k + n)
    return np.clip((acc + (1 << (ARX_Q - 1))) >> ARX_Q, LO, HI)


def inv_sparse_predict(Ai, a0, n, Bi, b0, D, ma, lt):
    acc = ma * _seg(Bi, b0 + D, b0 + D + n)
    for off, coef in lt:
        acc = acc + coef * _seg(Ai, a0 - off, a0 - off + n)
    return np.clip((acc + (1 << (ARX_Q - 1))) >> ARX_Q, LO, HI)


def _cost(r):
    return float(np.sum(np.log2(1.0 + np.abs(r))))


def best_model(Ai, Bi, a0, b0, n, Y=None, dense=None):
    """Ask every enabled model (models.REGISTRY) for candidates, on B and on the long-FIR output Y,
    and keep the one whose coded residual plus parameters is smallest."""
    from . import models as M
    best = None
    first = None
    for si, S in enumerate([Bi] + ([Y] if Y is not None else [])):
        tag = {'src': 1} if si else {}
        ctx = M.EncCtx(Ai, S, a0, b0, n, Bi, tag, dense)
        for mid in sorted(M.REGISTRY):
            model = M.REGISTRY[mid]
            if not model.enabled() or (si and not model.any_source):
                continue
            for fields, p in model.candidates(ctx):
                op = {'m': mid, **fields, **tag}
                if first is None:
                    first = (op, ctx.tgt - p)
                sz = ctx.size(fields, p)
                if sz is not None and (best is None or sz < best[0]):
                    best = (sz, op, ctx.tgt - p)
    return (best[1], best[2]) if best is not None else first


# ------------------------------------------------------------------- codec
def flac_bytes(x, fs=48000):
    if len(x) == 0:
        return b''
    bio = io.BytesIO()
    sf.write(bio, (np.asarray(x, dtype=np.int32) << 8), fs, format='FLAC', subtype='PCM_24')
    return bio.getvalue()


def flac_read(buf):
    if not buf:
        return np.zeros(0, dtype=np.int64)
    x, _ = sf.read(io.BytesIO(buf), dtype='int32')
    return x.astype(np.int64) >> 8


def zigzag_planes(r):
    """Residual as 3 byte planes of zigzag(r), least significant plane first, in one zstd frame."""
    r = np.asarray(r, np.int64)
    u = ((r << 1) ^ (r >> 63)).astype(np.uint32)
    planes = b''.join(((u >> (8 * k)) & 0xFF).astype(np.uint8).tobytes() for k in range(3))
    return zstandard.ZstdCompressor(level=19).compress(planes)


def zigzag_planes_read(buf, n):
    try:
        d = zstandard.ZstdDecompressor().decompressobj()
        raw = d.decompress(buf)
        if not d.eof or d.unused_data:
            raise ValueError('not exactly one zstd frame')
    except Exception as e:
        raise CorruptDiff(f'unreadable residual: {e}')
    if len(raw) != 3 * n:
        raise CorruptDiff('residual length does not match the ops')
    p = np.frombuffer(raw, np.uint8).astype(np.int64)
    u = p[:n] | (p[n:2 * n] << 8) | (p[2 * n:] << 16)
    return (u >> 1) ^ -(u & 1)


def _pack(meta, ops, resid, lit, fir=None, dense=None, xsrc=None):
    cat = lambda xs: np.concatenate(xs) if xs else np.zeros(0, np.int64)
    h = {'ops': ops}
    fb = b''
    if xsrc is not None:                     # ('rs' | 'ola', header fields, auxiliary table)
        h[xsrc[0]] = xsrc[1]
        fb = flac_bytes(np.asarray(xsrc[2], np.int64))
    elif fir is not None:
        h['fir'] = {'N': len(fir[0]), 'q': fir[1]}
        fb = flac_bytes(fir[0].astype(np.int64))
    elif dense is not None:
        h['dense'] = {'L': len(dense['ga']), 'q': dense['q'], 'ma': dense['ma'], 'D': dense['D']}
        fb = flac_bytes(dense['ga'].astype(np.int64))
    r = cat(resid)
    rb, lb = flac_bytes(r), flac_bytes(cat(lit))
    if len(r):
        zb = zigzag_planes(r)
        if len(zb) < len(rb):              # sparse residuals: FLAC needs at least 1 bit per sample
            h['res'] = 'zstd'
            rb = zb
    head = zstandard.ZstdCompressor(level=19).compress(canonical_json(h))
    blob = MAGIC + struct.pack('<IIII', len(head), len(rb), len(lb), len(fb)) + head + rb + lb + fb
    return blob, len(head), len(rb), len(lb) + len(fb)


def encode_diff(Ai, Bi, meta, budget=None, hist=None):
    """Diff that rebuilds the target Ai from the reference Bi.

    hist: samples that come just before Ai in the target (the end of the previous block). The
    decoder is given the same samples, so feedback models can use them; they are not stored.
    Encodes with the resynced runs and with plain same-position runs, keeps the smaller."""
    Ai, Bi = np.asarray(Ai, np.int64), np.asarray(Bi, np.int64)
    H = 0 if hist is None else min(len(hist), PREFIX - 2)
    target = Ai
    if H:
        Ai = np.concatenate([np.asarray(hist[-H:], np.int64), Ai])
    shift = lambda runs: [(a0 + H, n, b0) for a0, n, b0 in runs]
    n0 = min(len(target), len(Bi))
    naive = shift([(0, n0, 0)] + ([(n0, len(target) - n0, None)] if len(target) > n0 else []))
    t0 = time.time()
    aligned = shift(align(target, Bi, None if budget is None else t0 + 0.6 * budget))
    out = _encode_runs(Ai, Bi, meta, aligned, start=H)
    if aligned != naive:
        alt = _encode_runs(Ai, Bi, meta, naive, start=H)
        if alt[1]['total'] < out[1]['total']:
            out = alt
    runs = out[1]['runs']
    est = None
    if SETTINGS['effort'] == 'max' and out[1]['total'] > 0.3 * len(flac_bytes(target)):   # time-scaled?
        from . import tempo as TP
        est = TP.estimate_tempo(target, Bi)
        if est is not None:
            for kind, fit, build in (('rs', TP.fit_rs, TP.rs_source), ('ola', TP.fit_ola, TP.ola_source)):
                if out[1]['total'] < 0.45 * len(flac_bytes(target)):
                    break                                  # resampling already explained it: skip WSOLA
                got = fit(target, Bi, *est)
                if got is None:
                    continue
                hdr, aux = got
                alt = _encode_src(Ai, meta, build(Bi, hdr, aux), H, (kind, hdr, aux))
                if alt[1]['total'] < out[1]['total']:
                    out = alt
    if est is None and SETTINGS['effort'] == 'max' and out[1]['total'] > 0.02 * len(flac_bytes(target)):   # long FIR / dense
        for N in FIR_NS:
            est_f = estimate_fir(Ai, Bi, runs, N)
            if est_f is None:
                continue
            alt = _encode_runs(Ai, Bi, meta, runs, fir=est_f, start=H)
            if alt[1]['total'] < out[1]['total']:
                out = alt
        d = estimate_dense(Ai, Bi, runs)
        if d is not None:
            alt = _encode_runs(Ai, Bi, meta, runs, dense=d, start=H)
            if alt[1]['total'] < out[1]['total']:
                out = alt
    return out


def _encode_src(Ai, meta, Y, start, xsrc):
    """Whole target from a source Y aligned to it (Y[i] predicts target sample i): models 0-3 with src."""
    from . import models as M
    ops, resid, lit = [], [], []
    for a0 in range(start, len(Ai), SEG_MAX):
        m = min(SEG_MAX, len(Ai) - a0)
        b0 = a0 - start
        ctx = M.EncCtx(Ai, Y, a0, b0, m, Y, {'src': 1})
        best = None
        for mid in (0, 1, 2, 3):
            for fields, p in M.REGISTRY[mid].candidates(ctx):
                sz = ctx.size(fields, p)
                if sz is not None and (best is None or sz < best[0]):
                    best = (sz, {'m': mid, **fields, 'src': 1}, ctx.tgt - p)
        seg = Ai[a0:a0 + m]
        if best is None or len(flac_bytes(best[2])) >= len(flac_bytes(seg)):
            ops.append({'t': 'ADD', 'n': m})
            lit.append(seg)
            continue
        op = {'t': 'COPY', 'n': m, 'b': b0}
        op.update({k: (v.tolist() if isinstance(v, np.ndarray) else v) for k, v in best[1].items()})
        ops.append(op)
        resid.append(best[2])
    if not any(op.get('src') for op in ops):
        xsrc = None
    blob, lh, lr, ll = _pack(meta, ops, resid, lit, xsrc=xsrc)
    return blob, {'ops': ops, 'runs': [(start, len(Ai) - start, 0)], 'head': lh, 'resid': lr, 'lit': ll,
                  'total': len(blob), 'fir': None, 'dense': False, 'xsrc': None if xsrc is None else xsrc[0]}


def _encode_runs(Ai, Bi, meta, runs, fir=None, dense=None, start=0):
    Y = apply_fir(Bi, *fir) if fir is not None else None
    dpack = (dense, dense_ar_acc(Ai, dense['ga'])) if dense is not None else None
    ops, resid, lit = [], [], []
    for a0, n, b0 in runs:
        if b0 is None:
            ops.append({'t': 'ADD', 'n': n})
            lit.append(Ai[a0:a0 + n])
            continue
        for s in range(0, n, SEG_MAX):
            m = min(SEG_MAX, n - s)
            model, r = best_model(Ai, Bi, a0 + s, b0 + s, m, Y, dpack)
            lit_seg = Ai[a0 + s:a0 + s + m]
            if np.abs(r).max(initial=0) >= FULL or len(flac_bytes(r)) >= len(flac_bytes(lit_seg)):
                ops.append({'t': 'ADD', 'n': m})
                lit.append(lit_seg)
                continue
            op = {'t': 'COPY', 'n': m, 'b': b0 + s}
            op.update({k: (v.tolist() if isinstance(v, np.ndarray) else v) for k, v in model.items()})
            ops.append(op)
            resid.append(r)
    if fir is not None and not any(op.get('src') for op in ops):
        fir = None
    if dense is not None and not any(op.get('m') == 4 for op in ops):
        dense = None
    blob, lh, lr, ll = _pack(meta, ops, resid, lit, fir, dense)
    whole = flac_bytes(Ai[start:])
    if len(blob) > len(whole) + 64:          # guard: never worse than storing the target whole
        ops = [{'t': 'ADD', 'n': len(Ai) - start}]
        blob, lh, lr, ll = _pack(meta, ops, [], [Ai[start:]])
    return blob, {'ops': ops, 'runs': runs, 'head': lh, 'resid': lr, 'lit': ll, 'total': len(blob),
                  'fir': None if fir is None else len(fir[0]), 'dense': dense is not None}


class CorruptDiff(ValueError):
    """Raised when a diff does not pass the safety checks; nothing is decoded."""


LIMITS = {'max_samples': 2 ** 31 - 1, 'max_ops': 2_000_000, 'max_head': 64 << 20, 'max_taps': 4096,
          'max_knots': 10_000_000}


# per model: (required fields, optional fields) besides t, n, b, m, src
OP_KEYS = {0: (set(), set()), 1: ({'g', 'K'}, set()), 2: ({'ma', 'ar'}, {'lt'}), 3: ({'ma', 'ar', 'g', 'K'}, {'lt'}),
           4: (set(), set()), 5: ({'D', 'ma1', 'lt'}, set()), 6: ({'taps'}, set()), 7: ({'ma', 'ar', 'mp'}, set())}


def _validate(head, nb, nres, nlit, lf):
    """Reject anything that could make the decoder read out of bounds or allocate absurd amounts."""
    if not isinstance(head, dict) or not isinstance(head.get('ops'), list):
        raise CorruptDiff('missing ops')
    ops = head['ops']
    if len(ops) > LIMITS['max_ops']:
        raise CorruptDiff('too many ops')
    total = ri = li = 0
    for op in ops:
        n = op.get('n')
        if not isinstance(n, int) or n <= 0 or n > LIMITS['max_samples']:
            raise CorruptDiff('bad length')
        total += n
        if op.get('t') == 'ADD':
            if set(op) != {'t', 'n'}:
                raise CorruptDiff('unexpected fields in ADD')
            li += n
            continue
        if op.get('t') != 'COPY':
            raise CorruptDiff('bad op')
        b = op.get('b')
        if not isinstance(b, int) or b < -LT_DMAX or b > nb + LT_DMAX:
            raise CorruptDiff('bad source position')
        from . import models as M
        model = M.REGISTRY.get(op.get('m'))
        if model is None:
            raise CorruptDiff('unknown model')
        try:
            model.validate(op, head)
        except (KeyError, TypeError, IndexError) as e:
            raise CorruptDiff(f'malformed op: {e}')
        if 'src' in op and (op['src'] != 1 or not ({'fir', 'rs', 'ola'} & set(head)) or op['m'] not in (0, 1, 2, 3)):
            raise CorruptDiff('bad src')
        allowed = OP_KEYS[op['m']]
        if not set(op) - {'t', 'n', 'b', 'm', 'src'} <= allowed[0] | allowed[1] or not allowed[0] <= set(op):
            raise CorruptDiff('unexpected or missing fields in op')
        ri += n
    if total > LIMITS['max_samples'] or ri != nres or li != nlit:
        raise CorruptDiff('lengths do not match the streams')
    if not set(head) <= {'ops', 'fir', 'dense', 'res', 'rs', 'ola'} or len({'fir', 'dense', 'rs', 'ola'} & set(head)) > 1:
        raise CorruptDiff('bad header fields')
    if 'res' in head and head['res'] != 'zstd':
        raise CorruptDiff('unknown residual coding')
    if 'dense' in head:
        d = head['dense']
        if set(d) != {'L', 'q', 'ma', 'D'} or not (1 <= d['L'] <= DENSE_L and 0 <= d['D'] <= DENSE_L) \
                or not 1 <= d['q'] <= 62 or not isinstance(d['ma'], int):
            raise CorruptDiff('bad dense filter')
    if 'fir' in head:
        f = head['fir']
        if set(f) != {'N', 'q'} or f['N'] not in FIR_NS or not 1 <= f['q'] <= 62:
            raise CorruptDiff('bad fir')
    return total


def _header(blob):
    if len(blob) < 20 or blob[:4] != MAGIC:
        raise CorruptDiff('not an seri-diff 1 stream')
    lh, lr, ll, lf = struct.unpack('<IIII', blob[4:20])
    p = 20
    if lh > LIMITS['max_head'] or p + lh + lr + ll + lf != len(blob):
        raise CorruptDiff('stream sizes do not match the blob')
    try:
        d = zstandard.ZstdDecompressor().decompressobj()
        raw = d.decompress(blob[p:p + lh])
        if not d.eof or d.unused_data or len(raw) > LIMITS['max_head']:
            raise ValueError('not exactly one zstd frame')
        head = json.loads(raw)
    except Exception as e:
        raise CorruptDiff(f'unreadable header: {e}')
    if not isinstance(head, dict) or not isinstance(head.get('ops'), list):
        raise CorruptDiff('bad header')
    return head, p + lh, lr, ll, lf


def decode_diff(Bi, blob, hist=None):
    """Rebuild the target from the reference Bi. hist: the samples just before the target (the end
    of the previous block), which feedback models may read; must be the same as at encoding."""
    Bi = np.asarray(Bi, np.int64)
    head, p, lr, ll, lf = _header(blob)
    if head.get('res') == 'zstd':
        try:
            nres = sum(op.get('n', 0) for op in head['ops'] if isinstance(op, dict) and op.get('t') == 'COPY')
        except TypeError:
            raise CorruptDiff('bad length')
        if not isinstance(nres, int) or nres < 0 or nres > LIMITS['max_samples']:
            raise CorruptDiff('bad length')
        resid = zigzag_planes_read(blob[p:p + lr], nres)
    else:
        resid = flac_read(blob[p:p + lr])
    lit = flac_read(blob[p + lr:p + lr + ll])
    p += lr + ll
    _validate(head, len(Bi), len(resid), len(lit), lf)
    Y, dense = None, None
    aux_n = head['fir']['N'] if 'fir' in head else head['dense']['L'] if 'dense' in head else 0
    if 'rs' in head or 'ola' in head:
        from . import tempo as TP
        kind = 'rs' if 'rs' in head else 'ola'
        hx = head[kind]
        if not isinstance(hx, dict):
            raise CorruptDiff('bad source transform')
        tab = flac_read(blob[p:p + lf])
        check = TP.check_rs if kind == 'rs' else TP.check_ola
        if not check(hx, len(Bi), len(tab), LIMITS['max_samples']):
            raise CorruptDiff(f'bad {kind}')
        Y = (TP.rs_source if kind == 'rs' else TP.ola_source)(Bi, hx, tab)
        aux_n = len(tab)
    if (lf == 0) != (aux_n == 0):
        raise CorruptDiff('auxiliary stream does not match the header')
    if 'fir' in head:
        hq = flac_read(blob[p:p + lf])
        if len(hq) != aux_n:
            raise CorruptDiff('auxiliary stream length')
        hq = hq.astype(np.int32)
        Y = apply_fir(Bi, hq, head['fir']['q'])
    if 'dense' in head:
        dense = dict(head['dense'])
        ga = flac_read(blob[p:p + lf])
        if len(ga) != aux_n:
            raise CorruptDiff('auxiliary stream length')
        dense['ga'] = np.ascontiguousarray(ga.astype(np.int32))
    from . import models as M
    dctx = M.DecCtx(Bi, Y, dense)
    total = sum(op['n'] for op in head['ops'])
    buf = np.zeros(PREFIX + total, np.int64)       # zeros = silence before the start
    if hist is not None and len(hist):
        H = min(len(hist), PREFIX - 2)             # the end of the previous block, as the encoder saw it
        buf[PREFIX - H:PREFIX] = np.asarray(hist[-H:], np.int64)
    a0 = ri = li = 0
    for op in head['ops']:
        n = op['n']
        o = PREFIX + a0
        if op['t'] == 'ADD':
            buf[o:o + n] = lit[li:li + n]
            li += n
        else:
            r = np.ascontiguousarray(resid[ri:ri + n])
            M.REGISTRY[op['m']].decode(dctx, op, n, r, buf, o)
            ri += n
        a0 += n
    return buf[PREFIX:].copy(), {}


def read_ops(blob):
    """The instruction list of a diff, without decoding any samples (for readable summaries)."""
    return _header(blob)[0]
