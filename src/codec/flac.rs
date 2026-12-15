//! FLAC (RFC 9639). Keep unscaled sample values, including non-byte bit depths.
//! The record layer requires mono, while audio files may use up to 8 channels.
use anyhow::{Context, Result, bail, ensure};
use std::io::Read;

const BLOCK: usize = 4096;
const FIXED: [&[i32]; 5] = [&[], &[1], &[2, -1], &[3, -3, 1], &[4, -6, 4, -1]];

fn crc8(bytes: &[u8]) -> u8 {
    let mut c = 0u8;
    for &b in bytes {
        c ^= b;
        for _ in 0..8 {
            c = (c << 1) ^ if c & 0x80 != 0 { 7 } else { 0 };
        }
    }
    c
}

fn crc16(bytes: &[u8]) -> u16 {
    let mut c = 0u16;
    for &b in bytes {
        c ^= (b as u16) << 8;
        for _ in 0..8 {
            c = (c << 1) ^ if c & 0x8000 != 0 { 0x8005 } else { 0 };
        }
    }
    c
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}
impl Reader<'_> {
    fn take(&mut self, n: u32) -> Result<u32> {
        let mut left = n;
        let mut value = 0;
        while left > 0 {
            let byte = *self
                .bytes
                .get(self.at / 8)
                .context("truncated FLAC stream")?;
            let avail = 8 - (self.at % 8) as u32;
            let k = left.min(avail);
            value = (value << k) | ((byte as u32 >> (avail - k)) & ((1 << k) - 1));
            self.at += k as usize;
            left -= k;
        }
        Ok(value)
    }
    fn signed(&mut self, n: u32) -> Result<i32> {
        if n == 0 {
            return Ok(0);
        }
        let shift = 32 - n;
        Ok(((self.take(n)? << shift) as i32) >> shift)
    }
    fn unary(&mut self) -> Result<u32> {
        let mut count = 0;
        loop {
            let byte = *self
                .bytes
                .get(self.at / 8)
                .context("unfinished FLAC unary code")?;
            let skip = self.at % 8;
            let zeros = ((byte << skip).leading_zeros() as usize).min(8 - skip);
            self.at += zeros;
            count += zeros;
            if zeros < 8 - skip {
                self.at += 1;
                return Ok(u32::try_from(count)?);
            }
        }
    }
    fn number(&mut self) -> Result<u64> {
        let b = self.take(8)? as u8;
        let len = b.leading_ones();
        if len == 0 {
            return Ok(b as u64);
        }
        ensure!((2..=7).contains(&len), "invalid FLAC frame number");
        let mut v = u64::from(b & (0x7f >> len));
        for _ in 1..len {
            ensure!(self.take(2)? == 2, "invalid FLAC frame number");
            v = (v << 6) | u64::from(self.take(6)?);
        }
        let min_bits = if len == 2 { 7 } else { 5 * len - 4 };
        ensure!(v >= 1u64 << min_bits, "overlong FLAC number");
        Ok(v)
    }
    fn residual(&mut self, out: &mut [i32], warm: usize) -> Result<()> {
        let kbits = match self.take(2)? {
            0 => 4,
            1 => 5,
            _ => bail!("reserved residual coding method"),
        };
        let partitions = 1usize << self.take(4)?;
        let n = out.len() / partitions;
        ensure!(
            n * partitions == out.len() && n > warm,
            "invalid FLAC partition order"
        );
        for p in 0..partitions {
            let dest = &mut out[(p * n).max(warm)..(p + 1) * n];
            let k = self.take(kbits)?;
            if k == (1 << kbits) - 1 {
                let w = self.take(5)?;
                for v in dest {
                    *v = self.signed(w)?;
                }
            } else {
                for v in dest {
                    let q = self.unary()?;
                    ensure!(q <= u32::MAX >> k, "FLAC residual overflow");
                    let x = (q << k) | self.take(k)?;
                    ensure!(x != u32::MAX, "invalid FLAC residual");
                    *v = ((x >> 1) as i32) ^ -((x & 1) as i32);
                }
            }
        }
        Ok(())
    }
    fn channel(&mut self, n: usize, width: u32) -> Result<Vec<i32>> {
        ensure!(self.take(1)? == 0, "invalid FLAC subframe");
        let ty = self.take(6)?;
        let wasted = if self.take(1)? == 1 {
            self.unary()?
                .checked_add(1)
                .context("invalid wasted bits")?
        } else {
            0
        };
        ensure!(wasted < width, "invalid wasted bits");
        let bits = width - wasted;
        let mut out = vec![0; n];
        match ty {
            0 => out.fill(self.signed(bits)?),
            1 => {
                for v in &mut out {
                    *v = self.signed(bits)?;
                }
            }
            8..=12 | 32..=63 => {
                let order = if ty < 32 { ty - 8 } else { ty - 31 } as usize;
                ensure!(order < n, "invalid FLAC predictor order");
                for v in &mut out[..order] {
                    *v = self.signed(bits)?;
                }
                let mut lpc = [0; 32];
                let (coeffs, shift) = if ty < 32 {
                    (FIXED[order], 0)
                } else {
                    let precision = self.take(4)? + 1;
                    ensure!(precision < 16, "reserved LPC precision");
                    let shift = self.take(5)?;
                    ensure!(shift < 16, "negative LPC shift");
                    for v in &mut lpc[..order] {
                        *v = self.signed(precision)?;
                    }
                    (&lpc[..order], shift)
                };
                self.residual(&mut out, order)?;
                let limit = 1i64 << (bits - 1);
                for i in order..n {
                    // At most 32 products of 15-bit coefficients and 25-bit samples.
                    let pred = coeffs
                        .iter()
                        .zip(out[i - order..i].iter().rev())
                        .map(|(&c, &x)| i64::from(c) * i64::from(x))
                        .sum::<i64>();
                    let x = (pred >> shift) + i64::from(out[i]);
                    ensure!((-limit..limit).contains(&x), "FLAC sample overflow");
                    out[i] = x as i32;
                }
            }
            _ => bail!("invalid FLAC subframe type"),
        }
        for v in &mut out {
            *v <<= wasted;
        }
        Ok(out)
    }
}

