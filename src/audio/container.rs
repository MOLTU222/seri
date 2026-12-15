use super::*;
fn wave(header: &[u8], kind: Kind, prefix: usize, payload: usize) -> Option<Format> {
    let field = |at| Some(u16::from_le_bytes(header.get(at..at + 2)?.try_into().ok()?));
    let bits = u8::try_from(field(14)?).ok()?;
    let mut code = field(0)?;
    if code == 0xfffe {
        // WAVE_FORMAT_EXTENSIBLE, with the PCM or IEEE float subtype GUID.
        if field(16)? < 22
            || field(18)? > u16::from(bits)
            || header.get(26..40)? != [0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]
        {
            return None;
        }
        code = field(24)?;
    }
    let format = Format {
        kind,
        order: None,
        sample: match code {
            1 => Sample::I,
            3 => Sample::F,
            _ => return None,
        },
        bits,
        channels: field(2)? as usize,
        rate: u32::from_le_bytes(header.get(4..8)?.try_into().ok()?),
        prefix: Some(prefix),
        payload: Some(payload),
    };
    (format.supported()
        && format.stride() == field(12)? as usize
        && payload.is_multiple_of(format.stride()))
    .then_some(format)
}

// AIFF stores an extended-precision, big-endian rate. Only integral Hz fit B.6.
fn aiff_rate(bytes: &[u8]) -> Option<u32> {
    let exponent = u16::from_be_bytes(bytes.get(..2)?.try_into().ok()?).checked_sub(16383)?;
    let mantissa = u64::from_be_bytes(bytes.get(2..10)?.try_into().ok()?);
    if exponent > 31 || mantissa >> 63 != 1 {
        return None;
    }
    let shift = 63 - exponent;
    let rate = mantissa >> shift;
    ((rate << shift) == mantissa).then_some(rate as u32)
}

fn aiff(
    header: &[u8],
    sound: usize,
    len: usize,
    offset: usize,
    compressed: bool,
) -> Option<Format> {
    let mut kind = Kind::Aiff;
    let sample = if compressed {
        match header.get(18..22)? {
            b"sowt" => {
                kind = Kind::AifcLe;
                Sample::I
            }
            b"NONE" | b"twos" | b"in24" | b"in32" => Sample::I,
            b"fl32" | b"FL32" | b"fl64" | b"FL64" => Sample::F,
            _ => return None,
        }
    } else {
        Sample::I
    };
    let mut format = Format {
        kind,
        order: None,
        sample,
        bits: u8::try_from(u16::from_be_bytes(header.get(6..8)?.try_into().ok()?)).ok()?,
        channels: u16::from_be_bytes(header.get(..2)?.try_into().ok()?) as usize,
        rate: aiff_rate(header.get(8..18)?)?,
        prefix: None,
        payload: None,
    };
    if !format.supported() {
        return None;
    }
    let frames = u32::from_be_bytes(header.get(2..6)?.try_into().ok()?) as usize;

    let skip = 8usize.checked_add(offset)?;
    let payload = frames.checked_mul(format.stride())?;
    if skip.checked_add(payload)? > len {
        return None;
    }
    format.prefix = Some(sound.checked_add(skip)?);
    format.payload = Some(payload);
    Some(format)
}

