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
# Byte order and 8-bit signedness of each kind (spec B.6, the table of format kinds).
LE_KINDS = {'wav', 'rf64', 'bw64', 'w64', 'aifc-le'}
U8_KINDS = {'wav', 'rf64', 'bw64', 'w64'}                     # 8-bit samples are unsigned (+128)
SAMPLE_KINDS = LE_KINDS | {'aiff', 'caf'}


def big_endian(record):
    if record['kind'] == 'caf':
        return record['order'] == 'be'
    return record['kind'] not in LE_KINDS


def _unpack(payload, bits, channels, big_endian, sample='i', u8=False):
    width = bits // 8
    if sample == 'f':
        dt = ('>' if big_endian else '<') + ('u8' if bits == 64 else 'u4')
        u = np.frombuffer(payload[:len(payload) // (width * channels) * width * channels], dt)
        return [u[c::channels].astype(np.uint64 if bits == 64 else np.uint32) for c in range(channels)]
    if bits == 8:
        v = np.frombuffer(payload[:len(payload) // channels * channels], np.uint8).astype(np.int64)
        v = v - 128 if u8 else np.where(v >= 128, v - 256, v)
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


def _pack(chans, bits, big_endian, sample='i', u8=False):
    width = bits // 8
    if sample == 'f':
        dt = np.uint64 if bits == 64 else np.uint32
        inter = np.empty(len(chans[0]) * len(chans), dt)
        for c, x in enumerate(chans):
            inter[c::len(chans)] = x
        return inter.astype(('>' if big_endian else '<') + ('u8' if bits == 64 else 'u4')).tobytes()
    if bits == 8:
        inter = np.empty(len(chans[0]) * len(chans), np.int64)
        for c, x in enumerate(chans):
            inter[c::len(chans)] = x
        return ((inter + 128) if u8 else (inter & 0xFF)).astype(np.uint8).tobytes()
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
# Each layout function returns (kind, sample, bits, channels, rate, payload_start, payload_len, extra)
# or None. Lengths are checked against the real file size; nothing outside the file is trusted.
def _wav_fmt(raw, p, ln):
    """(tag, channels, rate, bits) from a WAVE fmt chunk at p (EXTENSIBLE: the sub-format tag;
    bits is the container width, the valid-bits field stays in the parts)."""
    if ln < 16 or p + 8 + 16 > len(raw):
        return None
    tag, ch, rate, _, align, bits = struct.unpack('<HHIIHH', raw[p + 8:p + 24])
    if tag == 0xFFFE:
        if ln < 40 or p + 8 + 40 > len(raw):
            return None
        valid = struct.unpack('<H', raw[p + 26:p + 28])[0]
        guid = raw[p + 32:p + 48]
        if guid[2:] != b'\x00\x00\x00\x00\x10\x00\x80\x00\x00\xaa\x00\x38\x9b\x71':
            return None
        tag = struct.unpack('<H', guid[:2])[0]
        if valid > bits:
            return None
    if ch == 0 or align != ch * (bits // 8):
        return None
    return tag, ch, rate, bits


def _wav_sample(fmt):
    tag, ch, rate, bits = fmt
    if tag == 1 and bits in (8, 16, 24, 32):
        return 'i', bits
    if tag == 3 and bits in (32, 64):
        return 'f', bits
    return None


def _wav_layout(raw, size=None):
    """RIFF/WAVE, RF64/WAVE and BW64/WAVE."""
    size = size or len(raw)
    magic = raw[:4]
    if raw[8:12] != b'WAVE' or magic not in (b'RIFF', b'RF64', b'BW64'):
        return None
    kind = {b'RIFF': 'wav', b'RF64': 'rf64', b'BW64': 'bw64'}[magic]
    big = {}
    p, fmt, data = 12, None, None
    if kind != 'wav':
        if raw[12:16] != b'ds64' or len(raw) < 48:
            return None
        dl = struct.unpack('<I', raw[16:20])[0]
        if dl < 28:
            return None
        riff_size, data_size, _, tcount = struct.unpack('<QQQI', raw[20:48])
        if riff_size + 8 != size:
            return None
        q = 48
        for _ in range(tcount):
            if q + 12 > 20 + dl:
                return None
            cid, csz = raw[q:q + 4], struct.unpack('<Q', raw[q + 4:q + 12])[0]
            big[cid] = csz
            q += 12
        big[b'data'] = data_size
        p = 20 + dl + (dl % 2)
    elif struct.unpack('<I', raw[4:8])[0] + 8 != size:
        return None
    while p + 8 <= len(raw):
        cid, ln = raw[p:p + 4], struct.unpack('<I', raw[p + 4:p + 8])[0]
        if ln == 0xFFFFFFFF and kind != 'wav':
            if cid not in big:
                return None
            ln = big[cid]
        if cid == b'fmt ':
            fmt = _wav_fmt(raw, p, ln)
        elif cid == b'data':
            if p + 8 + ln > size:
                return None
            data = (p + 8, ln)
            break
        p += 8 + ln + (ln % 2)
    if fmt is None or data is None:
        return None
    sb = _wav_sample(fmt)
    if sb is None:
        return None
    return kind, sb[0], sb[1], fmt[1], fmt[2], data[0], data[1], {}


W64_RIFF = bytes.fromhex('726966662e91cf11a5d628db04c10000')
W64_TAIL = bytes.fromhex('f3acd3118cd100c04f8edb8a')
W64_WAVE, W64_FMT, W64_DATA = b'wave' + W64_TAIL, b'fmt ' + W64_TAIL, b'data' + W64_TAIL


def _w64_layout(raw, size=None):
    """Sony Wave64: 16-byte GUID chunk ids, little-endian 64-bit sizes that include the 24-byte header,
    chunks aligned to 8 bytes."""
    size = size or len(raw)
    if raw[:16] != W64_RIFF or len(raw) < 40 or raw[24:40] != W64_WAVE:
        return None
    if struct.unpack('<Q', raw[16:24])[0] != size:
        return None
    p, fmt, data = 40, None, None
    while p + 24 <= len(raw):
        gid, ln = raw[p:p + 16], struct.unpack('<Q', raw[p + 16:p + 24])[0]
        if ln < 24 or p + ln > size:
            return None
        if gid == W64_FMT:
            body = raw[p + 24:p + ln]
            fmt = _wav_fmt(b'fmt ' + struct.pack('<I', len(body)) + body, 0, len(body))
        elif gid == W64_DATA:
            data = (p + 24, ln - 24)
            break
        p += ln + (-ln % 8)
    if fmt is None or data is None:
        return None
    sb = _wav_sample(fmt)
    if sb is None:
        return None
    return 'w64', sb[0], sb[1], fmt[1], fmt[2], data[0], data[1], {}


def _ext80(b):
    exp = ((b[0] & 0x7F) << 8) | b[1]
    mant = int.from_bytes(b[2:10], 'big')
    return mant * 2.0 ** (exp - 16383 - 63)


def _aiff_layout(raw, size=None):
    size = size or len(raw)
    if raw[:4] != b'FORM' or raw[8:12] not in (b'AIFF', b'AIFC'):
        return None
    if struct.unpack('>I', raw[4:8])[0] + 8 != size:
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
            if ln < 8 + off or p + 8 + ln > size:
                return None
            ssnd = (p + 16 + off, ln - 8 - off)
            if comm is not None:
                break
        p += 8 + ln + (ln % 2)
    if comm is None or ssnd is None:
        return None
    ch, frames, bits, rate, comp = comm
    if rate != int(rate) or ch <= 0:
        return None
    kind = 'aiff'
    if comp in (b'NONE', b'twos') and bits in (8, 16, 24, 32):
        sample = 'i'
    elif comp == b'in24' and bits == 24 or comp == b'in32' and bits == 32:
        sample = 'i'
    elif comp == b'sowt' and bits in (16, 24, 32):
        sample, kind = 'i', 'aifc-le'
    elif comp in (b'fl32', b'FL32') and bits == 32 or comp in (b'fl64', b'FL64') and bits == 64:
        sample = 'f'
    else:
        return None
    length = frames * ch * (bits // 8)
    if length > ssnd[1]:
        return None
    return kind, sample, bits, ch, int(rate), ssnd[0], length, {}


def _caf_layout(raw, size=None):
    """Core Audio Format, linear PCM only: integer rate, fixed width, interleaved, one data chunk."""
    size = size or len(raw)
    if raw[:4] != b'caff' or raw[4:8] != b'\x00\x01\x00\x00':
        return None
    p, desc, data = 8, None, None
    while p + 12 <= len(raw):
        cid, ln = raw[p:p + 4], struct.unpack('>q', raw[p + 4:p + 12])[0]
        if cid == b'desc':
            if ln != 32:
                return None
            rate, fid, flags, bpp, fpp, ch, bits = struct.unpack('>d4sIIIII', raw[p + 12:p + 44])
            desc = (rate, fid, flags, bpp, fpp, ch, bits)
        elif cid == b'data':
            if ln == -1:
                ln = size - (p + 12)                         # only the last chunk may run to the end
            elif ln < 4 or p + 12 + ln > size:
                return None
            data = (p + 12 + 4, ln - 4, p + 12 + ln)
            break
        if ln < 0:
            return None
        p += 12 + ln
    if desc is None or data is None:
        return None
    rate, fid, flags, bpp, fpp, ch, bits = desc
    if fid != b'lpcm' or rate != int(rate) or fpp != 1 or ch == 0 or bits % 8 or bpp != ch * (bits // 8):
        return None
    if flags & ~0x3:                                         # only IsFloat (1) and IsLittleEndian (2)
        return None
    sample = 'f' if flags & 1 else 'i'
    if (sample == 'i' and bits not in (16, 24, 32)) or (sample == 'f' and bits not in (32, 64)):
        return None
    length = data[1] // bpp * bpp
    if data[2] != size and length != data[1]:
        return None
    return 'caf', sample, bits, ch, int(rate), data[0], length, {'order': 'le' if flags & 2 else 'be'}


LAYOUTS = (_wav_layout, _w64_layout, _aiff_layout, _caf_layout)
MAGICS = {b'RIFF': _wav_layout, b'RF64': _wav_layout, b'BW64': _wav_layout, b'FORM': _aiff_layout,
          b'caff': _caf_layout, W64_RIFF[:4]: _w64_layout}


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
        """exact_bytes: keep a FLAC's own bytes (it then becomes a plain blob). The repository passes
        True unless .seriattributes sets the 'samples' attribute for the path."""
        import os
        self.path = path
        size = os.path.getsize(path)
        self.meta = {'file_sha256': _file_sha(path), 'file_bytes': size, 'codec': None}
        self.kind = 'original'
        with open(path, 'rb') as f:
            head = f.read(1 << 20)
        layout = MAGICS.get(head[:4])
        lay = layout(head, size) if layout else None
        if lay is None and layout and len(head) < size:
            lay = layout(open(path, 'rb').read(), size)            # chunk list longer than 1 MiB
        if lay is not None:
            kind, sample, bits, ch, rate, start, length, extra = lay
            if ch >= 1 and length >= bits // 8 * ch:
                self.kind, self.sample, self.bits, self.channels, self.rate = kind, sample, bits, ch, rate
                self.start, self.width = start, bits // 8
                self.frames = length // (self.width * ch)
                length = self.frames * self.width * ch
                self.mm = np.memmap(path, np.uint8, 'r')
                self.record = {'kind': kind, 'sample': sample, 'bits': bits, 'channels': ch, 'rate': rate,
                               'prefix': start, 'payload': length, **extra}
                self.big, self.u8 = big_endian(self.record), kind in U8_KINDS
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
        if self.kind in SAMPLE_KINDS:
            fb = self.width * self.channels
            raw = bytes(self.mm[self.start + f0 * fb:self.start + f1 * fb])
            return _unpack(raw, self.bits, self.channels, self.big, self.sample, self.u8)
        self.sf.seek(f0)
        x = self.sf.read(f1 - f0, dtype='int32', always_2d=True)
        return [(x[:, c].astype(np.int64) >> (32 - self.bits)) for c in range(x.shape[1])]

    def packs_exactly(self, f0, f1, chans):
        """wav/aiff: does packing these samples give back the file's exact bytes?"""
        if self.kind not in SAMPLE_KINDS:
            return True
        fb = self.width * self.channels
        raw = bytes(self.mm[self.start + f0 * fb:self.start + min(f1, self.frames) * fb])
        return _pack(chans, self.bits, self.big, self.sample, self.u8) == raw


class Writer:
    """Rebuild an exported file block by block, hashing what is written."""

    def __init__(self, path, record, blob):
        self.record, self.blob, self.kind = record, blob, record['kind']
        self.h = hashlib.sha256()
        if self.kind in SAMPLE_KINDS:
            self.f = open(path, 'wb')
            self.big, self.u8 = big_endian(record), self.kind in U8_KINDS
            self._w(blob[:record['prefix']])
        elif self.kind == 'flac':
            self.sfw = sf.SoundFile(path, 'w', record['rate'], record['channels'], f"PCM_{record['bits']}", format='FLAC')
        else:
            raise FormatError(f'unknown format kind {self.kind}')

    def _w(self, b):
        self.f.write(b)
        self.h.update(b)

    def write(self, chans):
        if self.kind in SAMPLE_KINDS:
            self._w(_pack(chans, self.record['bits'], self.big, self.record['sample'], self.u8))
        elif self.kind == 'flac':
            self.sfw.write(np.stack(chans, axis=1).astype(np.int32) << (32 - self.record['bits']))

    def close(self):
        if self.kind in SAMPLE_KINDS:
            self._w(self.blob[self.record['prefix']:])
            self.f.close()
        elif self.kind == 'flac':
            self.sfw.close()
        else:
            self.f.close()
        return self.h.hexdigest()