pub fn decode_audio(bytes: &[u8]) -> Result<(u32, u8, Vec<Vec<i32>>)> {
    decode_stream(bytes, None)
}

pub(super) fn mono(bytes: &[u8], expected: usize) -> Result<Vec<i32>> {
    if bytes.is_empty() {
        ensure!(expected == 0, "empty FLAC stream");
        return Ok(Vec::new());
    }
    let (_, _, mut channels) = decode_stream(bytes, Some(expected))?;
    channels.pop().context("missing FLAC channel")
}

fn decode_stream(bytes: &[u8], expected: Option<usize>) -> Result<(u32, u8, Vec<Vec<i32>>)> {
    let mut samples = Vec::new();
    let (rate, bits, ch, _) = stream(bytes, expected, |block| {
        if samples.is_empty() {
            samples.resize_with(block.len(), Vec::new)
        }
        for (dst, v) in samples.iter_mut().zip(block) {
            dst.try_reserve(v.len())?;
            dst.extend_from_slice(v)
        }
        Ok(())
    })?;
    samples.resize_with(ch, Vec::new);
    Ok((rate, bits, samples))
}
/// Decode one frame at a time. A frame may straddle any read boundary.
pub(crate) fn stream(
    mut input: impl std::io::Read,
    expected: Option<usize>,
    mut consume: impl FnMut(&[Vec<i32>]) -> Result<()>,
) -> Result<(u32, u8, usize, usize)> {
    let mut bytes = [0; 42];
    input.read_exact(&mut bytes)?;
    ensure!(
        bytes.starts_with(b"fLaC") && bytes[4] & 127 == 0 && bytes[5..8] == [0, 0, 34],
        "invalid STREAMINFO"
    );
    let mut more = bytes[4] & 128 == 0;
    while more {
        let mut meta = [0; 4];
        input.read_exact(&mut meta)?;
        ensure!(
            !matches!(meta[0] & 127, 0 | 127),
            "invalid FLAC metadata block"
        );
        more = meta[0] & 128 == 0;
        let size = u32::from_be_bytes([0, meta[1], meta[2], meta[3]]) as u64;
        ensure!(
            std::io::copy(&mut input.by_ref().take(size), &mut std::io::sink())? == size,
            "short FLAC metadata"
        );
    }
    let min_block = u16::from_be_bytes([bytes[8], bytes[9]]) as usize;
    let max_block = u16::from_be_bytes([bytes[10], bytes[11]]) as usize;
    ensure!(
        min_block >= 16 && min_block <= max_block,
        "invalid FLAC block limits"
    );
    let info = u64::from_be_bytes(bytes[18..26].try_into()?);
    let rate = (info >> 44) as u32;
    let channels = ((info >> 41) & 7) as usize + 1;
    let bits = ((info >> 36) & 31) as u32 + 1;
    let total = info & ((1 << 36) - 1);
    ensure!((4..=24).contains(&bits), "unsupported FLAC bit depth");
    if let Some(count) = expected {
        ensure!(channels == 1, "expected mono FLAC stream");
        ensure!(
            total == 0 || total == count as u64,
            "wrong FLAC sample count"
        );
    }
    let mut seen = 0usize;
    let mut frame_no = 0;
    let mut strategy = None;
    let mut buf = Vec::new();
    let mut start = 0;
    let mut eof = false;
    loop {
        if !eof && buf.len() - start < 65536 {
            buf.drain(..start);
            start = 0;
            let read = input.by_ref().take(131072).read_to_end(&mut buf)?;
            eof = read < 131072;
        }
        if start == buf.len() {
            break;
        }
        let frame = &buf[start..];
        let decode = || -> Result<_> {
            let mut r = Reader {
                bytes: frame,
                at: 0,
            };
            ensure!(
                r.take(15)? == 0x7ffc,
                "invalid FLAC frame sync or trailing data"
            );
            let variable = r.take(1)? == 1;

            let block_code = r.take(4)?;
            let rate_code = r.take(4)?;
            let assignment = r.take(4)?;
            let frame_channels = match assignment {
                0..=7 => assignment as usize + 1,
                8..=10 => 2,
                _ => bail!("invalid FLAC channel assignment"),
            };
            ensure!(
                channels == frame_channels,
                "inconsistent FLAC channel count"
            );
            let width = match r.take(3)? {
                0 => bits,
                1 => 8,
                2 => 12,
                4 => 16,
                5 => 20,
                6 => 24,
                _ => bail!("invalid FLAC bit depth"),
            };
            ensure!(
                bits == width && r.take(1)? == 0,
                "invalid FLAC frame header"
            );
            let number = r.number()?;

            ensure!(
                number == if variable { seen as u64 } else { frame_no },
                "discontinuous FLAC frames"
            );
            let n = match block_code {
                0 => bail!("invalid FLAC block size"),
                1 => 192,
                2..=5 => 576 << (block_code - 2),
                6 => r.take(8)? as usize + 1,
                7 => r.take(16)? as usize + 1,
                _ => 256 << (block_code - 8),
            };
            ensure!(
                n <= max_block && expected.is_none_or(|count| n <= count - seen),
                "oversized FLAC block"
            );
            match rate_code {
                12 => {
                    r.take(8)?;
                }
                13 | 14 => {
                    r.take(16)?;
                }
                15 => bail!("reserved FLAC rate"),
                _ => {}
            }
            let head_crc = crc8(&frame[..r.at / 8]);
            ensure!(head_crc == r.take(8)? as u8, "FLAC header CRC mismatch");
            let mut block = Vec::new();
            for c in 0..channels {
                let side = matches!((assignment, c), (8 | 10, 1) | (9, 0));
                block.push(r.channel(n, bits + u32::from(side))?);
            }
            ensure!(
                r.take((8 - r.at % 8) as u32 % 8)? == 0,
                "nonzero FLAC padding"
            );
            let checksum = crc16(&frame[..r.at / 8]);
            ensure!(checksum == r.take(16)? as u16, "FLAC frame CRC mismatch");
            if assignment >= 8 {
                let limit = 1i32 << (bits - 1);
                for i in 0..n {
                    let (a, b) = (block[0][i], block[1][i]);
                    let (l, r) = match assignment {
                        8 => (a, a - b),
                        9 => (a + b, b),
                        _ => (a + ((b + 1) >> 1), a - (b >> 1)),
                    };
                    ensure!(
                        (-limit..limit).contains(&l) && (-limit..limit).contains(&r),
                        "FLAC stereo overflow"
                    );
                    block[0][i] = l;
                    block[1][i] = r;
                }
            }
            Ok((block, r.at / 8, n, variable))
        };
        let (block, used, n, variable) = match decode() {
            Ok(v) => v,
            Err(err)
                if !eof
                    && frame.len() < (1 << 24)
                    && matches!(
                        err.to_string().as_str(),
                        "truncated FLAC stream" | "unfinished FLAC unary code"
                    ) =>
            {
                let len = frame.len() as u64;
                let read = input.by_ref().take(len).read_to_end(&mut buf)?;
                eof = (read as u64) < len;
                continue;
            }
            Err(err) => return Err(err),
        };
        ensure!(
            *strategy.get_or_insert(variable) == variable,
            "FLAC blocking strategy changed"
        );
        start += used;
        if n < min_block && start == buf.len() && !eof {
            eof = input.by_ref().take(1).read_to_end(&mut buf)? == 0
        }
        ensure!(
            n >= min_block || start == buf.len() && eof,
            "undersized FLAC block"
        );
        seen = seen.checked_add(n).context("too many samples")?;
        ensure!((seen as u64) < 1 << 36, "too many FLAC samples");
        consume(&block)?;
        frame_no += 1;
    }
    let actual = seen;
    ensure!(
        total == 0 || total == actual as u64,
        "FLAC STREAMINFO count mismatch"
    );
    ensure!(
        expected.is_none_or(|n| n == actual),
        "wrong number of FLAC samples"
    );
    Ok((rate, bits as u8, channels, seen))
}

