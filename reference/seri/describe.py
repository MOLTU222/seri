"""Readable summaries of what changed in an audio file (for show / diff)."""
from . import engine as E
from . import models as M


def _t(n, rate):
    s = n / rate
    return f'{int(s // 60)}:{s % 60:05.2f}'


def describe_audio(repo, new, old=None):
    """Lines per channel describing audio object `new`, optionally against the previous version `old`."""
    st = repo.store
    from .audio import block_starts
    rate = new['format']['rate']
    nst = block_starts(new)
    oldpos = {}
    if old:
        ost = block_starts(old)
        for j, blk in enumerate(old['blocks']):
            for c, i in enumerate(blk):
                oldpos.setdefault(i, ost[j])
    out = {}
    for c in range(new['format']['channels']):
        items, used = [], []
        for i, ids in enumerate(new['blocks']):
            s0, oid = nst[i], ids[c]
            n = nst[i + 1] - nst[i]
            if oid in oldpos:
                items.append((s0, s0 + n, '前の版と同じ'))
                used.append((oldpos[oid], oldpos[oid] + n, s0))
                continue
            h, off = st.header(oid)
            if h['enc'] != 'delta':
                items.append((s0, s0 + n, '丸ごと保存（参照先なし）'))
                continue
            with open(st.path(oid), 'rb') as f:
                f.seek(off)
                payload = f.read()
            spec = h['p']['base']
            is_mix = 'mix' in spec
            a = s0
            for op in E.read_ops(payload)['ops']:
                if op['t'] == 'ADD':
                    items.append((a, a + op['n'], '新しい音'))
                else:
                    model = M.REGISTRY.get(op['m'])
                    text = model.describe(op) if model else '不明なモデル'
                    if is_mix:
                        text += '（参照先：2本の平均）'
                    items.append((a, a + op['n'], text))
                    if not is_mix and old and spec['cat'][0] in oldpos:
                        b0 = oldpos[spec['cat'][0]] + spec['off'] + op['b']
                        used.append((b0, b0 + op['n'], a))
                a += op['n']
        merged = []
        for s, e, t in items:
            if merged and merged[-1][2] == t and merged[-1][1] == s:
                merged[-1] = (merged[-1][0], e, t)
            else:
                merged.append((s, e, t))
        lines = [f'{_t(s, rate)}-{_t(e, rate)}  {t}' for s, e, t in merged]
        if old and used:
            prev = 0
            for b0, b1, at in sorted(used):
                if b0 - prev > rate // 20:
                    lines.append(f'削除: 前の版の {_t(prev, rate)}-{_t(b0, rate)}（新しい版の {_t(at, rate)} の位置）')
                prev = max(prev, b1)
            if old['frames'] - prev > rate // 20:
                lines.append(f'削除: 前の版の {_t(prev, rate)}-{_t(old["frames"], rate)}（末尾）')
        out[c] = lines
    return out
