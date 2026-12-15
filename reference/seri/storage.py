"""Storage layer (spec: "保存層"): how an object's content sits on disk.

A record is  b'SRO1' + u32 header length + header + payload, where the header is canonical JSON
    {"type": <object type>, "enc": <encoding>, "deps": [ids the payload needs], "p": {parameters}}

Encodings
  raw       payload = zstd(content)                                      any type
  flac      payload = FLAC stream of the samples            p: bits, n   pcm, integer, bits <= 24
  planes    payload = zstd(byte planes: all 1st bytes, all 2nd bytes ..) p: kind, bits, n   pcm
  f32int    payload = FLAC of k, the samples being float32(k / 2**s)     p: s, n            pcm, float
  delta     payload = seri-diff 1 rebuilding the samples from a window   p: bits, base, hist, depth
  bindelta  payload = zstd with the base blob's content as a raw dictionary   p: base     blob

Windows (delta): {"cat": [pcm ids], "off": int, "len": int} = a slice of the concatenation of those
blocks, or {"mix": [w1, w2]} = floor((w1 + w2) / 2) sample by sample, over the shorter length.
Whatever the encoding, the content is checked against the id after decoding.
"""
import collections
import json
import os
import struct

import numpy as np
import zstandard

from . import engine as E
from . import flt
from .objects import PCM, PCM_HEAD, ObjectError, canonical_json, is_id, object_id

MAGIC = b'SRO1'
MAX_HEADER = 4 << 20
MAX_DEPTH = 64
ZLEVEL = 19


class StorageError(Exception):
    pass


class Corrupt(StorageError):
    pass


class Missing(StorageError):
    pass


def zc(b):
    return zstandard.ZstdCompressor(level=ZLEVEL).compress(b)


def zd(b, limit=1 << 34, dict_data=None):
    """Exactly one zstd frame, nothing after it."""
    try:
        d = zstandard.ZstdDecompressor(dict_data=dict_data).decompressobj()
        out = d.decompress(b)
        if not d.eof or d.unused_data:
            raise Corrupt('zstd: not exactly one complete frame')
        if len(out) > limit:
            raise Corrupt('zstd: too large')
        return out
    except zstandard.ZstdError as e:
        raise Corrupt(f'zstd: {e}')


def planes(x, inverse=False, n=None, w=4):
    """Byte planes of samples w bytes wide: plane[j*n + i] = bytes[w*i + j]."""
    if not inverse:
        return np.ascontiguousarray(np.frombuffer(x, np.uint8).reshape(-1, w).T).tobytes()
    return np.ascontiguousarray(np.frombuffer(x, np.uint8).reshape(w, n).T).tobytes()


def f32int_split(u):
    """float32 bit patterns -> (s, k) with float32(k / 2**s) == every sample exactly, |k| < 2**23; or None."""
    f = u.view(np.float32)
    if not np.all(np.isfinite(f)):
        return None
    for s in (15, 23):
        k = np.rint(f.astype(np.float64) * (1 << s))
        if np.abs(k).max(initial=0) >= 1 << 23:
            continue
        back = (k / (1 << s)).astype(np.float32).view(np.uint32)
        if np.array_equal(back, u):
            return s, k.astype(np.int64)
    return None


def f32int_join(s, k):
    return (np.asarray(k, np.float64) / (1 << s)).astype(np.float32).view(np.uint32)


def _int_diff(srd, win):
    """The integer layer of an fdelta split segment: a complete seri-diff 1 stream, no hist."""
    x = E.decode_diff(win, srd, None)[0]
    return np.asarray(x, np.int64)