struct Writer<'a> {
    dst: &'a mut Vec<u8>,
    used: u32,
}
impl Writer<'_> {
    fn put(&mut self, value: u32, n: u32) {
        let mut left = n;
        while left > 0 {
            if self.used == 0 {
                self.dst.push(0);
            }
            let k = (8 - self.used).min(left);
            left -= k;
            let last = self.dst.len() - 1;
            self.dst[last] |= (((value >> left) & ((1 << k) - 1)) << (8 - k - self.used)) as u8;
            self.used = (self.used + k) % 8;
        }
    }
    fn channel(&mut self, x: &[i32], bits: u32) {
        if x.iter().all(|v| *v == x[0]) {
            self.put(0, 8);
            self.put(x[0] as u32, bits);
            return;
        }
        // One Rice partition per block. Estimate k from the folded mean,
        // then compare actual sizes against verbatim before committing.
        let mut best = None;
        let mut cost = x.len() as u64 * u64::from(bits);
        for order in 0..x.len().min(3) {
            let mean = residuals(x, order).map(u64::from).sum::<u64>() / (x.len() - order) as u64;
            let k = mean.max(1).ilog2().min(30);
            let kbits = if k < 15 { 4 } else { 5 };
            let size = order as u64 * u64::from(bits)
                + 6
                + u64::from(kbits)
                + residuals(x, order)
                    .map(|v| u64::from((v >> k) + k + 1))
                    .sum::<u64>();
            if size < cost {
                cost = size;
                best = Some((order, k, kbits));
            }
        }
        if let Some((order, k, kbits)) = best {
            self.put((8 + order as u32) << 1, 8);
            for &v in &x[..order] {
                self.put(v as u32, bits);
            }
            self.put(kbits - 4, 2);
            self.put(0, 4);
            self.put(k, kbits);
            for v in residuals(x, order) {
                for _ in 0..v >> k {
                    self.put(0, 1);
                }
                self.put(1, 1);
                self.put(v, k);
            }
        } else {
            self.put(2, 8);
            for &v in x {
                self.put(v as u32, bits);
            }
        }
    }
}
fn residuals(x: &[i32], order: usize) -> impl Iterator<Item = u32> + '_ {
    (order..x.len()).map(move |i| {
        let d = match order {
            0 => x[i],
            1 => x[i] - x[i - 1],
            _ => x[i] - 2 * x[i - 1] + x[i - 2],
        };
        ((d << 1) ^ (d >> 31)) as u32
    })
}

