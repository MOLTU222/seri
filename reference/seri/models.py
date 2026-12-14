"""Prediction models of the diff engine, as plug-ins.

Each model predicts one segment of the target version A from the reference version B (and,
for feedback models, from the already-decoded past of A). The engine asks every enabled model
for candidates, codes each residual, and keeps the smallest.

To add a model:
  1. subclass Model, give it a NEW `id` (never reuse one: old diffs are decoded by id),
  2. implement candidates(), decode(), validate() and describe(),
  3. decorate it with @register.
Integer arithmetic in predict/decode must be identical, so that decoding is bit-exact.
"""
import numpy as np

from . import engine as E

REGISTRY = {}


def register(cls):
    inst = cls()
    if inst.id in REGISTRY:
        raise ValueError(f'model id {inst.id} is already used by {REGISTRY[inst.id].name}')
    REGISTRY[inst.id] = inst
    return cls


class EncCtx:
    """What a model may look at while encoding one segment."""

    def __init__(self, Ai, S, a0, b0, n, Bi, source_tag, dense=None):
        self.Ai, self.S, self.a0, self.b0, self.n = Ai, S, a0, b0, n
        self.Bi = Bi                       # the reference version itself (S may be a filtered copy)
        self.tag = source_tag              # {'src': 1} when S is the long-FIR output
        self.tgt = Ai[a0:a0 + n].astype(np.int64)
        self.dense = dense
        self.cache = {}                    # models may share work (e.g. the best gain curve)

    def size(self, fields, p):
        """Coded size of a candidate: FLAC residual + a rough parameter cost."""
        r = self.tgt - p
        if np.abs(r).max(initial=0) >= E.FULL:
            return None
        extra = (4 * len(fields.get('g', [])) + 8 * (len(fields.get('ma', [])) + len(fields.get('ar', [])))
                 + 12 * (len(fields.get('lt', [])) + len(fields.get('taps', []))))
        return len(E.flac_bytes(r)) + extra


class DecCtx:
    """What a model may look at while decoding: the reference, the filtered source, global filters."""

    def __init__(self, Bi, Y, dense):
        self.Bi, self.Y, self.dense = Bi, Y, dense


class Model:
    id = None
    name = ''
    effort = 'fast'          # 'fast' models always run; 'max' models only with effort='max'
    any_source = True        # False: only runs on the reference itself, not on the long-FIR output

    def enabled(self):
        return self.effort == 'fast' or E.SETTINGS['effort'] == 'max'

    def candidates(self, ctx):
        """Yield (fields, prediction) pairs; fields are stored in the op (besides 'm')."""
        return []

    def decode(self, dctx, op, n, r, buf, o):
        """Write the n decoded samples into buf[o:o+n]; r is the residual."""
        raise NotImplementedError

    def validate(self, op, head):
        """Raise E.CorruptDiff for anything out of range."""

    def describe(self, op):
        return self.name


def _src(dctx, op):
    return dctx.Y if op.get('src') else dctx.Bi


def _gain(op):
    return (np.array(op['g'], np.int64), op.get('K', E.GAIN_K)) if 'g' in op else (None, E.GAIN_K)


def _check_gain(op):
    if 'K' not in op:
        raise E.CorruptDiff('gain curve without K')
    K = op['K']
    if K not in E.GAIN_KS or len(op['g']) > E.LIMITS['max_knots'] or len(op['g']) < op['n'] // K + 2:
        raise E.CorruptDiff('bad gain curve')


def _check_taps(taps, lo, hi):
    if len(taps) > E.LIMITS['max_taps']:
        raise E.CorruptDiff('too many taps')
    for t in taps:
        if len(t) != 2 or not (lo <= t[0] <= hi):
            raise E.CorruptDiff('bad tap offset')


@register
class Identity(Model):
    id, name = 0, '変化なし'

    def candidates(self, ctx):
        yield {}, E.simple_predict(ctx.S, ctx.b0, ctx.n, None)

    def decode(self, dctx, op, n, r, buf, o):
        buf[o:o + n] = E.simple_predict(_src(dctx, op), op['b'], n, None) + r


@register
class Gain(Model):
    id, name = 1, '音量の変化'

    def candidates(self, ctx):
        best = None
        for K in E.GAIN_KS:
            if K * 4 > ctx.n:
                continue
            gq = E.fit_gain(ctx.tgt / E.FULL, ctx.S[ctx.b0:ctx.b0 + ctx.n] / E.FULL, K)
            fields = {'g': gq, 'K': K}
            p = E.simple_predict(ctx.S, ctx.b0, ctx.n, gq, K)
            sz = ctx.size(fields, p)
            if sz is not None and (best is None or sz < best[0]):
                best = (sz, gq, K)
            yield fields, p
        ctx.cache['gain'] = best

    def decode(self, dctx, op, n, r, buf, o):
        gq, K = _gain(op)
        buf[o:o + n] = E.simple_predict(_src(dctx, op), op['b'], n, gq, K) + r

    def validate(self, op, head):
        _check_gain(op)

    def describe(self, op):
        g = np.array(op['g'], np.float64) / (1 << E.GAIN_Q)
        g = g[g > 0]
        if len(g) == 0:
            return '無音化'
        db = 20 * np.log10(g)
        if db.max() - db.min() < 0.5:
            return f'音量 {np.median(db):+.1f}dB'
        return f'音量カーブ（{db.min():+.1f}〜{db.max():+.1f}dB）'


