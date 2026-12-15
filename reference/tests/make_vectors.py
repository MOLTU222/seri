"""Build the conformance vectors (spec appendix B): a small object store holding one record of every
encoding and every model, plus damaged records that must be refused.

vectors/
  objects/ab/cdef...     records, laid out exactly as in .seri/objects
  manifest.json          {"good": [{"id", "type", "enc", "models", "note"}], "bad": [{"id", "why"}]}

An implementation passes when, for every "good" id, it decodes the record (following deps), gets
content whose sha256 id equals the id; and for every "bad" id it refuses (never returns content)."""
import json
import os
import shutil
import sys

import numpy as np
from scipy.signal import lfilter

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from seri import engine as E          # noqa: E402
from seri.objects import PCM, canonical_json, object_id   # noqa: E402
from seri.storage import ObjectStore, Corrupt, StorageError   # noqa: E402

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'vectors')
R = 48000


def signal(seed, n=4 * R):
    rng = np.random.default_rng(seed)
    t = np.arange(n) / R
    x = 0.25 * np.sin(2 * np.pi * 220 * t) * (1 + 0.5 * np.sin(2 * np.pi * 0.7 * t))
    x += 0.05 * lfilter([1], [1, -0.97], rng.standard_normal(n)) / 10
    return np.clip(np.round(x * (1 << 23)), -(1 << 23), (1 << 23) - 1).astype(np.int64)


def q(x, bits=24):
    return np.clip(np.round(x), -(1 << (bits - 1)), (1 << (bits - 1)) - 1).astype(np.int64)


def models_of(st, oid):
    h, off = st.header(oid)
    if h['enc'] != 'delta':
        return []
    with open(st.path(oid), 'rb') as f:
        f.seek(off)
        ops = E.read_ops(f.read())['ops']
    return sorted({o['m'] for o in ops if o['t'] == 'COPY'}) + (['ADD'] if any(o['t'] == 'ADD' for o in ops) else [])


