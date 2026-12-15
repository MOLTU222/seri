"""Logical objects and their ids (spec: "オブジェクトとID").

An object is (type, content bytes). Its id is
    sha256(b"<type> <len(content)>\\0" + content)
whatever way it is stored on disk (storage.py).

  blob    content = the file's bytes
  pcm     content = kind (b'i' integer / b'f' float32) + u8 bits + u64 n + n little-endian 4-byte samples
          (integers as two's complement int32, float32 as their IEEE 754 bit patterns)
  audio, tree, commit, tag
          content = canonical JSON (keys sorted, no spaces, UTF-8, integers only, no floats)
"""
import hashlib
import json
import struct

import numpy as np

TYPES = ('blob', 'pcm', 'audio', 'tree', 'commit', 'tag')
JSON_TYPES = ('audio', 'tree', 'commit', 'tag')
PCM_HEAD = struct.Struct('<cBQ')


class ObjectError(ValueError):
    pass


def object_id(otype, content):
    return hashlib.sha256(f'{otype} {len(content)}\0'.encode() + content).hexdigest()


def is_id(s):
    return isinstance(s, str) and len(s) == 64 and all(c in '0123456789abcdef' for c in s)


def canonical_json(obj):
    def check(o):
        if isinstance(o, float):
            raise ObjectError('floats are not allowed in objects')
        if isinstance(o, dict):
            for k, v in o.items():
                if not isinstance(k, str):
                    raise ObjectError('keys must be strings')
                check(v)
        elif isinstance(o, list):
            for v in o:
                check(v)
    check(obj)
    return json.dumps(obj, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode()


def parse_json(content):
    try:
        obj = json.loads(content)
    except ValueError as e:
        raise ObjectError(f'unreadable JSON: {e}')
    if canonical_json(obj) != content:
        raise ObjectError('JSON is not in canonical form')
    return obj


# ---------------------------------------------------------------- pcm
class PCM:
    """One block of one channel. kind 'i': samples are integers that fit `bits` bits (signed).
    kind 'f': samples are IEEE binary bit patterns: bits 32 (uint32, 4 bytes) or 64 (uint64, 8 bytes)."""
    __slots__ = ('kind', 'bits', 'x')

    def __init__(self, kind, bits, x):
        if kind not in ('i', 'f'):
            raise ObjectError(f'bad pcm kind {kind!r}')
        if kind == 'f' and bits not in (32, 64):
            raise ObjectError('float pcm must be 32 or 64 bit')
        if kind == 'i' and not 1 <= bits <= 32:
            raise ObjectError('bits out of range')
        self.kind, self.bits = kind, bits
        self.x = np.asarray(x, np.int64 if kind == 'i' else (np.uint64 if bits == 64 else np.uint32))

    @property
    def width(self):
        return 8 if self.kind == 'f' and self.bits == 64 else 4

    def __len__(self):
        return len(self.x)

    def content(self):
        body = self.x.astype('<i4' if self.kind == 'i' else ('<u8' if self.bits == 64 else '<u4')).tobytes()
        return PCM_HEAD.pack(self.kind.encode(), self.bits, len(self.x)) + body

    @property
    def id(self):
        return object_id('pcm', self.content())

    @staticmethod
    def parse(content):
        if len(content) < PCM_HEAD.size:
            raise ObjectError('pcm too short')
        k, bits, n = PCM_HEAD.unpack_from(content)
        kind = k.decode('ascii', 'replace')
        if kind not in ('i', 'f') or (kind == 'f' and bits not in (32, 64)) or (kind == 'i' and not 1 <= bits <= 32):
            raise ObjectError('unknown pcm type')                      # e.g. a future type: not readable here
        width = 8 if kind == 'f' and bits == 64 else 4
        if len(content) != PCM_HEAD.size + width * n:
            raise ObjectError('pcm length mismatch')
        body = content[PCM_HEAD.size:]
        x = np.frombuffer(body, '<i4').astype(np.int64) if kind == 'i' else np.frombuffer(body, '<u8' if width == 8 else '<u4').copy()
        p = PCM(kind, bits, x)
        if kind == 'i' and n and (x.min() < -(1 << (bits - 1)) or x.max() >= 1 << (bits - 1)):
            raise ObjectError('pcm sample out of range for its bit depth')
        return p


# --------------------------------------------------------- JSON object checks
def check_tree(t):
    if set(t) != {'entries'} or not isinstance(t['entries'], list):
        raise ObjectError('bad tree')
    prev = None
    for e in t['entries']:
        if set(e) != {'name', 'kind', 'id', 'exec'} or e['kind'] not in ('blob', 'audio', 'tree') \
                or not is_id(e['id']) or not isinstance(e['exec'], bool):
            raise ObjectError('bad tree entry')
        check_name(e['name'])
        key = e['name'].encode()
        if prev is not None and key <= prev:
            raise ObjectError('tree entries not sorted or duplicated')
        prev = key


def check_name(name):
    import unicodedata
    if not isinstance(name, str) or not name or name in ('.', '..', '.seri') or '/' in name or '\0' in name \
            or unicodedata.normalize('NFC', name) != name:
        raise ObjectError(f'bad file name {name!r}')


def check_sig(o):
    """Optional signature: {"format": name, "value": text}. Whether it verifies is not part of validity."""
    if 'sig' not in o:
        return
    s = o['sig']
    if (not isinstance(s, dict) or set(s) != {'format', 'value'} or
                          not isinstance(s['format'], str) or not s['format'] or not isinstance(s['value'], str)):
        raise ObjectError('bad signature field')


def check_commit(c):
    need = {'tree', 'parents', 'author', 'committer', 'software', 'message'}
    if set(c) - {'sig'} != need or not is_id(c['tree']) or not all(is_id(p) for p in c['parents']):
        raise ObjectError('bad commit')
    check_sig(c)
    for who in (c['author'], c['committer']):
        if set(who) != {'name', 'email', 'time', 'tz'} or not isinstance(who['time'], int):
            raise ObjectError('bad person in commit')


def check(otype, content):
    """Parse and validate an object's content; returns the parsed value."""
    if otype == 'blob':
        return content
    if otype == 'pcm':
        return PCM.parse(content)
    if otype not in JSON_TYPES:
        raise ObjectError(f'unknown object type {otype!r}')
    obj = parse_json(content)
    if not isinstance(obj, dict):
        raise ObjectError('object is not a JSON object')
    if otype == 'tree':
        check_tree(obj)
    elif otype == 'commit':
        check_commit(obj)
    elif otype == 'audio':
        from .audio import check_audio
        check_audio(obj)
    elif otype == 'tag':
        if set(obj) - {'sig'} != {'object', 'type', 'tag', 'tagger', 'message'} or not is_id(obj['object']):
            raise ObjectError('bad tag')
        check_sig(obj)
    return obj
