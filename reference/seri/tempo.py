"""Source transforms for time changes: resampling (header "rs") and WSOLA-style overlap-add (header "ola").

Both build a signal Y aligned to the target (Y[i] predicts target sample i) from the reference R.
Models 0-3 then read Y instead of R when an op has "src": 1, as with the long FIR.
Decoding is integer-only and bit-exact; the search for the parameters is float and free (encoder side).
"""
import numpy as np
from scipy.optimize import minimize
from scipy.signal import fftconvolve

FULL = 1 << 23
LO, HI = -FULL, FULL - 1
ONE32 = 1 << 32
HOP = 256                      # envelope hop for the tempo search
RS_Q = 22                      # kernel / window coefficients in Q22 (they travel as 24-bit FLAC values)


def round_q(v, q):
    return (v + (1 << (q - 1))) >> q


def _read(R, idx):
    """R at integer positions idx (any shape), 0 outside."""
    ok = (idx >= 0) & (idx < len(R))
    return np.where(ok, R[np.clip(idx, 0, max(len(R) - 1, 0))] if len(R) else 0, 0)


# ------------------------------------------------------------------ decoders (normative)
def rs_source(R, h, table):
    """h = {T, P, q, r, c, n}; table = (P+1)*T coefficients, row = phase. Integer resampling of R."""
    R = np.asarray(R, np.int64)
    T, P, q, r, c, n = h['T'], h['P'], h['q'], h['r'], h['c'], h['n']
    tab = np.asarray(table, np.int64).reshape(P + 1, T)
    s = 32 - (P.bit_length() - 1)              # bits of the fraction below the phase index
    Y = np.empty(n, np.int64)
    k = np.arange(T, dtype=np.int64) - (T // 2 - 1)
    for a in range(0, n, 65536):
        i = np.arange(a, min(a + 65536, n), dtype=np.int64)
        pos = c + i * r
        p = pos >> 32
        f = pos & (ONE32 - 1)
        ph = f >> s
        fr = f & ((1 << s) - 1)
        h0, h1 = tab[ph], tab[ph + 1]
        hh = h0 + (((h1 - h0) * fr[:, None]) >> s)
        x = _read(R, p[:, None] + k[None, :])
        Y[a:a + len(i)] = np.clip(round_q(np.sum(hh * x, axis=1), q), LO, HI)
    return Y


def ola_source(R, h, half):
    """h = {N, q, t0, n, s}; half = window w[0..N/2]. Frame k starts at output t0 + k*N/2 and reads R[s_k ...]."""
    R = np.asarray(R, np.int64)
    N, q, t0, n, starts = h['N'], h['q'], h['t0'], h['n'], h['s']
    H = N // 2
    half = np.asarray(half, np.int64)
    w = np.concatenate([half, half[1:H][::-1]])          # periodic symmetry: w[N - m] = w[m]
    acc = np.zeros(n, np.int64)
    m_all = np.arange(N, dtype=np.int64)
    for k, sk in enumerate(starts):
        t = t0 + k * H
        i0, i1 = max(t, 0), min(t + N, n)
        if i1 <= i0:
            continue
        m = m_all[i0 - t:i1 - t]
        acc[i0:i1] += w[m] * _read(R, sk + m)
    return np.clip(round_q(acc, q), LO, HI)


def check_rs(h, nR, aux_len, max_samples):
    T, P, q, r, c, n = (h.get(k) for k in ('T', 'P', 'q', 'r', 'c', 'n'))
    ok = (set(h) == {'T', 'P', 'q', 'r', 'c', 'n'} and all(isinstance(v, int) for v in (T, P, q, r, c, n))
          and 2 <= T <= 64 and T % 2 == 0 and 4 <= P <= 1024 and P & (P - 1) == 0 and 1 <= q <= 30
          and ONE32 // 2 <= r <= 2 * ONE32 and 0 <= n <= max_samples and abs(c) <= (nR + 65536) * ONE32
          and aux_len == (P + 1) * T)
    return ok


def check_ola(h, nR, aux_len, max_samples):
    if set(h) != {'N', 'q', 't0', 'n', 's'}:
        return False
    N, q, t0, n, s = h['N'], h['q'], h['t0'], h['n'], h['s']
    if not all(isinstance(v, int) for v in (N, q, t0, n)) or not isinstance(s, list):
        return False
    if not (64 <= N <= 16384 and N & (N - 1) == 0 and 1 <= q <= 30 and -N < t0 <= 0 and 0 <= n <= max_samples):
        return False
    if len(s) > n // (N // 2) + 3 or not all(isinstance(v, int) and abs(v) <= nR + 2 * N for v in s):
        return False
    return aux_len == N // 2 + 1


# ------------------------------------------------------------------ encoder side (free)
def _env(x):
    n = len(x) // HOP
    if n == 0:
        return np.zeros(0)
    return np.log(np.sqrt(np.mean(np.asarray(x[:n * HOP], np.float64).reshape(n, HOP) ** 2, axis=1)) + 1.0)


def estimate_tempo(tgt, R):
    """Read rate r (source samples per target sample) and the source position of target sample 0,
    from energy envelopes; None when nothing is clearly time-scaled."""
    et, eb = _env(tgt), _env(R)
    if len(et) < 64 or len(eb) < 64 or np.std(et) < 1e-3:
        return None
    x = et - et.mean()
    best = None
    for r in np.arange(0.85, 1.18, 0.0025):
        j = np.arange(0, (len(eb) - 1) / r)
        w = np.interp(j * r, np.arange(len(eb)), eb)
        if len(w) < len(x):
            continue
        c = fftconvolve(w, x[::-1], mode='valid')
        m = len(x)
        cs = np.concatenate([[0.0], np.cumsum(w)])
        cs2 = np.concatenate([[0.0], np.cumsum(w * w)])
        mu = (cs[m:] - cs[:-m]) / m
        var = np.maximum((cs2[m:] - cs2[:-m]) / m - mu * mu, 1e-12)
        sc = c / (np.sqrt(var) * np.std(x) * m)
        k = int(np.argmax(sc))
        if best is None or sc[k] > best[0]:
            best = (float(sc[k]), float(r), k * r * HOP)
    if best is None or best[0] < 0.8 or abs(best[1] - 1) < 0.002:
        return None
    return best[1], best[2]


def _sinc_read(x, pos, half=16, fc=1.0, beta=9.0):
    out = np.zeros(len(pos))
    k = np.arange(-half + 1, half + 1)
    for a in range(0, len(pos), 32768):
        p = pos[a:a + 32768]
        base = np.floor(p).astype(np.int64)
        d = k[None, :] - (p - base)[:, None]
        win = np.i0(beta * np.sqrt(np.clip(1 - (d / half) ** 2, 0, 1))) / np.i0(beta)
        out[a:a + len(p)] = np.sum(_read(x, base[:, None] + k[None, :]) * fc * np.sinc(fc * d) * win, axis=1)
    return out


def _xcorr_peak(seg, src):
    c = fftconvolve(src, seg[::-1], mode='valid')
    e = np.sqrt(np.maximum(fftconvolve(src * src, np.ones(len(seg)), mode='valid'), 1e-20) * (seg @ seg + 1e-20))
    c = c / e
    k = int(np.argmax(c))
    fr = 0.0
    if 0 < k < len(c) - 1:
        den = c[k - 1] - 2 * c[k] + c[k + 1]
        fr = 0.5 * (c[k - 1] - c[k + 1]) / den if den != 0 else 0.0
    return k + fr, float(c[k])


def fit_rs(tgt, R, r0, c0):
    """Refine the read line s = r*t + c with warped chunk matches, then build the integer kernel table."""
    a, b = np.asarray(tgt, np.float64) / FULL, np.asarray(R, np.float64) / FULL
    L, M = 4096, 2000
    ts, ss = [], []
    for t in np.linspace(M, len(a) - L - M, 24).astype(int):
        seg = a[t:t + L]
        if t < 0 or seg @ seg < 1e-6:
            continue
        grid = np.arange(t - M, t + L + M)
        d, qq = _xcorr_peak(seg, _sinc_read(b, c0 + r0 * grid, half=8, fc=min(1.0, 1 / r0)))
        if qq > 0.6:
            ts.append(t)
            ss.append(c0 + r0 * (t - M + d))
    if len(ts) < 4:
        return None
    ts, ss = np.array(ts, float), np.array(ss, float)
    for _ in range(3):
        r, c = np.polyfit(ts, ss, 1)
        res = np.abs(ss - (r * ts + c))
        keep = res < max(3 * np.median(res), 0.5)
        ts, ss = ts[keep], ss[keep]
    r, c = np.polyfit(ts, ss, 1)
    ex = np.arange(len(a) // 2, min(len(a) // 2 + 24000, len(a)))
    cost = lambda q, fc: float(np.mean(np.log2(1 + np.abs(a[ex] - _sinc_read(b, q[0] * ex + q[1], half=32, fc=fc)) * FULL)))
    q = minimize(lambda q: cost(q, 1.0), [r, c], method='Nelder-Mead',
                 options={'maxiter': 60, 'xatol': 1e-10, 'fatol': 1e-5,
                          'initial_simplex': [[r, c], [r + 1e-6, c], [r, c + 0.2]]}).x
    fcs = [min(1.0, 1 / q[0]) * 0.97, min(1.0, 1 / q[0]) * 0.995, 1.0]
    fc = min(fcs, key=lambda f: cost(q, f))
    T, P = 64, 256
    half = T // 2
    ph = np.arange(P + 1)[:, None] / P
    d = (np.arange(T)[None, :] - (half - 1)) - ph
    win = np.i0(9.0 * np.sqrt(np.clip(1 - (d / half) ** 2, 0, 1))) / np.i0(9.0)
    table = np.round(fc * np.sinc(fc * d) * win * (1 << RS_Q)).astype(np.int64)
    h = {'T': T, 'P': P, 'q': RS_Q, 'r': int(round(q[0] * ONE32)), 'c': int(round(q[1] * ONE32)), 'n': len(a)}
    return h, table.ravel()


def fit_ola(tgt, R, r0, c0):
    """Greedy WSOLA positions: each frame minimizes the error where it overlaps the frames already placed."""
    a, b = np.asarray(tgt, np.float64) / FULL, np.asarray(R, np.float64) / FULL
    best = None
    for N in (1024, 2048, 4096):
        for ph in (0, N // 4):
            n6 = min(len(a), 4 * 48000)
            y, _ = _ola_greedy(a[:n6], b, N, ph, r0, c0)
            cst = float(np.mean(np.log2(1 + np.abs(a[:n6] - y) * FULL)))
            if best is None or cst < best[0]:
                best = (cst, N, ph)
    _, N, ph = best
    _, starts = _ola_greedy(a, b, N, ph, r0, c0)
    H = N // 2
    half = np.round(0.5 * (1 - np.cos(2 * np.pi * np.arange(H + 1) / N)) * (1 << RS_Q)).astype(np.int64)
    return {'N': N, 'q': RS_Q, 't0': ph - H, 'n': len(a), 's': [int(v) for v in starts]}, half


def _ola_greedy(a, b, N, phase, tempo, c0):
    H = N // 2
    w = 0.5 * (1 - np.cos(2 * np.pi * np.arange(N) / N))
    y = np.zeros(len(a) + N)
    starts, prev = [], None
    for t in range(phase - H, len(a), H):
        o0 = max(t, 0)
        guess = int(round(c0 + t * tempo)) if prev is None else prev + int(round(H * tempo))
        lo, hi = max(guess - H, 0), min(guess + H, len(b) - N)
        r = a[o0:min(t + H, len(a))] - y[o0:min(t + H, len(a))]
        if hi <= lo or len(r) == 0:
            s = guess
        else:
            wh = w[o0 - t:o0 - t + len(r)]
            seg = b[lo + (o0 - t):hi + (o0 - t) + len(r)]
            cross = fftconvolve(seg, (r * wh)[::-1], mode='valid')
            energy = fftconvolve(seg * seg, (wh * wh)[::-1], mode='valid')
            s = lo + (int(np.argmin(energy - 2 * cross)) if len(cross) else 0)
        s = int(min(max(s, -N), len(b) + N))
        starts.append(s)
        prev = s
        src = _read(b, s + np.arange(N))
        y[o0:t + N] += (w * src)[o0 - t:]
    return y[:len(a)], starts