def main():
    shutil.rmtree(OUT, ignore_errors=True)
    os.makedirs(OUT)
    st = ObjectStore(OUT)
    good, bad = [], []

    def add_good(oid, note):
        h, _ = st.header(oid)
        good.append({'id': oid, 'type': h['type'], 'enc': h['enc'], 'models': models_of(st, oid), 'note': note})

    def win(i, n):
        return {'cat': [i], 'off': 0, 'len': n}

    # keyframes
    b = signal(1)
    base = PCM('i', 24, b)
    bid, _, _ = st.put_pcm(base)
    add_good(bid, '24-bit keyframe (flac)')
    b16 = PCM('i', 16, b >> 8)
    add_good(st.put_pcm(b16)[0], '16-bit keyframe (flac)')
    add_good(st.put_pcm(PCM('i', 32, b << 8))[0], '32-bit integer keyframe (planes)')
    f = (b / (1 << 23)).astype(np.float32)
    add_good(st.put_pcm(PCM('f', 32, f.view(np.uint32)))[0], 'float32 holding 24-bit values (f32int)')
    g = (np.sin(np.arange(R) * 0.01) * 0.3 + 1e-7 * np.arange(R)).astype(np.float32)
    add_good(st.put_pcm(PCM('f', 32, g.view(np.uint32)))[0], 'float32 general (planes)')

    n = len(b)
    t = np.arange(n)
    edits = []
    edits.append(('identity: same audio, 1 s cut at 1.0 s', np.concatenate([b[:R], b[2 * R:]])))
    edits.append(('gain curve: fade out', q(b * np.clip(1.5 - t / n * 1.5, 0, 1))))
    edits.append(('EQ, low shelf (encoder picks the model)', q(lfilter([1.2, -0.9], [1, -0.75], b))))
    edits.append(('EQ with fade in (encoder picks the model)', q(lfilter([1.1, -0.5], [1, -0.4], b) * np.clip(t / (R * 0.8), 0, 1))))
    echo = b.astype(np.float64).copy()
    echo[4410:] += 0.4 * b[:-4410]
    edits.append(('sparse forward: echo added (92 ms)', q(echo)))
    edits.append(('ADD: new material in the middle', np.concatenate([b[:R], signal(9, R // 2), b[R:]])))
    for note, x in edits:
        oid = st.put_pcm(PCM('i', 24, x), [('base', win(bid, n))], budget=30)[0]
        add_good(oid, note)
    # echo removed: the reference has the echo, the target does not
    eid = st.put_pcm(PCM('i', 24, q(echo)))[0]
    oid = st.put_pcm(PCM('i', 24, b[:n - 7]), [('base', win(eid, n))], budget=30)[0]   # avoid same id as base
    add_good(oid, 'sparse inverse: echo removed')
    # mix window: mono = (L + R) / 2 of a stereo pair
    lid = st.put_pcm(PCM('i', 24, signal(3)))[0]
    rid = st.put_pcm(PCM('i', 24, signal(4)))[0]
    mono = (signal(3) + signal(4)) >> 1
    oid = st.put_pcm(PCM('i', 24, q(mono * 0.9)), [('mix', {'mix': [win(lid, n), win(rid, n)]})], budget=30)[0]
    add_good(oid, 'window: mix of two blocks')
    # window over two concatenated blocks with an offset
    b2 = signal(5)
    b2id = st.put_pcm(PCM('i', 24, b2))[0]
    cat = np.concatenate([b, b2])[R:R + n]
    oid = st.put_pcm(PCM('i', 24, q(cat * 0.8)), [('cat', {'cat': [bid, b2id], 'off': R, 'len': n})], budget=30)[0]
    add_good(oid, 'window: slice across two blocks')
    # carried history (feedback model reads the end of the previous block)
    prev = q(echo[:n // 2])
    pid = st.put_pcm(PCM('i', 24, prev))[0]
    nxt = q(echo[n // 2:])
    oid = st.put_pcm(PCM('i', 24, nxt), [('base', {'cat': [bid], 'off': n // 2, 'len': n - n // 2})],
                     hist=({'cat': [pid], 'off': len(prev) - R, 'len': R}, prev[-R:]), budget=30)[0]
    add_good(oid, 'delta with carried history')
    # dense feedback (model 4) needs effort=max
    E.SETTINGS['effort'] = 'max'
    rev = b.astype(np.float64).copy()
    rng = np.random.default_rng(2)
    ir = rng.standard_normal(3000) * np.exp(-np.arange(3000) / 600) * 0.05
    rev = q(lfilter(ir, [1], b) + b)
    oid = st.put_pcm(PCM('i', 24, rev), [('base', win(bid, n))], budget=120)[0]
    add_good(oid, 'effort max: long filter (reverb added)')
    revid = st.put_pcm(PCM('i', 24, rev))[0]
    oid = st.put_pcm(PCM('i', 24, b[:n - 3]), [('base', win(revid, n))], budget=120)[0]
    add_good(oid, 'effort max: dense feedback (reverb removed)')
    E.SETTINGS['effort'] = 'fast'
    # blobs
    t1 = 'メモ\n1行目\n2行目\n'.encode() * 50
    t1id = st.put_blob(t1)
    add_good(t1id, 'blob (raw)')
    add_good(st.put_blob(t1 + '3行目\n'.encode(), base=t1id), 'blob against a base (bindelta)')
    # JSON objects
    tree = st.put_json('tree', {'entries': [{'name': 'memo.txt', 'kind': 'blob', 'id': t1id, 'exec': False}]})
    add_good(tree, 'tree')
    commit = st.put_json('commit', {'tree': tree, 'parents': [], 'software': 'test', 'message': 'テスト',
                                    'author': {'name': 'a', 'email': '', 'time': 1765500000, 'tz': '+0900'},
                                    'committer': {'name': 'a', 'email': '', 'time': 1765500000, 'tz': '+0900'}})
    add_good(commit, 'commit')
    # signed commit (SSH signature, namespace seri) with a fixed test key
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
    from cryptography.hazmat.primitives import serialization as _S
    kp = os.path.join(os.path.dirname(OUT), 'test_signing_key')
    open(kp, 'wb').write(Ed25519PrivateKey.from_private_bytes(bytes(range(32))).private_bytes(
        _S.Encoding.PEM, _S.PrivateFormat.OpenSSH, _S.NoEncryption()))
    from seri import sign as SG
    cobj = {'tree': tree, 'parents': [commit], 'software': 'test', 'message': '署名つき',
            'author': {'name': 'a', 'email': 'a@example.com', 'time': 1765500001, 'tz': '+0900'},
            'committer': {'name': 'a', 'email': 'a@example.com', 'time': 1765500001, 'tz': '+0900'}}
    cobj['sig'] = {'format': 'ssh', 'value': SG.sign(canonical_json(cobj), kp)}
    os.remove(kp)
    add_good(st.put_json('commit', cobj), 'commit with an SSH signature (sig)')
    # audio object whose blocks have different lengths (lens)
    p1 = st.put_pcm(PCM('i', 24, b[:3000]))[0]
    p2 = st.put_pcm(PCM('i', 24, b[3000:8000]))[0]
    aud = {'format': {'kind': 'flac', 'sample': 'i', 'bits': 24, 'rate': 48000, 'channels': 1},
           'parts': None, 'frames': 8000, 'block': 1440000, 'carry': 48000, 'restart': 4,
           'blocks': [[p1], [p2]], 'lens': [3000, 5000], 'file': {'sha256': '0' * 64, 'size': 0, 'exact': 'samples'}}
    add_good(st.put_json('audio', aud), 'audio object with blocks of different lengths (lens)')

    # ---- hand-made diffs: reach every branch of B.4/B.5 the encoder may not choose by itself ----
    import struct as _st
    import zstandard as _z

    def pack(head, resid=(), lit=(), aux=None, trailing=b'', rtrail=b'', rcut=0):
        cat = lambda xs: np.concatenate([np.asarray(v, np.int64) for v in xs]) if len(xs) else np.zeros(0, np.int64)
        hb = _z.ZstdCompressor(level=19).compress(canonical_json(head)) + trailing
        r = cat(resid)
        rb = (E.zigzag_planes(r[:len(r) - rcut]) + rtrail) if head.get('res') == 'zstd' else E.flac_bytes(r)
        lb = E.flac_bytes(cat(lit))
        ab = E.flac_bytes(np.asarray(aux, np.int64)) if aux is not None else b''
        return E.MAGIC + _st.pack('<IIII', len(hb), len(rb), len(lb), len(ab)) + hb + rb + lb + ab

    def put_crafted(note, base_spec, blob, hist_spec=None, bits=24):
        base = st.window(base_spec)
        hist = st.window(hist_spec) if hist_spec else None
        x = E.decode_diff(base, blob, hist)[0]
        lim = 1 << (bits - 1)
        assert x.min() >= -lim and x.max() < lim, note
        deps = sorted(set(st.deps_of_window(base_spec) + (st.deps_of_window(hist_spec) if hist_spec else [])))
        depth = 1 + max(st.depth(d) for d in deps)
        oid = PCM('i', bits, x).id
        st.write_record(oid, 'pcm', 'delta', deps, {'bits': bits, 'base': base_spec, 'hist': hist_spec, 'depth': depth}, blob)
        st.cache.clear()
        add_good(oid, 'hand-made: ' + note)
        return oid

    rng = np.random.default_rng(11)
    small = lambda n, a=40: rng.integers(-a, a + 1, n)
    Q26, Q28 = 1 << 26, 1 << 28
    nb = len(b)
    W = win(bid, nb)
    # plain ARX (model 2) without src, with a long-lag tap
    ma = [0] * 33
    ma[16], ma[15], ma[17] = int(0.8 * Q26), int(0.1 * Q26), int(-0.05 * Q26)
    ar = [int(0.02 * Q26)] + [0] * 15
    n = 9600
    put_crafted('model 2 (ARX) without src, with an lt tap',
                W, pack({'ops': [{'t': 'COPY', 'n': n, 'b': 2000, 'm': 2, 'ma': ma, 'ar': ar, 'lt': [[4000, int(0.1 * Q26)]]}]}, [small(n)]))
    # model 3: gain curve with distinct first and last knots; T head reads real samples (b >= 16)
    K = 480
    g = [int(Q28 * v) for v in np.linspace(0.3, 1.2, n // K + 2)]
    g[0], g[-1] = int(0.05 * Q28), int(1.9 * Q28)
    put_crafted('model 3 boundary gains (first and last knot differ from the curve)',
                W, pack({'ops': [{'t': 'COPY', 'n': n, 'b': 30000, 'm': 3, 'ma': ma, 'ar': ar, 'g': g, 'K': K}]}, [small(n)]))
    # model 1 with K=120 and model 0 at a negative position (reads zeros before the reference)
    g1 = [int(Q28 * v) for v in rng.uniform(0.2, 1.0, 2000 // 120 + 2)]
    put_crafted('model 0 at negative b, then model 1 with K=120',
                W, pack({'ops': [{'t': 'COPY', 'n': 2000, 'b': -1500, 'm': 0},
                                 {'t': 'COPY', 'n': 2000, 'b': 5000, 'm': 1, 'g': g1, 'K': 120}]}, [small(2000), small(2000)]))
    # model 6 with negative and positive tap offsets; model 5 with an empty lt
    put_crafted('model 6 with negative and positive offsets, model 5 with empty lt',
                W, pack({'ops': [{'t': 'COPY', 'n': 3000, 'b': 100, 'm': 6, 'taps': [[-300, int(0.5 * Q26)], [0, int(0.4 * Q26)], [2500, int(-0.2 * Q26)]]},
                                 {'t': 'COPY', 'n': 3000, 'b': 9000, 'm': 5, 'D': 3, 'ma1': int(0.7 * Q26), 'lt': []}]}, [small(3000), small(3000)]))
    # hist longer than P-2: only the last P-2 samples are placed before position 0
    longprev = signal(21, 60000)
    lpid = st.put_pcm(PCM('i', 24, longprev))[0]
    put_crafted('hist longer than P-2 (clamped), model 5 reading 48002 back',
                W, pack({'ops': [{'t': 'COPY', 'n': 4000, 'b': 0, 'm': 5, 'D': 0, 'ma1': int(0.5 * Q26), 'lt': [[48002, int(0.3 * Q26)], [1, int(0.2 * Q26)]]}]}, [small(4000)]),
                hist_spec={'cat': [lpid], 'off': 0, 'len': 60000})
    # long FIR source used by models 0, 1 and 3 (src = 1)
    hq = rng.integers(-3000, 3001, 4096)
    hq[2047] = 1 << 22
    ops = [{'t': 'COPY', 'n': 3000, 'b': 0, 'm': 0, 'src': 1},
           {'t': 'COPY', 'n': 3000, 'b': 4000, 'm': 1, 'src': 1, 'g': [int(0.7 * Q28)] * (3000 // 2400 + 2), 'K': 2400},
           {'t': 'COPY', 'n': 3000, 'b': 8000, 'm': 3, 'src': 1, 'ma': ma, 'ar': ar, 'g': [int(0.9 * Q28)] * (3000 // 480 + 2), 'K': 480}]
    put_crafted('long FIR (N=4096) as the source of models 0, 1 and 3',
                W, pack({'ops': ops, 'fir': {'N': 4096, 'q': 23}}, [small(3000), small(3000), small(3000)], aux=hq))
    # short dense feedback (model 4) next to an ADD
    ga = (rng.standard_normal(200) * 300).astype(np.int64)
    put_crafted('dense feedback with L=200, then ADD',
                W, pack({'ops': [{'t': 'COPY', 'n': 5000, 'b': 1000, 'm': 4}, {'t': 'ADD', 'n': 1000}],
                         'dense': {'L': 200, 'q': 20, 'ma': int(0.6 * (1 << 20)), 'D': 7}}, [small(5000)], [small(1000, 100000)], aux=ga))
    # 16-bit target
    put_crafted('16-bit target (values must fit 16 bits)',
                {'cat': [st.put_pcm(PCM('i', 16, b >> 8))[0]], 'off': 0, 'len': nb},
                pack({'ops': [{'t': 'COPY', 'n': 6000, 'b': 0, 'm': 0}]}, [small(6000, 5)]), bits=16)

    # sparse residual stored as zstd byte planes (res: zstd), across two COPY ops and an ADD
    sp = np.zeros(8000, np.int64)
    pos = rng.choice(8000, 120, replace=False)
    sp[pos] = rng.choice([-1, 1, 2, -300, 70000, -70000], 120)
    put_crafted('sparse residual as zstd byte planes (res: zstd), two COPY ops and an ADD',
                W, pack({'ops': [{'t': 'COPY', 'n': 5000, 'b': 0, 'm': 0}, {'t': 'ADD', 'n': 500},
                                 {'t': 'COPY', 'n': 3000, 'b': 20000, 'm': 1, 'g': [int(0.5 * Q28)] * 4, 'K': 2400}], 'res': 'zstd'},
                        [sp[:5000], sp[5000:]], [small(500, 100000)]))

    # resampling source (rs): read rate 1.03, start before the reference (reads zeros), models 0 and 2 on it
    T_, P_ = 8, 4
    ph_ = np.arange(P_ + 1)[:, None] / P_
    d_ = (np.arange(T_)[None, :] - (T_ // 2 - 1)) - ph_
    rtab = np.round(np.sinc(d_) * np.hanning(T_ + 2)[1:-1][None, :] * (1 << 22)).astype(np.int64).ravel()
    rs_h = {'T': T_, 'P': P_, 'q': 22, 'r': int(1.03 * (1 << 32)), 'c': int(-5.25 * (1 << 32)), 'n': 6000}
    put_crafted('resampling source (rs) with a negative start, read by models 0 and 2',
                W, pack({'ops': [{'t': 'COPY', 'n': 3000, 'b': 0, 'm': 0, 'src': 1},
                                 {'t': 'COPY', 'n': 3000, 'b': 3000, 'm': 2, 'src': 1, 'ma': ma, 'ar': ar}], 'rs': rs_h},
                        [small(3000), small(3000)], aux=rtab))
    # WSOLA-style source (ola): frames of 256 every 128, first frame before the output, models 1 and 3 on it
    N_ = 256
    whalf = np.round(0.5 * (1 - np.cos(2 * np.pi * np.arange(N_ // 2 + 1) / N_)) * (1 << 22)).astype(np.int64)
    nf_ = -(-(5000 + 100) // (N_ // 2))
    ola_h = {'N': N_, 'q': 22, 't0': -100, 'n': 5000,
             's': [int(v) for v in 4000 + np.arange(nf_) * 125 + rng.integers(-20, 21, nf_)]}
    put_crafted('WSOLA source (ola) with t0 < 0, read by models 1 and 3',
                W, pack({'ops': [{'t': 'COPY', 'n': 2500, 'b': 0, 'm': 1, 'src': 1, 'g': [int(0.8 * Q28)] * 3, 'K': 2400},
                                 {'t': 'COPY', 'n': 2500, 'b': 2500, 'm': 3, 'src': 1, 'ma': ma, 'ar': ar,
                                  'g': [int(1.1 * Q28)] * (2500 // 480 + 2), 'K': 480}], 'ola': ola_h},
                        [small(2500), small(2500)], aux=whalf))

    # model 7 (ARX + memory polynomial): a soft clip chosen by the encoder, and a hand-made op with
    # odd and even polynomial terms, negative coefficients and feedback
    soft = np.round(np.tanh(3 * b / E.FULL) * 0.5 * E.FULL).astype(np.int64)
    sid = st.put_pcm(PCM('i', 24, soft), [('base', W)], budget=120)[0]
    assert 7 in models_of(st, sid), models_of(st, sid)
    add_good(sid, 'encoder: soft clip (model 7, ARX + memory polynomial)')
    mp = [0] * E.MP_N
    mp[3], mp[7 + 3], mp[14 + 2], mp[21 + 4], mp[28 + 3], mp[35 + 1], mp[42 + 3], mp[49 + 6] = (
        int(-0.3 * Q26), int(-0.2 * Q26), int(0.05 * Q26), int(0.02 * Q26), int(0.1 * Q26), int(-0.04 * Q26),
        int(0.03 * Q26), int(-0.01 * Q26))
    put_crafted('model 7 with odd and even terms, negative coefficients and feedback',
                W, pack({'ops': [{'t': 'COPY', 'n': 6000, 'b': 1000, 'm': 7, 'ma': ma, 'ar': ar, 'mp': mp},
                                 {'t': 'ADD', 'n': 300},
                                 {'t': 'COPY', 'n': 2000, 'b': -500, 'm': 7, 'ma': ma, 'ar': [0] * 16, 'mp': mp}]},
                        [small(6000), small(2000)], [small(300, 50000)]))

    # model 7 at the edge: x = -2^23 gives e_p = +2^23 (one past 24-bit); intermediate terms are not clipped,
    # coefficients of exactly 2^30 are allowed, and the sum is clipped only once at the end
    edge = np.array([-(1 << 23), (1 << 23) - 1, -(1 << 23), 0, 4000000, -(1 << 23)] * 500, np.int64)
    eid = st.put_pcm(PCM('i', 24, edge))[0]
    emp = [0] * 56
    emp[28 + 3], emp[42 + 3], emp[3], emp[49 + 2] = -(1 << 30), 1 << 30, 1 << 29, -(1 << 28)
    ema = [0] * 33
    ema[16] = 1 << 26
    put_crafted('model 7 at the 24-bit edge (x = -2^23, coefficients of exactly 2^30)',
                {'cat': [eid], 'off': 0, 'len': len(edge)},
                pack({'ops': [{'t': 'COPY', 'n': 2900, 'b': 50, 'm': 7, 'ma': ema, 'ar': [0] * 16, 'mp': emp}]},
                     [np.zeros(2900, np.int64)]))

    # ---- hand-made records that must be refused ----
    def bad_record(why, otype, enc, deps, params, payload, as_if=None):
        """as_if: (base spec, a valid diff, bits) whose result a decoder that skipped the rule would
        produce; the record is stored under that content's id, so only the rule itself can refuse it."""
        if as_if is not None and otype == 'pcm':
            bspec, valid, bits_ = as_if
            x = E.decode_diff(st.window(bspec), valid)[0]
            body = np.asarray(x, '<i4').tobytes()
            oid = object_id('pcm', _st.pack('<cBQ', b'i', bits_, len(x)) + body)
        elif as_if is not None:
            oid = object_id(otype, as_if)
        else:
            oid = object_id('pcm', why.encode())
        assert not st.has(oid), why
        st.write_record(oid, otype, enc, deps, params, payload)
        bad.append({'id': oid, 'why': why})

    okdiff = pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0}]}, [small(1000)])
    P = lambda base, hist=None, depth=1, bits=24: {'bits': bits, 'base': base, 'hist': hist, 'depth': depth}
    bad_record('window runs past the end of its blocks', 'pcm', 'delta', [bid], P({'cat': [bid], 'off': nb - 10, 'len': 100}), okdiff)
    W0 = win(bid, nb)
    d1 = pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0}]}, [small(1000)])
    bad_record('depth above 64', 'pcm', 'delta', [bid], P(W0, depth=65), d1, (W0, d1, 24))
    d2 = pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0}]}, [small(1000)])
    bad_record('deps do not list the base', 'pcm', 'delta', [], P(W0), d2, (W0, d2, 24))
    r1 = small(1000)
    bad_record('unknown field in an op', 'pcm', 'delta', [bid], P(W0),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0, 'x': 1}]}, [r1]),
               (W0, pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0}]}, [r1]), 24))
    r1 = small(1000)
    bad_record('src on model 5', 'pcm', 'delta', [bid], P(W0),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 5, 'D': 0, 'ma1': Q26, 'lt': [], 'src': 1}], 'fir': {'N': 4096, 'q': 23}}, [r1], aux=hq),
               (W0, pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 5, 'D': 0, 'ma1': Q26, 'lt': []}]}, [r1]), 24))
    r1 = small(1000)
    bad_record('gain curve without K', 'pcm', 'delta', [bid], P(W0),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 1, 'g': [Q28] * 3}]}, [r1]),
               (W0, pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 1, 'g': [Q28] * 3, 'K': 2400}]}, [r1]), 24))
    bad_record('auxiliary stream shorter than N', 'pcm', 'delta', [bid], P(win(bid, nb)),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0, 'src': 1}], 'fir': {'N': 4096, 'q': 23}}, [small(1000)], aux=hq[:100]))
    r1 = small(1000)
    bad_record('extra bytes after the zstd frame of the diff header', 'pcm', 'delta', [bid], P(W0),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0}]}, [r1], trailing=b'\0\0\0\0'),
               (W0, pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0}]}, [r1]), 24))
    d3 = pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0}]}, [small(1000)])
    bad_record('decoded samples do not fit the bit depth', 'pcm', 'delta', [bid], P(W0, bits=16), d3, (W0, d3, 16))
    r1 = small(1000)
    bad_record('unknown residual coding', 'pcm', 'delta', [bid], P(W0),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0}], 'res': 'lz4'}, [r1]),
               (W0, pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0}]}, [r1]), 24))
    bad_record('zstd residual shorter than the ops', 'pcm', 'delta', [bid], P(W0),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0}], 'res': 'zstd'}, [small(1000)], rcut=1))
    r1 = small(1000)
    bad_record('extra bytes after the zstd residual frame', 'pcm', 'delta', [bid], P(W0),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0}], 'res': 'zstd'}, [r1], rtrail=b'\0\0'),
               (W0, pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0}], 'res': 'zstd'}, [r1]), 24))
    bad_record('rs with a phase count that is not a power of two', 'pcm', 'delta', [bid], P(W0),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0, 'src': 1}], 'rs': dict(rs_h, P=6, n=1000)},
                    [small(1000)], aux=np.zeros(7 * T_, np.int64)))
    bad_record('rs table shorter than (P+1)*T', 'pcm', 'delta', [bid], P(W0),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0, 'src': 1}], 'rs': dict(rs_h, n=1000)},
                    [small(1000)], aux=rtab[:-1]))
    bad_record('ola with t0 = -N (must be greater than -N)', 'pcm', 'delta', [bid], P(W0),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 0, 'src': 1}], 'ola': dict(ola_h, t0=-N_, n=1000, s=ola_h['s'][:10])},
                    [small(1000)], aux=whalf))
    r1 = small(1000)
    bad_record('src on model 6 with an rs source', 'pcm', 'delta', [bid], P(W0),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 6, 'taps': [[0, Q26]], 'src': 1}], 'rs': dict(rs_h, n=1000)}, [r1], aux=rtab),
               (W0, pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 6, 'taps': [[0, Q26]]}]}, [r1]), 24))
    r1 = small(1000)
    bad_record('model 7 with a polynomial of the wrong length', 'pcm', 'delta', [bid], P(W0),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 7, 'ma': ma, 'ar': ar, 'mp': mp[:-1]}]}, [r1]),
               (W0, pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 7, 'ma': ma, 'ar': ar, 'mp': mp[:-1] + [0]}]}, [r1]), 24))
    big = list(mp)
    big[0] = (1 << 30) + 1
    bad_record('model 7 coefficient larger than 2^30', 'pcm', 'delta', [bid], P(W0),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 7, 'ma': ma, 'ar': ar, 'mp': big}]}, [small(1000)]))
    bad_record('src on model 7 with an rs source', 'pcm', 'delta', [bid], P(W0),
               pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 7, 'ma': ma, 'ar': ar, 'mp': mp, 'src': 1}],
                     'rs': dict(rs_h, n=1000)}, [r1], aux=rtab),
               (W0, pack({'ops': [{'t': 'COPY', 'n': 1000, 'b': 0, 'm': 7, 'ma': ma, 'ar': ar, 'mp': mp}]}, [r1]), 24))
    bad_record('extra bytes after a raw zstd frame', 'blob', 'raw', [], {}, _z.ZstdCompressor().compress(b'hello') + b'junk', b'hello')
    # an object whose JSON is not canonical: the id matches its bytes, but it must still be refused
    nc = b'{"entries": []}'
    ncid = object_id('tree', nc)
    st.write_record(ncid, 'tree', 'raw', [], {}, _z.ZstdCompressor().compress(nc))
    bad.append({'id': ncid, 'why': 'tree JSON not in canonical form', 'level': 'object'})
    for why, obj, typ in (
            ('audio lens do not add up to frames', dict(aud, lens=[3000, 4999]), 'audio'),
            ('commit sig without a value', dict(cobj, sig={'format': 'ssh'}), 'commit'),
            ('audio lens holding true instead of an integer', dict(aud, lens=[True, 7999]), 'audio'),
            ('audio file.exact that is not bytes or samples', dict(aud, file=dict(aud['file'], exact=False)), 'audio'),
            ('commit sig that is null', dict(cobj, sig=None), 'commit')):
        raw = canonical_json(obj)
        oid_ = object_id(typ, raw)
        st.write_record(oid_, typ, 'raw', [], {}, _z.ZstdCompressor().compress(raw))
        bad.append({'id': oid_, 'why': why, 'level': 'object'})

    # ---------------------------------------------------------------- update 8: float64, fdelta
    from seri import flt as FL
    from seri.storage import _int_diff
    sp = np.array([0.0, -0.0, np.inf, -np.inf, 2.0 ** -1074, -2.0 ** -1022, 1.0, -1.5, 1e300], np.float64)
    f64 = np.concatenate([sp, np.sin(np.arange(4000) * 0.013) * 0.7]).view(np.uint64).copy()
    f64[3] = 0x7FF8000000000123                                      # NaN with a payload
    f64[4] = 0xFFF0000000000001                                      # signalling NaN, negative
    add_good(st.put_pcm(PCM('f', 64, f64))[0], 'float64 keyframe (planes, 8 planes) with -0, inf, NaN payloads, subnormals')

    rngf = np.random.default_rng(21)
    NF = 9000
    tf = np.arange(NF)
    fb = (np.sin(tf * 0.021) * 0.4 + rngf.standard_normal(NF) * 0.01).astype(np.float32)
    fb[:12] = np.array([0.0, -0.0, np.inf, -np.inf, np.nan, 2.0 ** -149, -2.0 ** -149, 2.0 ** -24,
                        -1.0, 1.0, 3.0, -3.0], np.float32)
    fbu = fb.view(np.uint32).copy()
    fbu[4] = 0xFFC00001                                              # negative NaN with a payload
    fbid = st.put_pcm(PCM('f', 32, fbu))[0]
    add_good(fbid, 'float32 base for fdelta (planes) with -0, +-inf, NaN payload, subnormals, 2^-24')

    def put_fd(note, body, base_id=fbid, good_=True):
        b_ = st.pcm(base_id)
        x = FL.decode(body, b_.x, _int_diff)
        oid = PCM('f', 32, x).id
        st.write_record(oid, 'pcm', 'fdelta', [base_id], {'base': base_id, 'depth': 1 + st.depth(base_id), 'n': len(b_)}, body)
        st.cache.clear()
        add_good(oid, 'fdelta: ' + note)
        return oid, x

    def seg(mode, n, data=b''):
        return _st.pack('<BII', mode, n, len(data)) + data

    def gain_data(g0, dg, exc_pos, words):
        gaps, prev = b'', -1
        for e in exc_pos:
            gaps += FL._uleb(e - prev - 1)
            prev = e
        return _st.pack('<QQI', g0, dg, len(exc_pos)) + gaps + np.asarray(words, '<u4').tobytes()

    def f64b(v):
        return int(np.array([v], np.float64).view(np.uint64)[0])

    # encoder output: part gain, fade, saturation (split), unchanged
    for note, y in (('encoder: -3 dB on samples 3000-6000', np.where((tf >= 3000) & (tf < 6000), fb * np.float32(10 ** (-3 / 20)), fb)),
                    ('encoder: linear fade out (gain ramp)', (fb.astype(np.float64) * np.linspace(1, 0, NF)).astype(np.float32)),
                    ('encoder: tanh saturation (split: integer layer diff + ranks)', np.tanh(fb * np.float32(2)).astype(np.float32))):
        yu = y.astype(np.float32).view(np.uint32).copy()
        yu[:12] = fbu[:12]                                             # keep the special values as they are
        oid, _ = st.put_pcm(PCM('f', 32, yu), fbases=[('base', fbid)])[:2]
        assert st.header(oid)[0]['enc'] == 'fdelta', note
        add_good(oid, 'fdelta ' + note)
    # hand-made: every mode, exceptions at the first and last position, -0 / subnormal gain
    g_ = f64b(0.5)
    exc = [0, 4, 8999 - 3000]
    pred, _ok = FL.gain_predict(fbu[3000:9000], g_, 0)
    words = [0x7FC00000, 0x80000000, 0x00000001]
    put_fd('hand-made: same, gain with exceptions at both ends, literal, split',
           FL.build([seg(0, 1000), seg(3, 1000, np.asarray(fbu[1000:2000] ^ 1, '<u4').tobytes()),
                     FL.encode_segment(2, fbu[2000:3000], fbu[2000:3000], lambda ix, ib: E.encode_diff(ix, ib, {})[0]),
                     seg(1, 6000, gain_data(g_, 0, exc, words))], compress=False))
    put_fd('hand-made: gain -0.0 (keeps signs: x * -0 = -0 or +0), compressed body',
           FL.build([seg(1, NF, gain_data(f64b(-0.0), 0, [2, 3, 4], [fbu[2], fbu[3], fbu[4]]))], compress=True))
    ones = np.full(16, 0x3F800000, np.uint32)
    onesid = st.put_pcm(PCM('f', 32, ones))[0]
    add_good(onesid, 'float32 base of 1.0')
    _, xr = put_fd('hand-made: ramp g0 = 1, dg = -1/3: at n = 3 the rule gives exactly 0 (an FMA would give 0x24800000)',
                   FL.build([seg(1, 16, gain_data(f64b(1.0), 0xBFD5555555555555, [], []))], compress=False), base_id=onesid)
    assert int(xr[3]) == 0
    one = np.full(64, 0x3F800001, np.uint32)                           # 1 + 2^-23
    oneid = st.put_pcm(PCM('f', 32, one))[0]
    add_good(oneid, 'float32 base 1 + 2^-23 (for the double rounding case)')
    _, xo = put_fd('hand-made: double rounding RN64 then RN32 (1+2^-23) * 0x3fefffffe0000040 = 0x3f800000',
                   FL.build([seg(1, 64, gain_data(0x3FEFFFFFE0000040, 0, [], []))], compress=False), base_id=oneid)
    assert int(xo[0]) == 0x3F800000
    # split ranks at I = 0 (both zero signs, NaN) and at the clipped ends (+-inf)
    zu = np.array([0x00000000, 0x80000000, 0x33800000, 0xB3800000, 0x7F800001, 0xFFFFFFFF, 0x7F800000, 0xFF800000,
                   0x3F800000, 0xBF800000, 0x34000000], np.uint32)
    zu = np.tile(zu, 200)
    zbid = st.put_pcm(PCM('f', 32, np.zeros(len(zu), np.uint32)))[0]
    add_good(zbid, 'float32 base of zeros')
    put_fd('hand-made: split ranks at I = 0 (+0, -0, 2^-24, NaN) and at the ends (+-inf)',
           FL.build([FL.encode_segment(2, zu, np.zeros(len(zu), np.uint32), lambda ix, ib: E.encode_diff(ix, ib, {})[0])],
                    compress=False), base_id=zbid)

    def bad_fd(why, body, base_id=fbid, as_if=None, params=None):
        b_ = st.pcm(base_id)
        oid = PCM('f', 32, as_if).id if as_if is not None else object_id('pcm', why.encode())
        assert not st.has(oid), why
        st.write_record(oid, 'pcm', 'fdelta', [base_id], params or {'base': base_id, 'depth': 1 + st.depth(base_id), 'n': len(b_)}, body)
        bad.append({'id': oid, 'why': why})

    lit = np.asarray(fbu, '<u4').tobytes()
    flip = (fbu ^ 1).astype(np.uint32)
    bad_fd('fdelta: segments do not add up to the block length', FL.build([seg(3, NF - 1, lit[:-4])], False), as_if=None)
    var = lambda k: (fbu ^ k).astype(np.uint32)
    vlit = lambda k: np.asarray(var(k), '<u4').tobytes()
    bad_fd('fdelta: segment of length 0', FL.build([seg(0, 0), seg(3, NF, vlit(5))], False), as_if=var(5))
    bad_fd('fdelta: unknown segment mode', FL.build([seg(9, NF, vlit(6))], False), as_if=var(6))
    mixed = np.concatenate([fbu[:1000], var(7)[1000:]]).astype(np.uint32)
    bad_fd('fdelta: same segment carrying data', FL.build([seg(0, 1000, b'\0'), seg(3, NF - 1000, vlit(7)[4000:])], False),
           as_if=mixed)
    _body = _st.pack('<I', 1) + seg(3, NF, vlit(9)) + b'\0'                # the extra byte is inside decoded_len
    bad_fd('fdelta: extra bytes after the segments', b'SFD1' + _st.pack('<BI', 0, len(_body)) + _body, as_if=var(9))
    bad_fd('fdelta: non-finite gain parameter', FL.build([seg(1, NF, gain_data(0x7FF0000000000000, 0, [], []))], False))
    bad_fd('fdelta: exception gap not in the shortest form',
           FL.build([seg(1, NF, _st.pack('<QQI', f64b(1.0), 0, 1) + b'\x80\x00' + _st.pack('<I', fbu[0]))], False))
    bad_fd('fdelta: exception position past the segment',
           FL.build([seg(1, 10, gain_data(f64b(1.0), 0, [], []) [:16] + _st.pack('<I', 1) + FL._uleb(10) + _st.pack('<I', 0)),
                     seg(0, NF - 10)], False))
    bad_fd('fdelta: exception words do not match the count',
           FL.build([seg(1, NF, gain_data(f64b(1.0), 0, [2, 3, 4], [fbu[2], fbu[3]]))], False))
    bad_fd('fdelta: non-finite prediction (inf base) not listed as an exception',
           FL.build([seg(1, NF, gain_data(f64b(1.0), 0, [4], [fbu[4]]))], False))
    srd = E.encode_diff(FL.ilayer(flip), FL.ilayer(fbu), {})[0]
    ranks = FL.pack_ranks(flip, FL.ilayer(flip))
    wr = FL.BitWriter()
    ixf = FL.ilayer(flip)
    for k_ in range(NF):
        FL.put_rank(wr, FL._rank1(int(flip[k_]), int(ixf[k_])), FL.width_of(int(ixf[k_])))
    assert wr.n, 'need padding bits for this vector'
    ranks = bytearray(wr.done())
    ranks[-1] |= 1
    bad_fd('fdelta: non-zero padding after the ranks',
           FL.build([seg(2, NF, _st.pack('<I', len(srd)) + srd + bytes(ranks))], False), as_if=flip)
    bad_fd('fdelta: base is an integer block', FL.build([seg(0, n)], False), base_id=bid, as_if=None,
           params={'base': bid, 'depth': 1 + st.depth(bid), 'n': n})
    bad_fd('fdelta: on a float64 base', FL.build([seg(0, len(f64))], False), base_id=st.put_pcm(PCM('f', 64, f64))[0],
           params=None)
    bad_fd('fdelta: an unknown parameter', FL.build([seg(3, NF, vlit(8))], False), as_if=var(8),
           params={'base': fbid, 'depth': 1 + st.depth(fbid), 'n': NF, 'extra': 1})
    # an unknown pcm type and a float planes record of a bit depth that does not exist
    up = _st.pack('<cBQ', b'u', 16, 4) + np.zeros(4, '<u4').tobytes()
    uid = object_id('pcm', up)
    st.write_record(uid, 'pcm', 'raw', [], {}, _z.ZstdCompressor().compress(up))
    bad.append({'id': uid, 'why': 'pcm of an unknown sample type (u)', 'level': 'object'})
    fp = _st.pack('<cBQ', b'f', 16, 4) + np.zeros(4, '<u4').tobytes()
    fid_ = object_id('pcm', fp)
    st.write_record(fid_, 'pcm', 'planes', [], {'kind': 'f', 'bits': 16, 'n': 4}, _z.ZstdCompressor().compress(np.zeros(16, np.uint8).tobytes()))
    bad.append({'id': fid_, 'why': 'float planes with bits 16'})
    # reserved object kinds are not readable in v1.0
    for why, typ, raw in (('object of the reserved type array', 'array', b'{}'),
                          ('tree entry of the reserved kind array',
                           'tree', canonical_json({'entries': [{'exec': False, 'id': '0' * 64, 'kind': 'array', 'name': 'a'}]}))):
        oid_ = object_id(typ, raw)
        st.write_record(oid_, typ, 'raw', [], {}, _z.ZstdCompressor().compress(raw))
        bad.append({'id': oid_, 'why': why, 'level': 'object'})
    # audio objects of the new kinds (good) and broken ones (bad)
    parts_id = st.put_blob(b'RIFF-like header and trailer bytes')
    for kind, extra in (('rf64', {}), ('bw64', {}), ('w64', {}), ('aifc-le', {}), ('caf', {'order': 'be'})):
        o = dict(aud, parts=parts_id, format=dict(aud['format'], kind=kind, prefix=20, payload=24000, **extra))
        raw = canonical_json(o)
        oid_ = st.put('audio', raw)
        add_good(oid_, f'audio object of kind {kind}')
    for why, o in (('audio caf without order', dict(aud, parts=parts_id, format=dict(aud['format'], kind='caf', prefix=20, payload=24000))),
                   ('audio of an unknown format kind', dict(aud, format=dict(aud['format'], kind='mp3'))),
                   ('audio float with bits 16', dict(aud, format=dict(aud['format'], sample='f', bits=16)))):
        raw = canonical_json(o)
        oid_ = object_id('audio', raw)
        st.write_record(oid_, 'audio', 'raw', [], {}, _z.ZstdCompressor().compress(raw))
        bad.append({'id': oid_, 'why': why, 'level': 'object'})

    # damaged copies that must be refused
    def damage(src, why, fn):
        raw = bytearray(open(st.path(src), 'rb').read())
        new = fn(raw)
        fake = object_id('pcm', why.encode())                     # an id whose content cannot match
        p = st.path(fake)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        open(p, 'wb').write(bytes(new))
        bad.append({'id': fake, 'why': why})

    delta = next(g_['id'] for g_ in good if g_['enc'] == 'delta')
    damage(bid, 'record is fine but its content does not match the id', lambda r: r)

    def flip_payload(r):
        r[-200] ^= 0x10
        return r
    damage(delta, 'a flipped bit in a diff payload', flip_payload)

    def bad_magic(r):
        r[0:4] = b'XXXX'
        return r
    damage(bid, 'bad record magic', bad_magic)

    def huge_header(r):
        r[4:8] = (1 << 30).to_bytes(4, 'little')
        return r
    damage(bid, 'header length out of range', huge_header)

    for g_ in good:                                               # self-check
        tp, content = st.read(g_['id'])
        assert object_id(tp, content) == g_['id']
    from seri.objects import ObjectError, check
    for b_ in bad:
        st.cache.clear()
        try:
            t_, c_ = st.read(b_['id'])
            if t_ == 'audio':
                from seri.audio import check_audio
                check_audio(json.loads(c_))
            else:
                check(t_, c_)
            raise SystemExit(f'not refused: {b_["why"]}')
        except (StorageError, ObjectError):
            pass
    json.dump({'spec': 'seri 1.0', 'good': good, 'bad': bad}, open(os.path.join(OUT, 'manifest.json'), 'w',
              encoding='utf-8'), ensure_ascii=False, indent=1)
    used = sorted({m for g_ in good for m in g_['models'] if m != 'ADD'})
    encs = sorted({g_['enc'] for g_ in good})
    print(f'{len(good)} good, {len(bad)} bad; encodings {encs}; models {used}')
    for g_ in good:
        print(f'  {g_["enc"]:9s} {str(g_["models"]):14s} {g_["note"]}')


if __name__ == '__main__':
    main()
