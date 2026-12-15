//! Audio files (B.6). PCM is deinterleaved in blocks. The sample bits are
//! always moved as integers, including NaNs, infinities and signed zero.
mod envelope;
mod olafit;
mod rsfit;
mod tempo;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;

use crate::{
    codec::{self, flac},
    object,
};

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Wav,
    Aiff,
    Flac,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Sample {
    I,
    F,
}

impl Sample {
    fn marker(self) -> u8 {
        match self {
            Self::I => b'i',
            Self::F => b'f',
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Format {
    kind: Kind,
    sample: Sample,
    bits: u8,
    channels: usize,
    rate: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    prefix: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload: Option<usize>,
}

impl Format {
    fn supported(self) -> bool {
        self.rate > 0
            && (1..=64).contains(&self.channels)
            && match self.kind {
                Kind::Flac => {
                    self.channels <= 8
                        && self.rate < (1 << 20)
                        && self.sample == Sample::I
                        && matches!(self.bits, 16 | 24)
                }
                Kind::Wav | Kind::Aiff => match self.sample {
                    Sample::F => self.bits == 32,
                    Sample::I => {
                        matches!(self.bits, 16 | 24 | 32)
                            || (self.kind == Kind::Wav && self.bits == 8)
                    }
                },
            }
    }

    fn width(self) -> usize {
        usize::from(self.bits) / 8
    }
    fn stride(self) -> usize {
        self.width() * self.channels
    }

    fn same_samples(self, other: Self) -> bool {
        self.sample == other.sample
            && self.bits == other.bits
            && self.channels == other.channels
            && self.rate == other.rate
    }

    // Sign-extend a whole number of bytes. Float words go through unchanged.
    fn unpack(self, bytes: &[u8]) -> [u8; 4] {
        let width = self.width();
        if width == 1 {
            return (i32::from(bytes[0]) - 128).to_le_bytes();
        }
        let mut word = [0; 4];
        let value = if self.kind == Kind::Aiff {
            word[..width].copy_from_slice(bytes);
            i32::from_be_bytes(word)
        } else {
            word[4 - width..].copy_from_slice(bytes);
            i32::from_le_bytes(word)
        };
        (value >> (8 * (4 - width))).to_le_bytes()
    }

    fn pack(self, pcm: &[u8], output: &mut Vec<u8>) {
        let bytes = &pcm[..self.width()];
        if self.bits == 8 {
            output.push(bytes[0] ^ 128);
        } else if self.kind == Kind::Aiff {
            output.extend(bytes.iter().rev());
        } else {
            output.extend_from_slice(bytes);
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File<'a> {
    sha256: &'a str,
    size: usize,
    exact: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Audio<'a> {
    format: Format,
    parts: Option<&'a str>,
    frames: usize,
    block: usize,
    carry: usize,
    restart: usize,
    #[serde(borrow)]
    blocks: Vec<Vec<&'a str>>,
    #[serde(rename = "lens", deserialize_with = "block_offsets")]
    offsets: Vec<usize>,
    #[serde(borrow)]
    file: File<'a>,
}

// B.6 stores lengths. All positions, including the end sentinel, come from
// their prefix sums; the nominal block setting is not a stride.
fn block_offsets<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Vec<usize>, D::Error> {
    use serde::de::Error;
    let lens = Vec::<usize>::deserialize(input)?;
    let mut offsets = Vec::with_capacity(lens.len() + 1);
    let mut pos = 0_usize;
    offsets.push(pos);
    for n in lens {
        if !(1..=i32::MAX as usize).contains(&n) {
            return Err(D::Error::custom("invalid PCM block length"));
        }
        pos = pos
            .checked_add(n)
            .ok_or_else(|| D::Error::custom("audio length overflow"))?;
        offsets.push(pos);
    }
    Ok(offsets)
}

impl<'a> Audio<'a> {
    fn parse(value: &'a Value) -> Result<Self> {
        ensure!(
            value.is_object()
                && value["format"].is_object()
                && value["format"]["kind"].is_string()
                && value["format"]["sample"].is_string()
                && value["file"].is_object()
                && value.get("parts").is_some(),
            "invalid audio object"
        );
        let audio = Self::deserialize(value).context("audio fields")?;
        let fmt = audio.format;
        ensure!(fmt.supported(), "unsupported audio format");
        ensure!(
            audio.block > 0 && audio.restart > 0 && (audio.carry as u64) < 1 << 53,
            "invalid audio block settings"
        );
        ensure!(
            audio.offsets.len() == audio.blocks.len() + 1
                && audio.offsets.last() == Some(&audio.frames),
            "audio lens does not match blocks or frames"
        );
        for row in &audio.blocks {
            ensure!(
                row.len() == fmt.channels && row.iter().all(|id| object::valid_id(id)),
                "invalid PCM row"
            );
        }
        ensure!(object::valid_id(audio.file.sha256), "invalid file SHA-256");
        if fmt.kind == Kind::Flac {
            ensure!(
                audio.parts.is_none()
                    && value["format"].get("prefix").is_none()
                    && value["format"].get("payload").is_none()
                    && audio.file.exact == "samples"
                    && (audio.frames as u64) < 1 << 36,
                "invalid FLAC metadata"
            );
        } else {
            let prefix = fmt.prefix.context("missing prefix")?;
            let payload = fmt.payload.context("missing payload")?;
            ensure!(
                audio.parts.is_some_and(object::valid_id)
                    && audio.file.exact == "bytes"
                    && audio.frames.checked_mul(fmt.stride()) == Some(payload)
                    && prefix
                        .checked_add(payload)
                        .is_some_and(|end| end <= audio.file.size),
                "invalid container metadata"
            );
        }
        Ok(audio)
    }

    /// Load only one block at a time and check cross-object invariants.
    fn visit(
        &self,
        dir: &Path,
        mut consume: impl FnMut(&[codec::Object], usize) -> Result<()>,
    ) -> Result<()> {
        for (row, bounds) in self.blocks.iter().zip(self.offsets.windows(2)) {
            let n = bounds[1] - bounds[0];
            let mut channels = Vec::with_capacity(row.len());
            for id in row {
                let pcm = codec::read(dir, id)?;
                let bytes = &pcm.data;
                ensure!(
                    pcm.kind == "pcm"
                        && bytes.len() >= 10
                        && bytes[0] == self.format.sample.marker()
                        && bytes[1] == self.format.bits
                        && bytes[2..10] == (n as u64).to_le_bytes()
                        && n.checked_mul(4) == Some(bytes.len() - 10),
                    "incompatible PCM {id}"
                );
                channels.push(pcm);
            }
            consume(&channels, n)?;
        }
        Ok(())
    }

    fn planar(&self, dir: &Path) -> Result<Vec<Vec<i32>>> {
        let mut samples = vec![Vec::new(); self.format.channels];
        self.visit(dir, |pcm, n| {
            for (out, channel) in samples.iter_mut().zip(pcm) {
                out.try_reserve(n)?;
                out.extend(object::samples(&channel.data));
            }
            Ok(())
        })?;
        Ok(samples)
    }
}

pub fn validate(audio: &Value) -> Result<()> {
    Audio::parse(audio).map(drop)
}

// RIFF and IFF both use sizes excluding the chunk header and any pad byte.
// Reject duplicate sample ranges, which B.6 cannot represent as a single slice.
fn chunks(data: &[u8], wav: bool) -> Option<(&[u8], usize, usize)> {
    let size = |bytes: &[u8]| {
        let word = bytes.try_into().ok()?;
        Some(if wav {
            u32::from_le_bytes(word)
        } else {
            u32::from_be_bytes(word)
        } as usize)
    };
    let end = 8usize.checked_add(size(data.get(4..8)?)?)?;
    let data = data.get(..end)?;
    let (format_tag, sample_tag) = if wav {
        (b"fmt ", b"data")
    } else {
        (b"COMM", b"SSND")
    };
    let mut format = None;
    let mut samples = None;
    let mut pos = 12;
    while pos < end {
        let header = data.get(pos..)?.get(..8)?;
        pos += 8;
        let len = size(&header[4..])?;
        let chunk = data.get(pos..)?.get(..len)?;
        if &header[..4] == format_tag && format.replace(chunk).is_some() {
            return None;
        }
        if &header[..4] == sample_tag && samples.replace((pos, len)).is_some() {
            return None;
        }
        pos = pos.checked_add(len)?.checked_add(len & 1)?;
    }
    let (offset, length) = samples?;
    Some((format?, offset, length))
}

fn wave(data: &[u8]) -> Option<Format> {
    let (header, prefix, payload) = chunks(data, true)?;
    let field = |at| Some(u16::from_le_bytes(header.get(at..at + 2)?.try_into().ok()?));
    let bits = u8::try_from(field(14)?).ok()?;
    let mut code = field(0)?;
    if code == 0xfffe {
        // WAVE_FORMAT_EXTENSIBLE, with the PCM or IEEE float subtype GUID.
        if field(16)? < 22
            || ![0, u16::from(bits)].contains(&field(18)?)
            || header.get(26..40)? != [0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]
        {
            return None;
        }
        code = field(24)?;
    }
    let format = Format {
        kind: Kind::Wav,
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

fn aiff(data: &[u8], compressed: bool) -> Option<Format> {
    let (header, sound, len) = chunks(data, false)?;
    let sample = if compressed {
        match header.get(18..22)? {
            b"NONE" | b"twos" => Sample::I,
            b"fl32" | b"FL32" => Sample::F,
            _ => return None,
        }
    } else {
        Sample::I
    };
    let mut format = Format {
        kind: Kind::Aiff,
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
    let offset = u32::from_be_bytes(data.get(sound..)?.get(..4)?.try_into().ok()?) as usize;
    let skip = 8usize.checked_add(offset)?;
    let payload = frames.checked_mul(format.stride())?;
    if skip.checked_add(payload)? > len {
        return None;
    }
    format.prefix = Some(sound.checked_add(skip)?);
    format.payload = Some(payload);
    Some(format)
}

fn container(data: &[u8]) -> Option<Format> {
    match (data.get(..4)?, data.get(8..12)?) {
        (b"RIFF", b"WAVE") => wave(data),
        (b"FORM", b"AIFF") => aiff(data, false),
        (b"FORM", b"AIFC") => aiff(data, true),
        _ => None,
    }
}

enum Input<'a> {
    Interleaved(&'a [u8]),
    Flac(Vec<Vec<i32>>),
}

impl Input<'_> {
    fn frames(&self, format: Format) -> usize {
        match self {
            Self::Interleaved(bytes) => bytes.len() / format.stride(),
            Self::Flac(channels) => channels[0].len(),
        }
    }

    fn block(&self, format: Format, channel: usize, start: usize, end: usize) -> Result<Vec<u8>> {
        let n = end - start;
        let mut pcm = Vec::new();
        pcm.try_reserve_exact(
            n.checked_mul(4)
                .and_then(|s| s.checked_add(10))
                .context("block too large")?,
        )?;
        pcm.extend([format.sample.marker(), format.bits]);
        pcm.extend((n as u64).to_le_bytes());
        match self {
            Self::Interleaved(bytes) => {
                let stride = format.stride();
                let offset = channel * format.width();
                for frame in bytes[start * stride..end * stride].chunks_exact(stride) {
                    pcm.extend(format.unpack(&frame[offset..offset + format.width()]));
                }
            }
            Self::Flac(channels) => {
                for sample in &channels[channel][start..end] {
                    pcm.extend(sample.to_le_bytes());
                }
            }
        }
        Ok(pcm)
    }
}

#[derive(Clone, Copy)]
pub struct Settings {
    pub seconds: f64,
    pub carry: f64,
    pub restart: usize,
    pub policy: object::Policy,
}

/// None means the caller should keep the original bytes as a blob.
pub fn import(
    dir: &Path,
    data: &[u8],
    exact_bytes: bool,
    settings: Settings,
    old: Option<&Value>,
) -> Result<Option<String>> {
    let Settings {
        seconds,
        carry,
        restart,
        policy,
    } = settings;
    let (format, input, parts) = if let Some(format) = container(data) {
        let start = format.prefix.context("missing prefix")?;
        let end = start + format.payload.context("missing payload")?;
        let mut parts = data[..start].to_vec();
        parts.extend_from_slice(&data[end..]);
        let id = object::put(dir, "blob", &parts)?;
        (format, Input::Interleaved(&data[start..end]), Some(id))
    } else if !exact_bytes && data.starts_with(b"fLaC") {
        let Ok((rate, bits, channels)) = flac::decode_audio(data) else {
            return Ok(None);
        };
        let format = Format {
            kind: Kind::Flac,
            sample: Sample::I,
            bits,
            channels: channels.len(),
            rate,
            prefix: None,
            payload: None,
        };
        if !format.supported() {
            return Ok(None);
        }
        (format, Input::Flac(channels), None)
    } else {
        return Ok(None);
    };

    let block = (seconds * f64::from(format.rate)).round();
    let carry = (carry * f64::from(format.rate)).round();
    ensure!(
        (1.0..=i32::MAX as f64).contains(&block)
            && (0.0..=9_007_199_254_740_991.0).contains(&carry)
            && restart > 0,
        "invalid audio block settings"
    );
    let block = block as usize;
    let frames = input.frames(format);
    let parent = old.map(Audio::parse).transpose()?.filter(|a| {
        a.format.same_samples(format) && format.sample == Sample::I && format.bits <= 24
    });
    let tracks = match &parent {
        Some(previous) if policy.try_gain && policy.max_depth > 0 => {
            tempo::tracks(dir, previous, frames)?
        }
        _ => Vec::new(),
    };
    let mut blocks = Vec::new();
    let mut lens = Vec::new();
    let mut start = 0;
    while start < frames {
        let n = block.min(frames - start);
        let end = start + n;
        // A single-PCM COPY with b = 0 needs the same starting frame.
        let aligned = parent.as_ref().and_then(|a| {
            let index = a.offsets.binary_search(&start).ok()?;
            a.blocks.get(index)
        });
        let mut row = Vec::with_capacity(format.channels);
        for ch in 0..format.channels {
            let pcm = input.block(format, ch, start, end)?;
            let base = aligned.map(|ids| ids[ch]);
            row.push(object::store_with_candidate(
                dir,
                "pcm",
                &pcm,
                base,
                policy,
                |full_size| match tracks.get(ch) {
                    Some(track) => {
                        track.candidate(&pcm, start, frames, policy.max_depth, full_size)
                    }
                    None => Ok(None),
                },
            )?);
        }
        blocks.push(row);
        lens.push(n);
        start = end;
    }

    let exact = if format.kind == Kind::Flac {
        "samples"
    } else {
        "bytes"
    };
    let audio = json!({"format":format, "parts":parts, "frames":frames, "block":block,
                        "carry":carry as usize, "restart":restart, "blocks":blocks, "lens":lens,
                        "file":{"sha256":object::sha256(data), "size":data.len(), "exact":exact}});
    Ok(Some(object::put(
        dir,
        "audio",
        &serde_json::to_vec(&audio)?,
    )?))
}

/// Reassemble the container from authenticated PCM records and check the
/// result before exposing it to the working tree.
pub fn restore(dir: &Path, audio: &Value) -> Result<Vec<u8>> {
    let audio = Audio::parse(audio)?;
    let fmt = audio.format;
    if fmt.kind == Kind::Flac {
        let channels = audio.planar(dir)?;
        let output = flac::encode_audio(fmt.rate, fmt.bits, &channels)?;
        let (rate, bits, check) = flac::decode_audio(&output)?;
        ensure!(
            rate == fmt.rate && bits == fmt.bits && check == channels,
            "FLAC round trip mismatch"
        );
        return Ok(output);
    }
    let parts = codec::read(dir, audio.parts.context("missing audio parts")?)?;
    let mut output = parts.data;
    let prefix = fmt.prefix.context("missing prefix")?;
    ensure!(
        parts.kind == "blob"
            && prefix <= output.len()
            && output
                .len()
                .checked_add(fmt.payload.context("missing payload")?)
                == Some(audio.file.size),
        "invalid audio parts"
    );
    let suffix = output.split_off(prefix);
    audio.visit(dir, |pcm, n| {
        output.try_reserve(n.checked_mul(fmt.stride()).context("block too large")?)?;
        for i in 0..n {
            let offset = 10 + 4 * i;
            for channel in pcm {
                fmt.pack(&channel.data[offset..offset + 4], &mut output);
            }
        }
        Ok(())
    })?;
    output.try_reserve(suffix.len())?;
    output.extend_from_slice(&suffix);
    ensure!(
        object::sha256(&output) == audio.file.sha256 && container(&output) == Some(fmt),
        "audio checksum or format mismatch"
    );
    Ok(output)
}

fn time(frame: usize, rate: u32) -> String {
    let ms = (frame as u128 * 1000) / u128::from(rate);
    format!("{}:{:02}.{:03}", ms / 60000, ms / 1000 % 60, ms % 1000)
}

/// Find the changed span between the common prefix and suffix. Compare actual
/// sample words even when one side uses a different block size or encoding.
pub fn describe(dir: &Path, old: &Value, new: &Value) -> Result<String> {
    let before = Audio::parse(old)?;
    let after = Audio::parse(new)?;
    let details = |a: &Audio<'_>| {
        let f = a.format;
        let kind = if f.sample == Sample::F {
            "float"
        } else {
            "bit"
        };
        format!(
            "{}ch {}Hz {}{} {}",
            f.channels,
            f.rate,
            f.bits,
            kind,
            time(a.frames, f.rate)
        )
    };
    if !before.format.same_samples(after.format) {
        return Ok(format!(
            "format changed {} -> {}",
            details(&before),
            details(&after)
        ));
    }
    let rate = before.format.rate;
    if before.blocks == after.blocks && before.offsets == after.offsets {
        return Ok("no sample changes".to_owned());
    }
    let left = before.planar(dir)?;
    let right = after.planar(dir)?;
    Ok(sample_spans(
        &left,
        &right,
        before.frames,
        after.frames,
        rate,
    ))
}

/// Compare directly with working samples, without writing objects or the index.
pub(crate) fn describe_work(dir: &Path, old: &Value, bytes: &[u8]) -> Result<Option<String>> {
    let before = Audio::parse(old)?;
    let right = if let Some(fmt) = container(bytes) {
        if !before.format.same_samples(fmt) {
            return Ok(Some("format changed".into()));
        }
        let start = fmt.prefix.context("missing audio prefix")?;
        let length = fmt.payload.context("missing audio payload")?;
        let input = Input::Interleaved(&bytes[start..start + length]);
        let mut channels = Vec::new();
        for ch in 0..fmt.channels {
            let data = input.block(fmt, ch, 0, input.frames(fmt))?;
            channels.push(object::samples(&data).collect::<Vec<_>>());
        }
        channels
    } else if bytes.starts_with(b"fLaC") {
        let Ok((rate, bits, channels)) = flac::decode_audio(bytes) else {
            return Ok(None);
        };
        if before.format.rate != rate
            || before.format.bits != bits
            || before.format.channels != channels.len()
            || before.format.sample != Sample::I
        {
            return Ok(Some("format changed".into()));
        }
        channels
    } else {
        return Ok(None);
    };
    let frames = right.first().context("empty audio channels")?.len();
    Ok(Some(sample_spans(
        &before.planar(dir)?,
        &right,
        before.frames,
        frames,
        before.format.rate,
    )))
}

fn sample_spans(
    left: &[Vec<i32>],
    right: &[Vec<i32>],
    old_len: usize,
    new_len: usize,
    rate: u32,
) -> String {
    let common = old_len.min(new_len);
    let same = |i: usize, j: usize| left.iter().zip(right).all(|(a, b)| a[i] == b[j]);
    let start = (0..common).take_while(|&i| same(i, i)).count();
    let tail = (0..common - start)
        .take_while(|&i| same(old_len - 1 - i, new_len - 1 - i))
        .count();
    let end_old = old_len - tail;
    let end_new = new_len - tail;
    let span = |end| format!("{}-{}", time(start, rate), time(end, rate));
    match (end_old == start, end_new == start) {
        (true, true) => "no sample changes".to_owned(),
        (true, false) => format!("added {}", span(end_new)),
        (false, true) => format!("removed {}", span(end_old)),
        (false, false) if end_old == end_new => format!("changed {}", span(end_new)),
        _ => format!("changed {} -> {}", span(end_old), span(end_new)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn save(dir: &Path, bytes: &[u8]) -> Result<Value> {
        let id = import(
            dir,
            bytes,
            false,
            Settings {
                seconds: 0.25,
                carry: 0.125,
                restart: 4,
                policy: object::Policy::default(),
            },
            None,
        )?
        .context("expected audio")?;
        let stored = codec::read(dir, &id)?;
        assert_eq!(stored.kind, "audio");
        object::parse(&stored.data)
    }

    fn wav(code: u16, bits: u16, data: &[u8]) -> Vec<u8> {
        let mut out = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0".to_vec();
        out.extend(code.to_le_bytes());
        out.extend(1_u16.to_le_bytes());
        out.extend(8_u32.to_le_bytes()); // two frames per block
        out.extend(u32::from(bits).to_le_bytes());
        out.extend((bits / 8).to_le_bytes());
        out.extend(bits.to_le_bytes());
        out.extend(b"data");
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(data);
        if data.len() % 2 == 1 {
            out.push(0);
        }
        out.extend(b"JUNK\x04\0\0\0tail");
        let len = (out.len() - 8) as u32;
        out[4..8].copy_from_slice(&len.to_le_bytes());
        out
    }

    #[test]
    fn unsigned_wav_with_suffix_and_short_final_block() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let original = wav(1, 8, &[0, 127, 128, 129, 255]);
        let audio = save(dir, &original)?;
        assert_eq!(audio["block"], 2);
        assert_eq!(audio["lens"], json!([2, 2, 1]));
        assert_eq!(audio["carry"], 1);
        assert_eq!(
            Audio::parse(&audio)?.planar(dir)?,
            [vec![-128, -1, 0, 1, 127]]
        );
        assert_eq!(restore(dir, &audio)?, original);
        let shorter = save(dir, &wav(1, 8, &[0, 127, 129, 255]))?;
        assert_eq!(
            describe(dir, &audio, &shorter)?,
            "removed 0:00.250-0:00.375"
        );
        let empty = save(dir, &wav(1, 8, &[]))?;
        assert_eq!(empty["lens"], json!([]));
        assert_eq!(restore(dir, &empty)?, wav(1, 8, &[]));
        Ok(())
    }

    #[test]
    fn variable_lengths_override_nominal_size_for_restore_and_diff() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let data = [0, 127, 128, 129, 255];
        let original = wav(1, 8, &data);
        let fixed = save(dir, &original)?;
        let mut variable = fixed.clone();
        let fmt = Audio::parse(&fixed)?.format;
        let input = Input::Interleaved(&data);
        let mut blocks = Vec::new();
        for (start, end) in [(0, 1), (1, 4), (4, 5)] {
            blocks.push([object::put(dir, "pcm", &input.block(fmt, 0, start, end)?)?]);
        }
        variable["block"] = json!(64);
        variable["blocks"] = json!(blocks);
        variable["lens"] = json!([1, 3, 1]);
        assert_eq!(Audio::parse(&variable)?.offsets, [0, 1, 4, 5]);
        assert_eq!(restore(dir, &variable)?, original);
        assert_eq!(describe(dir, &fixed, &variable)?, "no sample changes");
        let changed = save(dir, &wav(1, 8, &[0, 127, 128, 130, 255]))?;
        assert_eq!(
            describe(dir, &variable, &changed)?,
            "changed 0:00.375-0:00.500"
        );
        // The shape is valid but the first PCM is only one frame long.
        variable["lens"] = json!([2, 2, 1]);
        validate(&variable)?;
        assert!(restore(dir, &variable).is_err());
        assert!(describe(dir, &variable, &fixed).is_err());
        Ok(())
    }

    #[test]
    fn float_bits_and_big_endian_samples() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let words = [0x80000000_u32, 0x7fc00001, 0x7f800000, 0, 0xffc0ffff];
        let float = wav(
            3,
            32,
            &words
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        let metadata = save(dir, &float)?;
        assert_eq!(restore(dir, &metadata)?, float);
        assert_eq!(
            Audio::parse(&metadata)?.planar(dir)?[0],
            words.map(|v| v as i32)
        );
        let mut file = b"FORM\0\0\0\0AIFFCOMM\0\0\0\x12\0\x02\0\0\0\x02\0\x18".to_vec();
        file.extend([0x40, 0x0e, 0xac, 0x44, 0, 0, 0, 0, 0, 0]); // 44100 Hz
        file.extend(b"SSND\0\0\0\x16\0\0\0\x02\0\0\0\0xy");
        file.extend([0x80, 0, 0, 0x7f, 0xff, 0xff, 0, 0, 1, 0xff, 0xff, 0xff]);
        let len = (file.len() - 8) as u32;
        file[4..8].copy_from_slice(&len.to_be_bytes());
        let metadata = save(dir, &file)?;
        assert_eq!(metadata["format"]["rate"], 44100);
        assert_eq!(
            Audio::parse(&metadata)?.planar(dir)?,
            [vec![-8388608, 1], vec![8388607, -1]]
        );
        assert_eq!(restore(dir, &metadata)?, file);
        Ok(())
    }

    #[test]
    fn flac_samples_or_exact_blob() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        for bits in [16, 24] {
            let samples = vec![vec![-1, 1, 0], vec![12345, 0, -32768]];
            let bytes = flac::encode_audio(48000, bits, &samples)?;
            assert!(
                import(
                    dir,
                    &bytes,
                    true,
                    Settings {
                        seconds: 1.,
                        carry: 0.,
                        restart: 4,
                        policy: object::Policy::default()
                    },
                    None
                )?
                .is_none()
            );
            let audio = save(dir, &bytes)?;
            assert_eq!(audio["parts"], Value::Null);
            assert_eq!(audio["file"]["exact"], "samples");
            let mut alternate = audio.clone();
            alternate["file"]["exact"] = json!(false);
            assert!(restore(dir, &alternate).is_err());
            for invalid in [
                json!(true),
                json!(0),
                json!("false"),
                json!("bytes"),
                Value::Null,
            ] {
                alternate["file"]["exact"] = invalid;
                assert!(validate(&alternate).is_err());
            }
            assert_eq!(
                flac::decode_audio(&restore(dir, &audio)?)?,
                (48000, bits, samples)
            );
        }
        Ok(())
    }

    #[test]
    fn identical_pcm_across_containers() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        for bits in [16_u8, 24, 32] {
            let limit = 1_i64 << (bits - 1);
            let words = vec![(-limit) as i32, -1, 0, 1, (limit - 1) as i32];
            let mut bytes = Vec::new();
            for sample in &words {
                bytes.extend(&sample.to_le_bytes()[..usize::from(bits / 8)]);
            }
            let file = wav(1, bits.into(), &bytes);
            let metadata = save(dir, &file)?;
            assert_eq!(restore(dir, &metadata)?, file);
            assert_eq!(Audio::parse(&metadata)?.planar(dir)?[0], words);
            if bits != 32 {
                let stream = flac::encode_audio(8, bits, &[words])?;
                let encoded = save(dir, &stream)?;
                assert_eq!(metadata["blocks"], encoded["blocks"]);
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_inputs_are_not_restored() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let original = wav(1, 16, &[1, 0, 2, 0, 3, 0]);
        for end in 0..original.len() {
            assert!(container(&original[..end]).is_none());
        }
        assert!(container(&wav(3, 64, &[0; 8])).is_none());
        let audio = save(dir, &original)?;
        for (key, value) in [
            ("/format/rate", json!(0)),
            ("/format/kind", json!({"wav":null})),
            ("/format/sample", json!({"i":null})),
            ("/format/payload", json!(0)),
            ("/block", json!(0)),
            ("/blocks/0", json!([])),
            ("/lens", json!(null)),
            ("/lens", json!([3])),
            ("/lens", json!([1, 1])),
            ("/lens", json!([3, 0])),
            ("/lens", json!([-1, 4])),
            ("/lens", json!([true, 2])),
            ("/lens", json!([2, 1.0])),
            ("/file/exact", json!("samples")),
            ("/file/exact", json!(false)),
            ("/file/exact", json!(true)),
            ("/parts", Value::Null),
            ("/format/channels", json!(65)),
            ("/format/sample", json!("f")),
            ("/carry", json!(-1)),
        ] {
            let mut bad = audio.clone();
            *bad.pointer_mut(key).context("test field missing")? = value;
            assert!(validate(&bad).is_err(), "{key}");
        }
        let mut bad = audio.clone();
        bad.as_object_mut().unwrap().remove("lens");
        assert!(validate(&bad).is_err());
        bad = audio.clone();
        bad["file"]["sha256"] = json!("0".repeat(64));
        assert!(restore(dir, &bad).is_err());
        bad = audio.clone();
        bad["blocks"][1] = audio["blocks"][0].clone();
        assert!(restore(dir, &bad).is_err());
        Ok(())
    }
}