fn write_number(dst: &mut Vec<u8>, num: u32) {
    if num < 128 {
        dst.push(num as u8);
        return;
    }
    let len = (2..=6).find(|&n| num < (1u32 << (5 * n + 1))).unwrap_or(6);
    dst.push((0xffu8 << (8 - len)) | ((num >> (6 * (len - 1))) as u8));
    for j in (0..len - 1).rev() {
        dst.push(128 | (((num >> (6 * j)) & 63) as u8));
    }
}

pub fn encode_audio(rate: u32, bits: u8, channels: &[Vec<i32>]) -> Result<Vec<u8>> {
    let refs: Vec<_> = channels.iter().map(Vec::as_slice).collect();
    encode(rate, bits, &refs)
}

pub(super) fn encode(rate: u32, bits: u8, channels: &[&[i32]]) -> Result<Vec<u8>> {
    ensure!(
        (1..=8).contains(&channels.len())
            && (1..1 << 20).contains(&rate)
            && (4..=24).contains(&bits),
        "invalid FLAC format"
    );
    let n = channels[0].len();
    let limit = 1i32 << (bits - 1);
    ensure!((n as u64) < (1u64 << 36), "too many FLAC frames");
    for x in channels {
        ensure!(
            x.len() == n && x.iter().all(|s| (-limit..limit).contains(s)),
            "invalid FLAC samples"
        );
    }
    let mut bytes = stream_header(rate, bits, channels.len(), n);
    for (frame, start) in (0..n).step_by(BLOCK).enumerate() {
        let end = (start + BLOCK).min(n);
        let slices = channels.iter().map(|x| &x[start..end]).collect::<Vec<_>>();
        bytes.extend(encode_frame(&slices, bits, frame as u32));
    }
    Ok(bytes)
}
pub(crate) fn stream_header(rate: u32, bits: u8, count: usize, n: usize) -> Vec<u8> {
    let mut bytes = b"fLaC\x80\0\0\x22\x10\0\x10\0".to_vec();
    bytes.resize(18, 0);
    let info = (u64::from(rate) << 44)
        | (((count - 1) as u64) << 41)
        | (u64::from(bits - 1) << 36)
        | n as u64;
    bytes.extend(info.to_be_bytes());
    bytes.resize(42, 0); // Optional STREAMINFO MD5 unknown.
    bytes
}
pub(crate) fn encode_frame(channels: &[&[i32]], bits: u8, frame: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    let at = bytes.len();
    bytes.extend([0xff, 0xf8, 0x70, ((channels.len() - 1) as u8) << 4]);
    write_number(&mut bytes, frame);
    bytes.extend(((channels[0].len() - 1) as u16).to_be_bytes());
    bytes.push(crc8(&bytes[at..]));
    let mut writer = Writer {
        dst: &mut bytes,
        used: 0,
    };
    for x in channels {
        writer.channel(x, u32::from(bits));
    }
    bytes.extend(crc16(&bytes[at..]).to_be_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn multichannel_roundtrip() -> Result<()> {
        let signal: Vec<_> = (0..(BLOCK * 130 + 11) as i32)
            .map(|i| (i % 128) * 2 - 120)
            .collect();
        let channels = vec![
            signal.clone(),
            vec![0; signal.len()],
            signal.iter().map(|v| -v).collect(),
        ];
        let bytes = encode_audio(44100, 16, &channels)?;
        ensure!(
            decode_audio(&bytes)? == (44100, 16, channels),
            "FLAC round trip"
        );
        assert!(mono(&bytes, signal.len()).is_err());
        Ok(())
    }
    #[test]
    fn integrity_and_unknown_length() -> Result<()> {
        let mut bytes = encode(48000, 24, &[&[-8_388_608, -2, 0, 8_388_607]])?;
        bytes[25] = 0;
        assert_eq!(mono(&bytes, 4)?.len(), 4);
        bytes[25] = 3;
        assert!(decode_audio(&bytes).is_err());
        bytes[25] = 4;
        for length in 0..bytes.len() {
            assert!(mono(&bytes[..length], 4).is_err());
        }
        bytes.push(0);
        assert!(mono(&bytes, 4).is_err());
        bytes.pop();
        bytes[49] ^= 1;
        assert!(mono(&bytes, 4).is_err());
        bytes[49] ^= 1;
        let end = bytes.len() - 1;
        bytes[end] ^= 1;
        assert!(mono(&bytes, 4).is_err());
        Ok(())
    }
}