class _ARXBase(Model):
    def _fit(self, ctx, gq, K):
        mq, aq = E.fit_arx(ctx.Ai, ctx.a0, ctx.n, ctx.S, ctx.b0, gq, K)
        fields = {'ma': mq, 'ar': aq}
        if gq is not None:
            fields.update({'g': gq, 'K': K})
        yield fields, E.arx_predict_enc(ctx.Ai, ctx.a0, ctx.n, ctx.S, ctx.b0, mq, aq, gq, K)
        if E.SETTINGS['effort'] == 'max':
            fl = E.fit_arx_lt(ctx.Ai, ctx.a0, ctx.n, ctx.S, ctx.b0, gq, K)
            if fl is not None and fl[2]:
                mq, aq, lt = fl
                f2 = {'ma': mq, 'ar': aq, 'lt': lt}
                if gq is not None:
                    f2.update({'g': gq, 'K': K})
                yield f2, E.arx_predict_enc(ctx.Ai, ctx.a0, ctx.n, ctx.S, ctx.b0, mq, aq, gq, K, lt)

    def decode(self, dctx, op, n, r, buf, o):
        gq, K = _gain(op)
        mq = np.array(op['ma'], np.int64)
        aq = np.ascontiguousarray(np.array(op['ar'], np.int64))
        acc0 = np.ascontiguousarray(E.arx_ma(_src(dctx, op), op['b'], n, mq, gq, K))
        if op.get('lt'):
            lo = np.ascontiguousarray(np.array([t[0] for t in op['lt']], np.int64))
            lc = np.ascontiguousarray(np.array([t[1] for t in op['lt']], np.int64))
            E._lib.arx_decode_lt(acc0.ctypes.data, aq.ctypes.data, E.P_AR, lo.ctypes.data, lc.ctypes.data,
                                 len(lo), r.ctypes.data, buf.ctypes.data + 8 * o, n, E.ARX_Q, E.LO, E.HI)
        else:
            E._lib.arx_decode(acc0.ctypes.data, aq.ctypes.data, E.P_AR, r.ctypes.data,
                              buf.ctypes.data + 8 * o, n, E.ARX_Q, E.LO, E.HI)

    def validate(self, op, head):
        if len(op.get('ma', [])) != 2 * E.H_MA + 1 or len(op.get('ar', [])) != E.P_AR:
            raise E.CorruptDiff('bad filter size')
        if 'lt' in op:
            _check_taps(op['lt'], 1, E.LT_DMAX + E.LT_W)
        if 'g' in op:
            _check_gain(op)

    def describe(self, op):
        return 'フィルタ（EQなど）' + ('＋長い遅延' if op.get('lt') else '')


@register
class ARX(_ARXBase):
    id, name = 2, 'フィルタ'

    def candidates(self, ctx):
        yield from self._fit(ctx, None, E.GAIN_K)


@register
class GainARX(_ARXBase):
    id, name = 3, '音量＋フィルタ'

    def candidates(self, ctx):
        best = ctx.cache.get('gain')
        if best is not None:
            yield from self._fit(ctx, best[1], best[2])

    def describe(self, op):
        return Gain().describe(op) + '＋' + super().describe(op)


@register
class ARXPoly(Model):
    """Model 7: ARX plus memory-polynomial terms x|x|^(p-1) and |x|^p, p = 2..5, at offsets -3..3 (saturation, distortion)."""
    id, name, any_source = 7, 'フィルタ＋歪み', False

    def candidates(self, ctx):
        try:
            mq, aq, mpq = E.fit_arx_mp(ctx.Ai, ctx.a0, ctx.n, ctx.Bi, ctx.b0)
        except (np.linalg.LinAlgError, ValueError):
            return
        if not mpq.any():
            return
        yield ({'ma': mq, 'ar': aq, 'mp': mpq},
               E.arx_mp_predict_enc(ctx.Ai, ctx.a0, ctx.n, ctx.Bi, ctx.b0, mq, aq, mpq))

    def decode(self, dctx, op, n, r, buf, o):
        mq = np.array(op['ma'], np.int64)
        aq = np.ascontiguousarray(np.array(op['ar'], np.int64))
        acc0 = np.ascontiguousarray(E.arx_ma(dctx.Bi, op['b'], n, mq, None) + E.mp_acc(dctx.Bi, op['b'], n, op['mp']))
        E._lib.arx_decode(acc0.ctypes.data, aq.ctypes.data, E.P_AR, r.ctypes.data,
                          buf.ctypes.data + 8 * o, n, E.ARX_Q, E.LO, E.HI)

    def validate(self, op, head):
        lim = 1 << 30
        for key, ln in (('ma', 2 * E.H_MA + 1), ('ar', E.P_AR), ('mp', E.MP_N)):
            v = op.get(key)
            if not isinstance(v, list) or len(v) != ln or not all(isinstance(c, int) and abs(c) <= lim for c in v):
                raise E.CorruptDiff('bad filter or polynomial')

    def describe(self, op):
        return '歪み・サチュレーション（＋フィルタ）'