class ObjectStore:
    def __init__(self, gitdir, cache_items=64):
        self.root = os.path.join(gitdir, 'objects')
        self.cache = collections.OrderedDict()
        self.cache_items = cache_items

    # ------------------------------------------------------------ files
    def path(self, oid):
        if not is_id(oid):
            raise Corrupt(f'bad object id {oid!r}')
        return os.path.join(self.root, oid[:2], oid[2:])

    def has(self, oid):
        return os.path.exists(self.path(oid))

    def ids(self):
        if not os.path.isdir(self.root):
            return
        for d in sorted(os.listdir(self.root)):
            if len(d) != 2:
                continue
            for f in sorted(os.listdir(os.path.join(self.root, d))):
                if len(f) == 62 and not f.endswith('.tmp'):
                    yield d + f

    def write_record(self, oid, otype, enc, deps, params, payload):
        p = self.path(oid)
        if os.path.exists(p):
            return
        os.makedirs(os.path.dirname(p), exist_ok=True)
        h = canonical_json({'type': otype, 'enc': enc, 'deps': deps, 'p': params})
        tmp = p + '.tmp'
        with open(tmp, 'wb') as f:
            f.write(MAGIC + struct.pack('<I', len(h)) + h + payload)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, p)

    def header(self, oid):
        p = self.path(oid)
        if not os.path.exists(p):
            raise Missing(f'missing object {oid}')
        with open(p, 'rb') as f:
            pre = f.read(8)
            if pre[:4] != MAGIC or len(pre) < 8:
                raise Corrupt(f'{oid}: not an seri record')
            ln = struct.unpack('<I', pre[4:])[0]
            if ln > MAX_HEADER:
                raise Corrupt(f'{oid}: header too large')
            raw = f.read(ln)
        try:
            h = json.loads(raw)
            assert isinstance(h, dict) and isinstance(h.get('deps'), list) and isinstance(h.get('p'), dict)
            assert all(is_id(d) for d in h['deps'])
        except Exception:
            raise Corrupt(f'{oid}: unreadable record header')
        return h, 8 + ln

    def type_of(self, oid):
        return self.header(oid)[0]['type']

    def depth(self, oid):
        h, _ = self.header(oid)
        return h['p'].get('depth', 0) if h['enc'] == 'delta' else 0

    # ------------------------------------------------------------ read
    def read(self, oid, _depth=0):
        """(type, content) with the content checked against the id."""
        if oid in self.cache:
            self.cache.move_to_end(oid)
            return self.cache[oid]
        if _depth > MAX_DEPTH:
            raise Corrupt('reference chain too deep')
        h, off = self.header(oid)
        with open(self.path(oid), 'rb') as f:
            f.seek(off)
            payload = f.read()
        try:
            content = self._decode(h, payload, _depth)
        except (StorageError, ObjectError):
            raise
        except Exception as e:                                   # corrupt FLAC, bad diff, ...
            raise Corrupt(f'{oid}: {type(e).__name__}: {e}')
        if object_id(h['type'], content) != oid:
            raise Corrupt(f'{oid}: contents do not match the id')
        self.cache[oid] = (h['type'], content)
        while len(self.cache) > self.cache_items:
            self.cache.popitem(last=False)
        return h['type'], content

    def pcm(self, oid, _depth=0):
        t, c = self.read(oid, _depth)
        if t != 'pcm':
            raise Corrupt(f'{oid} is not pcm')
        return PCM.parse(c)

    def window(self, spec, _depth=0):
        if not isinstance(spec, dict):
            raise Corrupt('bad window')
        if 'mix' in spec:
            ws = spec['mix']
            if set(spec) != {'mix'} or not isinstance(ws, list) or len(ws) != 2:
                raise Corrupt('bad mix window')
            a, b = self.window(ws[0], _depth), self.window(ws[1], _depth)
            n = min(len(a), len(b))
            return (a[:n] + b[:n]) >> 1
        if set(spec) != {'cat', 'off', 'len'} or not isinstance(spec['cat'], list) or not 1 <= len(spec['cat']) <= 64:
            raise Corrupt('bad window')
        parts = []
        for i in spec['cat']:
            p = self.pcm(i, _depth + 1)
            if p.kind != 'i':
                raise Corrupt('window over float pcm')
            parts.append(p.x)
        x = np.concatenate(parts)
        off, ln = spec['off'], spec['len']
        if not (isinstance(off, int) and isinstance(ln, int) and 0 <= off and 0 <= ln and off + ln <= len(x)):
            raise Corrupt('window out of range')
        return x[off:off + ln]

    def _decode(self, h, payload, depth):
        enc, p, t = h['enc'], h['p'], h['type']
        if enc == 'raw':
            return zd(payload)
        if enc == 'bindelta':
            if t != 'blob' or not is_id(p.get('base')):
                raise Corrupt('bad bindelta')
            if h['deps'] != [p['base']]:
                raise Corrupt('deps do not match the base')
            bt, base = self.read(p['base'], depth + 1)
            if bt != 'blob':
                raise Corrupt('bindelta base is not a blob')
            d = zstandard.ZstdCompressionDict(base, dict_type=zstandard.DICT_TYPE_RAWCONTENT)
            return zd(payload, dict_data=d)
        if t != 'pcm':
            raise Corrupt(f'encoding {enc} is only for pcm')
        n = p.get('n')
        if enc == 'flac':
            x = E.flac_read(payload)
            if len(x) != n or not 1 <= p['bits'] <= 24:
                raise Corrupt('flac length mismatch')
            lim = 1 << (p['bits'] - 1)
            if len(x) and (x.min() < -lim or x.max() >= lim):
                raise Corrupt('flac samples out of range for the bit depth')
            return PCM('i', p['bits'], x).content()
        if enc == 'planes':
            if set(p) != {'kind', 'bits', 'n'} or p['kind'] not in ('i', 'f') or not isinstance(n, int) or n < 0:
                raise Corrupt('bad planes parameters')
            if (p['kind'] == 'i' and p['bits'] not in range(1, 33)) or (p['kind'] == 'f' and p['bits'] not in (32, 64)):
                raise Corrupt('bad planes type')
            w = 8 if p['bits'] == 64 else 4
            body = zd(payload, w * n + 16)
            if len(body) != w * n:
                raise Corrupt('planes length mismatch')
            return struct.pack('<cBQ', p['kind'].encode(), p['bits'], n) + planes(body, True, n, w)
        if enc == 'f32int':
            k = E.flac_read(payload)
            if len(k) != n or p.get('s') not in (15, 23):
                raise Corrupt('bad f32int')
            return PCM('f', 32, f32int_join(p['s'], k)).content()
        if enc == 'delta':
            if not isinstance(p.get('depth'), int) or not 1 <= p['depth'] <= MAX_DEPTH or set(p) != {'bits', 'base', 'hist', 'depth'}:
                raise Corrupt('bad delta parameters')
            if not isinstance(p['bits'], int) or not 1 <= p['bits'] <= 24:
                raise Corrupt('bad delta bits')
            base = self.window(p['base'], depth)
            hist = self.window(p['hist'], depth) if p.get('hist') else None
            used = set(self.deps_of_window(p['base'])) | (set(self.deps_of_window(p['hist'])) if p['hist'] else set())
            if used != set(h['deps']):
                raise Corrupt('deps do not match the windows')
            try:
                x = E.decode_diff(base, payload, hist)[0]
            except E.CorruptDiff as e:
                raise Corrupt(f'diff: {e}')
            lim = 1 << (p['bits'] - 1)
            if len(x) and (x.min() < -lim or x.max() >= lim):
                raise Corrupt('decoded samples out of range for the bit depth')
            return PCM('i', p['bits'], x).content()
        if enc == 'fdelta':
            if set(p) != {'base', 'depth', 'n'} or not is_id(p.get('base')) or not isinstance(n, int) or not 1 <= n < 1 << 31:
                raise Corrupt('bad fdelta parameters')
            if not isinstance(p['depth'], int) or not 1 <= p['depth'] <= MAX_DEPTH:
                raise Corrupt('bad fdelta depth')
            if h['deps'] != [p['base']]:
                raise Corrupt('deps do not match the base')
            b = self.pcm(p['base'], depth + 1)
            if b.kind != 'f' or b.bits != 32 or len(b) != n:
                raise Corrupt('fdelta base is not a float32 block of the same length')
            try:
                x = flt.decode(payload, b.x, lambda srd, win: _int_diff(srd, win))
            except (flt.FDeltaError, E.CorruptDiff) as e:
                raise Corrupt(f'fdelta: {e}')
            return PCM('f', 32, x).content()
        raise Corrupt(f'unknown encoding {enc!r}')

    # ------------------------------------------------------------ write
    def put(self, otype, content, enc='raw', params=None, deps=(), payload=None):
        oid = object_id(otype, content)
        if not self.has(oid):
            self.write_record(oid, otype, enc, list(deps), params or {}, zc(content) if payload is None else payload)
        return oid

    def put_json(self, otype, obj):
        return self.put(otype, canonical_json(obj))

    def put_blob(self, data, base=None):
        """A file's bytes; with base (a blob id), tried as a bindelta against it."""
        oid = object_id('blob', data)
        if self.has(oid):
            return oid
        payload, enc, params, deps = zc(data), 'raw', {}, []
        if base and self.has(base):
            try:
                bt, bc = self.read(base)
                if bt == 'blob' and bc:
                    d = zstandard.ZstdCompressionDict(bc, dict_type=zstandard.DICT_TYPE_RAWCONTENT)
                    alt = zstandard.ZstdCompressor(level=ZLEVEL, dict_data=d).compress(data)
                    if len(alt) < len(payload):
                        payload, enc, params, deps = alt, 'bindelta', {'base': base}, [base]
            except StorageError:
                pass
        self.write_record(oid, 'blob', enc, deps, params, payload)
        return oid

    def keyframe(self, pcm):
        """The best whole (non-delta) encoding: (enc, params, payload)."""
        n = len(pcm)
        if pcm.kind == 'i' and pcm.bits <= 24:
            return 'flac', {'bits': pcm.bits, 'n': n}, E.flac_bytes(pcm.x)
        body = pcm.content()[PCM_HEAD.size:]
        best = ('planes', {'kind': pcm.kind, 'bits': pcm.bits, 'n': n}, zc(planes(body, w=pcm.width)))
        if pcm.kind == 'f' and pcm.bits == 32:
            sk = f32int_split(pcm.x)
            if sk:
                alt = E.flac_bytes(sk[1])
                if len(alt) < len(best[2]):
                    best = ('f32int', {'s': sk[0], 'n': n}, alt)
        return best

    def deps_of_window(self, spec):
        if 'mix' in spec:
            return self.deps_of_window(spec['mix'][0]) + self.deps_of_window(spec['mix'][1])
        return list(spec['cat'])

    def put_pcm(self, pcm, candidates=(), hist=None, budget=None, max_depth=8, fbases=()):
        """Store one block. candidates: [(label, window spec)] to try as delta bases (integer <= 24 bit
        only). hist: (window spec, samples) for the end of the previous block.
        Returns (id, stored bytes or 0 if it already existed, label of what was chosen)."""
        oid = pcm.id
        if self.has(oid):
            return oid, 0, 'same samples (reused)'
        enc, params, payload = self.keyframe(pcm)
        best = ('keyframe', enc, params, [], payload)
        key_len = len(payload)
        if pcm.kind == 'i' and pcm.bits <= 24:
            hspec, hsamp = hist if hist else (None, None)
            for k, (label, spec) in enumerate(candidates):
                deps = self.deps_of_window(spec)
                depth = 1 + max(self.depth(d) for d in deps)
                if depth >= max_depth:
                    continue
                if k > 0 and best[0] != 'keyframe' and len(best[4]) < 0.2 * key_len and 'mix' not in spec:
                    continue
                base = self.window(spec)
                blob, _ = E.encode_diff(pcm.x, base, {}, budget, hist=hsamp)
                if not np.array_equal(E.decode_diff(base, blob, hsamp)[0], pcm.x):
                    continue                                   # never store a diff that does not round-trip
                if len(blob) < len(best[4]):
                    prm = {'bits': pcm.bits, 'base': spec, 'hist': hspec, 'depth': depth}
                    hdeps = self.deps_of_window(hspec) if hspec else []
                    best = (label, 'delta', prm, sorted(set(deps + hdeps)), blob)
        if pcm.kind == 'f' and pcm.bits == 32:
            for label, bid in fbases:                          # float32: fdelta against the same position
                if not self.has(bid) or self.type_of(bid) != 'pcm':
                    continue
                depth = 1 + self.depth(bid)
                if depth >= max_depth:
                    continue
                b = self.pcm(bid)
                if b.kind != 'f' or b.bits != 32 or len(b) != len(pcm) or not len(pcm):
                    continue

                def enc_int(ix, ib):
                    blob, _ = E.encode_diff(ix, ib, {}, budget)
                    return blob if np.array_equal(E.decode_diff(ib, blob, None)[0], ix) else None
                body = flt.encode(pcm.x, b.x, enc_int)
                if body is None or len(body) >= len(best[4]):
                    continue
                try:
                    ok = np.array_equal(flt.decode(body, b.x, _int_diff), pcm.x)
                except (flt.FDeltaError, E.CorruptDiff):
                    ok = False
                if ok:                                         # never store what does not round-trip
                    best = (label, 'fdelta', {'base': bid, 'depth': depth, 'n': len(pcm)}, [bid], body)
        self.write_record(oid, 'pcm', best[1], best[3], best[2], best[4])
        self.cache[oid] = ('pcm', pcm.content())
        return oid, len(best[4]), f'{best[0]} {100 * len(best[4]) / max(key_len, 1):.0f}% of a keyframe'

    def stored_size(self, oid):
        return os.path.getsize(self.path(oid))
