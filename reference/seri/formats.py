"""Format layer: split an exported audio file into
  - the intermediate representation: one integer PCM array per channel, and
  - a format record: everything else needed to give the original file back.

Kinds:
  wav / aiff : 8/16/24/32-bit integer PCM, and 32-bit float WAV. The bytes around the sample data
               (headers, metadata, padding) are kept verbatim, so the file is rebuilt byte for byte.
  flac       : 16/24-bit; samples are kept exactly, the file is re-encoded on checkout (same samples,
               the bytes may differ).
  original   : anything else (MP3, AAC, Opus, 64-bit float ...): not audio for seri; stored as a blob.
"""
import hashlib
import io
import json
import struct

import numpy as np
import soundfile as sf


class FormatError(ValueError):
    pass


def sha256(b):
    return hashlib.sha256(b).hexdigest()


# ----------------------------------------------------------- PCM packing
def _unpack(payload, bits, channels, big_endian, sample='i'):
    width = bits // 8
    if sample == 'f':
        u = np.frombuffer(payload[:len(payload) // (4 * channels) * 4 * channels], '>u4' if big_endian else '<u4')
        return [u[c::channels].astype(np.uint32) for c in range(channels)]
    if bits == 8:                                              # 8-bit WAV is unsigned
        v = np.frombuffer(payload[:len(payload) // channels * channels], np.uint8).astype(np.int64) - 128
        return [v[c::channels].copy() for c in range(channels)]
    n = len(payload) // (width * channels)
    raw = np.frombuffer(payload[:n * width * channels], np.uint8).reshape(n * channels, width).astype(np.int64)
    if big_endian:
        raw = raw[:, ::-1]
    v = np.zeros(n * channels, np.int64)
    for i in range(width):
        v |= raw[:, i] << (8 * i)
    full = 1 << (bits - 1)
    v = np.where(v >= full, v - 2 * full, v)
    return [v[c::channels].copy() for c in range(channels)]


def _pack(chans, bits, big_endian, sample='i'):
    width = bits // 8
    if sample == 'f':
        inter = np.empty(len(chans[0]) * len(chans), np.uint32)
        for c, x in enumerate(chans):
            inter[c::len(chans)] = x
        return inter.astype('>u4' if big_endian else '<u4').tobytes()
    if bits == 8:
        inter = np.empty(len(chans[0]) * len(chans), np.int64)
        for c, x in enumerate(chans):
            inter[c::len(chans)] = x
        return (inter + 128).astype(np.uint8).tobytes()
    n = len(chans[0])
    inter = np.empty(n * len(chans), np.int64)
    for c, x in enumerate(chans):
        inter[c::len(chans)] = x
    u = inter & ((1 << bits) - 1)
    out = np.empty((len(inter), width), np.uint8)
    for i in range(width):
        out[:, i] = (u >> (8 * i)) & 0xFF
    if big_endian:
        out = out[:, ::-1]
    return out.tobytes()


# ------------------------------------------------------------ containers
def _wav_layout(raw, size=None):
    """(sample, bits, channels, rate, payload_start, payload_len) for a PCM / float32 WAV, else None.
    raw may be just the start of the file; size is the full file size."""
    size = size or len(raw)
    if raw[:4] != b'RIFF' or raw[8:12] != b'WAVE':
        return None
    p, fmt, data = 12, None, None
    while p + 8 <= len(raw):
        cid, ln = raw[p:p + 4], struct.unpack('<I', raw[p + 4:p + 8])[0]
        if cid == b'fmt ':
            tag, ch, rate, _, _, bits = struct.unpack('<HHIIHH', raw[p + 8:p + 24])
            if tag == 0xFFFE and ln >= 40:                     # WAVE_FORMAT_EXTENSIBLE: sub-format GUID
                tag = struct.unpack('<H', raw[p + 32:p + 34])[0]
            fmt = (tag, ch, rate, bits)
        elif cid == b'data':
            data = (p + 8, min(ln, size - p - 8))
            break
        p += 8 + ln + (ln % 2)
    if fmt is None or data is None:
        return None
    if fmt[0] == 1 and fmt[3] in (8, 16, 24, 32):
        return 'i', fmt[3], fmt[1], fmt[2], data[0], data[1]
    if fmt[0] == 3 and fmt[3] == 32:
        return 'f', 32, fmt[1], fmt[2], data[0], data[1]
    return None


def _ext80(b):
    exp = ((b[0] & 0x7F) << 8) | b[1]
    mant = int.from_bytes(b[2:10], 'big')
    return mant * 2.0 ** (exp - 16383 - 63)


def _aiff_layout(raw, size=None):
    size = size or len(raw)
    if raw[:4] != b'FORM' or raw[8:12] not in (b'AIFF', b'AIFC'):
        return None
    p, comm, ssnd = 12, None, None
    while p + 8 <= len(raw):
        cid, ln = raw[p:p + 4], struct.unpack('>I', raw[p + 4:p + 8])[0]
        if cid == b'COMM':
            ch, frames, bits = struct.unpack('>hIh', raw[p + 8:p + 16])
            rate = _ext80(raw[p + 16:p + 26])
            comp = raw[p + 26:p + 30] if raw[8:12] == b'AIFC' else b'NONE'
            comm = (ch, frames, bits, rate, comp)
        elif cid == b'SSND':
            off = struct.unpack('>I', raw[p + 8:p + 12])[0]
            ssnd = (p + 16 + off, ln - 8 - off)
            if comm is not None:
                break
        p += 8 + ln + (ln % 2)
    if comm is None or ssnd is None:
        return None
    ch, frames, bits, rate, comp = comm
    if comp == b'NONE' and bits in (16, 24, 32):
        sample = 'i'
    elif comp in (b'fl32', b'FL32') and bits == 32:
        sample = 'f'
    else:
        return None
    return sample, bits, ch, int(round(rate)), ssnd[0], min(ssnd[1], frames * ch * bits // 8, size - ssnd[0])


# ---------------------------------------------------------- streaming I/O
def _file_sha(path):
    h = hashlib.sha256()
    with open(path, 'rb') as f:
        for chunk in iter(lambda: f.read(1 << 22), b''):
            h.update(chunk)
    return h.hexdigest()


class Source:
    """An exported file opened for block-by-block reading; nothing is loaded whole.

    wav / aiff : the sample bytes are memory-mapped
    flac       : read through libsndfile
    original   : the file is kept as bytes; no samples are read"""

    def __init__(self, path, exact_bytes=False):
        """exact_bytes: keep a FLAC's own bytes (it then becomes a plain blob)."""
        import os
        self.path = path
        size = os.path.getsize(path)
        self.meta = {'file_sha256': _file_sha(path), 'file_bytes': size, 'codec': None}
        self.kind = 'original'
        with open(path, 'rb') as f:
            head = f.read(1 << 20)
        for kind, layout in (('wav', _wav_layout), ('aiff', _aiff_layout)):
            lay = layout(head, size)
            if lay is None and len(head) < size and head[:4] in (b'RIFF', b'FORM'):
                lay = layout(open(path, 'rb').read(), size)          # chunk list longer than 1 MiB
            if lay is None:
                continue
            sample, bits, ch, rate, start, length = lay
            if ch == 0 or length < bits // 8 * ch:
                continue
            self.kind, self.sample, self.bits, self.channels, self.rate = kind, sample, bits, ch, rate
            self.start, self.width = start, bits // 8
            self.frames = length // (self.width * ch)
            length = self.frames * self.width * ch
            self.mm = np.memmap(path, np.uint8, 'r')
            self.record = {'kind': kind, 'sample': sample, 'bits': bits, 'channels': ch, 'rate': rate,
                           'prefix': start, 'payload': length}
            self.blob = bytes(self.mm[:start]) + bytes(self.mm[start + length:])
            self.meta.update(codec=f'{kind} {"float" if sample == "f" else "PCM"} {bits} bit', exact='bytes')
            return
        if head[:4] == b'fLaC' and not exact_bytes:
            try:
                info = sf.info(path)
            except Exception:
                info = None
            bits = {'PCM_16': 16, 'PCM_24': 24}.get(info.subtype) if info else None
            if bits and info.frames > 0:
                self.sf = sf.SoundFile(path)
                self.kind, self.bits, self.sample = 'flac', bits, 'i'
                self.channels, self.rate, self.frames = self.sf.channels, self.sf.samplerate, self.sf.frames
                self.record = {'kind': 'flac', 'sample': 'i', 'bits': bits, 'channels': self.channels,
                               'rate': self.rate}
                self.blob = b''
                self.meta.update(codec=f'flac {bits} bit', exact='samples')
                return

    @property
    def has_samples(self):
        return self.kind != 'original'

    def read(self, f0, f1):
        """Frames [f0, f1) as one int64 array per channel."""
        f1 = min(f1, self.frames)
        if f1 <= f0:
            return [np.zeros(0, np.int64) for _ in range(self.channels)]
        if self.kind in ('wav', 'aiff'):
            fb = self.width * self.channels
            raw = bytes(self.mm[self.start + f0 * fb:self.start + f1 * fb])
            return _unpack(raw, self.bits, self.channels, self.kind == 'aiff', self.sample)
        self.sf.seek(f0)
        x = self.sf.read(f1 - f0, dtype='int32', always_2d=True)
        return [(x[:, c].astype(np.int64) >> (32 - self.bits)) for c in range(x.shape[1])]

    def packs_exactly(self, f0, f1, chans):
        """wav/aiff: does packing these samples give back the file's exact bytes?"""
        if self.kind not in ('wav', 'aiff'):
            return True
        fb = self.width * self.channels
        raw = bytes(self.mm[self.start + f0 * fb:self.start + min(f1, self.frames) * fb])
        return _pack(chans, self.bits, self.kind == 'aiff', self.sample) == raw


class Writer:
    """Rebuild an exported file block by block, hashing what is written."""

    def __init__(self, path, record, blob):
        self.record, self.blob, self.kind = record, blob, record['kind']
        self.h = hashlib.sha256()
        if self.kind in ('wav', 'aiff'):
            self.f = open(path, 'wb')
            self._w(blob[:record['prefix']])
        elif self.kind == 'flac':
            self.sfw = sf.SoundFile(path, 'w', record['rate'], record['channels'], f"PCM_{record['bits']}", format='FLAC')
        else:
            raise FormatError(f'unknown format kind {self.kind}')

    def _w(self, b):
        self.f.write(b)
        self.h.update(b)

    def write(self, chans):
        if self.kind in ('wav', 'aiff'):
            self._w(_pack(chans, self.record['bits'], self.kind == 'aiff', self.record['sample']))
        elif self.kind == 'flac':
            self.sfw.write(np.stack(chans, axis=1).astype(np.int32) << (32 - self.record['bits']))

    def close(self):
        if self.kind in ('wav', 'aiff'):
            self._w(self.blob[self.record['prefix']:])
            self.f.close()
        elif self.kind == 'flac':
            self.sfw.close()
        else:
            self.f.close()
        return self.h.hexdigest()