@register
class DenseFeedback(Model):
    id, name, effort, any_source = 4, '長い残響状のフィルタ', 'max', False

    def candidates(self, ctx):
        if ctx.dense is None:
            return
        d, acc = ctx.dense
        tot = d['ma'] * E._seg(ctx.Bi, ctx.b0 + d['D'], ctx.b0 + d['D'] + ctx.n) + acc[ctx.a0:ctx.a0 + ctx.n]
        yield {}, np.clip((tot + (1 << (d['q'] - 1))) >> d['q'], E.LO, E.HI)

    def decode(self, dctx, op, n, r, buf, o):
        d = dctx.dense
        acc0 = np.ascontiguousarray(d['ma'] * E._seg(dctx.Bi, op['b'] + d['D'], op['b'] + d['D'] + n))
        E._lib.ar_dense_decode(acc0.ctypes.data, d['ga'].ctypes.data, len(d['ga']), r.ctypes.data,
                               buf.ctypes.data + 8 * o, n, d['q'], E.LO, E.HI)

    def validate(self, op, head):
        if 'dense' not in head:
            raise E.CorruptDiff('dense model without filter')


@register
class InverseSparse(Model):
    id, name, any_source = 5, '遅延の除去', False

    def candidates(self, ctx):
        try:
            res = E.fit_inv_sparse(ctx.Ai, ctx.a0, ctx.n, ctx.Bi, ctx.b0)
        except (np.linalg.LinAlgError, ValueError):
            return
        if res is not None:
            D, ma, lt = res
            yield {'D': D, 'ma1': ma, 'lt': lt}, E.inv_sparse_predict(ctx.Ai, ctx.a0, ctx.n, ctx.Bi, ctx.b0, D, ma, lt)

    def decode(self, dctx, op, n, r, buf, o):
        D = op['D']
        acc0 = np.ascontiguousarray(op['ma1'] * E._seg(dctx.Bi, op['b'] + D, op['b'] + D + n))
        lo = np.ascontiguousarray(np.array([t[0] for t in op['lt']] or [1], np.int64))
        lc = np.ascontiguousarray(np.array([t[1] for t in op['lt']] or [0], np.int64))
        dummy = np.zeros(1, np.int64)
        E._lib.arx_decode_lt(acc0.ctypes.data, dummy.ctypes.data, 0, lo.ctypes.data, lc.ctypes.data,
                             len(lo), r.ctypes.data, buf.ctypes.data + 8 * o, n, E.ARX_Q, E.LO, E.HI)

    def validate(self, op, head):
        if not (0 <= op.get('D', -1) <= 4096) or not isinstance(op.get('ma1'), int):
            raise E.CorruptDiff('bad latency')
        _check_taps(op.get('lt', []), 1, E.LT_DMAX + E.LT_W)

    def describe(self, op):
        big = [(t[0], t[1] / (1 << E.ARX_Q)) for t in op['lt'] if abs(t[1]) > 0.05 * (1 << E.ARX_Q) and t[0] > 64]
        if not big:
            return 'フィルタ（逆算）'
        o, c = max(big, key=lambda z: abs(z[1]))
        return f'エコー・遅延の除去（{o / 48:.0f}ms、係数{c:+.2f}）'


@register
class ForwardSparse(Model):
    id, name, any_source = 6, '遅延の付加', False

    def candidates(self, ctx):
        try:
            taps = E.fit_fwd_sparse(ctx.Ai, ctx.a0, ctx.n, ctx.Bi, ctx.b0)
        except (np.linalg.LinAlgError, ValueError):
            return
        if taps:
            yield {'taps': taps}, E.fwd_sparse_predict(ctx.Bi, ctx.b0, ctx.n, taps)

    def decode(self, dctx, op, n, r, buf, o):
        buf[o:o + n] = E.fwd_sparse_predict(dctx.Bi, op['b'], n, op['taps']) + r

    def validate(self, op, head):
        _check_taps(op.get('taps', []), -(E.LT_DMAX + E.LT_W), E.LT_DMAX + E.LT_W)

    def describe(self, op):
        big = [(t[0], t[1] / (1 << E.ARX_Q)) for t in op['taps'] if abs(t[1]) > 0.05 * (1 << E.ARX_Q) and t[0] > 64]
        if not big:
            return 'フィルタ'
        o, c = max(big, key=lambda z: abs(z[1]))
        return f'エコー・遅延の付加（{o / 48:.0f}ms、係数{c:+.2f}）'