fn caf(h: &[u8], p: usize, n: usize) -> Option<Format> {
    let rate = f64::from_be_bytes(h.get(..8)?.try_into().ok()?);
    let field = |i| Some(u32::from_be_bytes(h.get(i..i + 4)?.try_into().ok()?));
    let flags = field(12)?;
    if h.get(8..12)? != b"lpcm" || flags & !3 != 0 || rate as u32 as f64 != rate {
        return None;
    }
    let f = Format {
        kind: Kind::Caf,
        order: Some(if flags & 2 == 0 { Order::Be } else { Order::Le }),
        bits: field(28)?.try_into().ok()?,
        sample: if flags & 1 == 0 { Sample::I } else { Sample::F },
        rate: rate as u32,
        channels: field(24)? as usize,
        prefix: Some(p + 4),
        payload: Some(n.checked_sub(4)?),
    };
    (f.supported()
        && field(20)? > 0
        && field(20)?.checked_mul(f.stride() as u32)? == field(16)?
        && (n - 4).is_multiple_of(f.stride()))
    .then_some(f)
}
// Only read chunk headers. During restore the same parser sees the two
// authenticated fragments of parts, with a hole for the audio payload.
pub(super) fn scan(
    size: usize,
    mut read: impl FnMut(usize, usize) -> Option<Vec<u8>>,
) -> Option<Format> {
    const GUID: &[u8] = &[243, 172, 211, 17, 140, 209, 0, 192, 79, 142, 219, 138];
    let le = |b: &[u8]| usize::try_from(u64::from_le_bytes(b.try_into().ok()?)).ok();
    let h = read(0, 8)?;
    let kind = match &h[..4] {
        b"RIFF" => Kind::Wav,
        b"RF64" => Kind::Rf64,
        b"BW64" => Kind::Bw64,
        b"FORM" => Kind::Aiff,
        b"riff" => Kind::W64,
        b"caff" if h[4..] == [0, 1, 0, 0] => Kind::Caf,
        _ => return None,
    };
    let big = kind == Kind::Aiff;
    let size32 = |b: &[u8]| {
        let x = b.try_into().ok()?;
        Some(if big {
            u32::from_be_bytes(x)
        } else {
            u32::from_le_bytes(x)
        } as usize)
    };
    let mut compressed = false;
    let mut ds = None;
    let mut table = 0usize;
    let mut used = 0usize;
    let mut sample_count = 0;
    let (mut pos, end, head, pad) = match kind {
        Kind::Caf => (8, size, 12, 1),
        Kind::W64 => {
            let h = read(0, 40)?;
            if h[4..16] != [46, 145, 207, 17, 165, 214, 40, 219, 4, 193, 0, 0]
                || &h[24..28] != b"wave"
                || &h[28..] != GUID
            {
                return None;
            }
            (40, le(&h[16..24])?, 24, 8)
        }
        _ => {
            let tag = read(8, 4)?;
            match (big, tag.as_slice()) {
                (true, b"AIFC") => compressed = true,
                (true, b"AIFF") | (false, b"WAVE") => {}
                _ => return None,
            }
            let len = if matches!(kind, Kind::Rf64 | Kind::Bw64) {
                let d = read(12, 36)?;
                if &d[..4] != b"ds64" || size32(&d[4..8])? < 28 || h[4..] != [255; 4] {
                    return None;
                }
                ds = Some(le(&d[16..24])?);
                sample_count = le(&d[24..32])?;
                table = size32(&d[32..36])?;
                if 28usize.checked_add(table.checked_mul(12)?)? > size32(&d[4..8])? {
                    return None;
                }
                le(&d[8..16])?
            } else {
                size32(&h[4..])?
            };
            (12, len.checked_add(8)?, 8, 2)
        }
    };
    if end > size {
        return None;
    }
    let (ft, dt) = match kind {
        Kind::Caf => (b"desc", b"data"),
        Kind::Aiff => (b"COMM", b"SSND"),
        _ => (b"fmt ", b"data"),
    };
    let mut format = None;
    let mut sound = None;
    while pos < end {
        let h = read(pos, head)?;
        pos = pos.checked_add(head)?;
        let tag = &h[..4];
        let len = match kind {
            Kind::W64 => {
                if (tag == dt || tag == ft) && &h[4..16] != GUID {
                    return None;
                }
                le(&h[16..])?.checked_sub(24)?
            }
            Kind::Caf => {
                let n = i64::from_be_bytes(h[4..].try_into().ok()?);
                if n == -1 && tag == dt {
                    end.checked_sub(pos)?
                } else {
                    usize::try_from(n).ok()?
                }
            }
            _ => {
                let n = size32(&h[4..])?;
                if tag == dt && ds.is_some() {
                    let l = ds?;
                    if n != u32::MAX as usize && n != l {
                        return None;
                    }
                    l
                } else if ds.is_some() && n == u32::MAX as usize {
                    if used == table {
                        return None;
                    }
                    let entry = read(48 + 12 * used, 12)?;
                    used += 1;
                    if &entry[..4] != tag {
                        return None;
                    }
                    le(&entry[4..])?
                } else if ds.is_some() && tag == b"ds64" && pos != 20 {
                    return None;
                } else {
                    n
                }
            }
        };
        let next = pos.checked_add(len)?;
        if next > end {
            return None;
        }
        if tag == ft && format.replace(read(pos, len.min(40))?).is_some() {
            return None;
        }
        if tag == dt && sound.replace((pos, len)).is_some() {
            return None;
        }
        pos = next.checked_next_multiple_of(pad)?;
    }
    if used != table {
        return None;
    }
    let (p, n) = sound?;
    let h = format?;
    match kind {
        Kind::Aiff => aiff(&h, p, n, size32(&read(p, 4)?)?, compressed),
        Kind::Caf => caf(&h, p, n),
        _ => wave(&h, kind, p, n).filter(|f| sample_count == 0 || sample_count == n / f.stride()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn header(n: u64) -> Vec<u8> {
        let mut h = b"RF64\xff\xff\xff\xffWAVEds64".to_vec();
        h.extend(28u32.to_le_bytes());
        h.extend((72 + n * 2).to_le_bytes());
        h.extend((n * 2).to_le_bytes());
        h.extend(n.to_le_bytes());
        h.extend([0; 4]);
        h.extend(b"fmt \x10\0\0\0\x01\0\x01\0");
        h.extend(48000u32.to_le_bytes());
        h.extend(96000u32.to_le_bytes());
        h.extend(b"\x02\0\x10\0data\xff\xff\xff\xff");
        h
    }
    fn check(h: &[u8], size: usize) -> Option<Format> {
        scan(size, |p, n| Some(h.get(p..p + n)?.to_vec()))
    }
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn rf64_boundaries() {
        for frames in [(1u64 << 31) - 1, 1 << 31, (1 << 31) + 1] {
            let h = header(frames);
            let size = 80 + frames as usize * 2;
            assert_eq!(check(&h, size).unwrap().payload, Some(size - 80));
            assert!(check(&h, size - 1).is_none());
            for cut in 0..h.len() {
                assert!(check(&h[..cut], size).is_none())
            }
            let mut bad = h.clone();
            bad[20..28].fill(255);
            assert!(check(&bad, size).is_none());
            bad = h.clone();
            bad[44] = 1;
            assert!(check(&bad, size).is_none());
            bad = h.clone();
            bad[28..36].fill(255);
            assert!(check(&bad, size).is_none());
        }
    }
    #[test]
    fn bw64_extra_chunk() {
        let mut h = header(1);
        h[..4].copy_from_slice(b"BW64");
        h[16] = 40;
        h[20] += 22;
        h[44] = 1;
        h.splice(48..48, *b"JUNK\x02\0\0\0\0\0\0\0JUNK\xff\xff\xff\xffab");
        assert_eq!(check(&h, 104).unwrap().kind, Kind::Bw64);
        h[48] = b'X';
        assert!(check(&h, 104).is_none());
    }
}
