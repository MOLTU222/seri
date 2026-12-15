//! Audio files (B.6). PCM is deinterleaved in blocks. The sample bits are
//! always moved as integers, including NaNs, infinities and signed zero.
mod envelope;
mod flac_file;
use flac_file::decode_file;
mod olafit;
mod rsfit;
mod tempo;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::{Cursor, Read, Seek, SeekFrom, Write},
    path::Path,
};

use crate::{
    codec::{self, flac},
    object,
};

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Wav,
    Rf64,
    Bw64,
    W64,
    Caf,
    #[serde(rename = "aifc-le")]
    AifcLe,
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
#[serde(rename_all = "lowercase")]
enum Order {
    Le,
    Be,
}
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Format {
    #[serde(skip_serializing_if = "Option::is_none")]
    order: Option<Order>,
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
                _ => match self.sample {
                    Sample::F => matches!(self.bits, 32 | 64),
                    Sample::I => matches!(self.bits, 8 | 16 | 24 | 32),
                },
            }
    }
    fn word(self) -> usize {
        if self.bits == 64 { 8 } else { 4 }
    }
    fn unsigned(self) -> bool {
        matches!(self.kind, Kind::Wav | Kind::Rf64 | Kind::Bw64 | Kind::W64)
    }
    fn big(self) -> bool {
        self.kind == Kind::Aiff || self.order == Some(Order::Be)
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
        if width == 1 && self.unsigned() {
            return (i32::from(bytes[0]) - 128).to_le_bytes();
        }
        let mut word = [0; 4];
        let value = if self.big() {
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
        if self.bits == 8 && self.unsigned() {
            output.push(bytes[0] ^ 128);
        } else if self.big() {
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
        ensure!(
            (fmt.kind == Kind::Caf) == value["format"].get("order").is_some()
                && (fmt.kind == Kind::Caf) == fmt.order.is_some(),
            "bad byte order"
        );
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
                    && matches!(audio.file.exact.as_str(), Some("bytes" | "samples"))
                    && audio.frames.checked_mul(fmt.stride()) == Some(payload)
                    && prefix
                        .checked_add(payload)
                        .is_some_and(|end| audio.file.exact == "samples" || end <= audio.file.size),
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
            consume(&self.row(dir, row, n)?, n)?;
        }
        Ok(())
    }
    fn row(&self, dir: &Path, row: &[&str], n: usize) -> Result<Vec<codec::Object>> {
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
                    && n.checked_mul(self.format.word()) == Some(bytes.len() - 10),
                "incompatible PCM {id}"
            );
            channels.push(pcm);
        }
        Ok(channels)
    }
    fn read_range(&self, dir: &Path, mut start: usize, n: usize) -> Result<Vec<Vec<u8>>> {
        let w = self.format.word();
        let mut channels = vec![Vec::new(); self.format.channels];
        let end = start + n;
        while start < end {
            let j = self.offsets.partition_point(|&p| p <= start) - 1;
            let stop = end.min(self.offsets[j + 1]);
            let pcm = self.row(dir, &self.blocks[j], self.offsets[j + 1] - self.offsets[j])?;
            let off = 10 + (start - self.offsets[j]) * w;
            for (dst, ch) in channels.iter_mut().zip(pcm) {
                dst.extend(&ch.data[off..off + (stop - start) * w]);
            }
            start = stop;
        }
        Ok(channels)
    }
    #[cfg(test)]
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

mod container;
use container::scan;
#[cfg(test)]
fn container(data: &[u8]) -> Option<Format> {
    scan(data.len(), |p, n| {
        Some(data.get(p..p.checked_add(n)?)?.to_vec())
    })
}
enum Input<'a> {
    Interleaved(&'a [u8]),
}

impl Input<'_> {
    fn block(&self, format: Format, channel: usize, start: usize, end: usize) -> Result<Vec<u8>> {
        let n = end - start;
        let mut pcm = Vec::new();
        pcm.try_reserve_exact(
            n.checked_mul(format.word())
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
                    let b = &frame[offset..offset + format.width()];
                    if format.bits == 64 {
                        if format.big() {
                            pcm.extend(b.iter().rev())
                        } else {
                            pcm.extend(b)
                        }
                    } else {
                        pcm.extend(format.unpack(b));
                    }
                }
            }
        }
        Ok(pcm)
    }
}

#[derive(Clone, Copy)]
pub struct Settings {
    pub budget: f64,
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
    import_stream(
        dir,
        &mut Cursor::new(data),
        data.len(),
        exact_bytes,
        settings,
        old,
    )
}
pub(crate) fn import_path(
    dir: &Path,
    path: &Path,
    exact: bool,
    settings: Settings,
    old: Option<&Value>,
) -> Result<Option<String>> {
    let mut f = std::fs::File::open(path)?;
    let size = f.metadata()?.len();
    ensure!(size < 1 << 53, "file exceeds JSON size limit");
    import_stream(dir, &mut f, usize::try_from(size)?, exact, settings, old)
}
fn detect(f: &mut (impl Read + Seek), size: usize) -> Option<Format> {
    scan(size, |p, n| {
        f.seek(SeekFrom::Start(p as u64)).ok()?;
        let mut b = vec![0; n];
        f.read_exact(&mut b).ok()?;
        Some(b)
    })
}
fn import_stream(
    dir: &Path,
    f: &mut (impl Read + Seek),
    size: usize,
    exact_bytes: bool,
    settings: Settings,
    old: Option<&Value>,
) -> Result<Option<String>> {
    let started = std::time::Instant::now();
    let Settings {
        seconds,
        carry,
        restart,
        policy,
        budget,
    } = settings;
    let mut hash = Sha256::new();
    let mut suffix = vec![];
    let (format, mut flac_input, parts, frames) = if let Some(format) = detect(f, size) {
        let start = format.prefix.context("missing prefix")?;
        let payload = format.payload.context("missing payload")?;
        let end = start + payload;
        ensure!((size - payload) as u64 <= 1 << 32, "audio parts too large");
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size - payload)?;
        bytes.resize(size - payload, 0);
        f.seek(SeekFrom::Start(end as u64))?;
        f.read_exact(&mut bytes[start..])?;
        f.rewind()?;
        f.read_exact(&mut bytes[..start])?;
        hash.update(&bytes[..start]);
        let id = object::put(dir, "blob", &bytes)?;
        suffix = bytes.split_off(start);
        (format, None, Some(id), payload / format.stride())
    } else if !exact_bytes && size >= 4 {
        f.rewind()?;
        let mut magic = [0; 4];
        f.read_exact(&mut magic)?;
        if &magic != b"fLaC" {
            return Ok(None);
        }
        f.rewind()?;
        let Ok((format, decoded, frames)) = decode_file(f) else {
            return Ok(None);
        };
        f.rewind()?;
        std::io::copy(f, &mut hash)?;
        (format, Some(decoded), None, frames)
    } else {
        return Ok(None);
    };

    ensure!(
        budget.is_finite() && budget >= 0. && seconds.is_finite(),
        "invalid audio budget"
    );
    let available =
        || started.elapsed().as_secs_f64() < budget * frames as f64 / f64::from(format.rate);
    let block = (seconds * f64::from(format.rate))
        .round()
        .min(((64 << 20) / (format.word() * format.channels)) as f64);
    let carry = (carry * f64::from(format.rate)).round();
    ensure!(
        (1.0..=i32::MAX as f64).contains(&block)
            && (0.0..=9_007_199_254_740_991.0).contains(&carry)
            && restart > 0,
        "invalid audio block settings"
    );
    let block = block as usize;

    let parent = old.map(Audio::parse).transpose()?.filter(|a| {
        a.format.same_samples(format)
            && (format.bits <= 24 || format.sample == Sample::F && format.bits == 32)
    });
    let tracks = match &parent {
        Some(previous)
            if available()
                && format.sample == Sample::I
                && previous.frames <= (64 << 20) / (4 * format.channels)
                && policy.try_gain
                && policy.max_depth > 0 =>
        {
            tempo::tracks(dir, previous, frames)?
        }
        _ => Vec::new(),
    };
    let mut blocks = Vec::new();
    let mut lens = Vec::new();
    let mut start = 0;
    let mut buffer = Vec::new();
    while start < frames {
        let n = block.min(frames - start);
        let end = start + n;
        // A single-PCM COPY with b = 0 needs the same starting frame.
        let aligned = parent.as_ref().and_then(|a| {
            let index = a.offsets.binary_search(&start).ok()?;
            a.blocks.get(index)
        });
        let mut row = Vec::with_capacity(format.channels);
        buffer.resize(n * format.stride(), 0);
        if let Some(decoded) = flac_input.as_mut() {
            decoded.read_exact(&mut buffer)?;
        } else {
            f.read_exact(&mut buffer)?;
            hash.update(&buffer);
        }
        let input = Input::Interleaved(&buffer);
        for ch in 0..format.channels {
            let pcm = input.block(format, ch, 0, n)?;
            let base = aligned.filter(|_| available()).map(|ids| ids[ch]);
            row.push(object::store_with_candidate(
                dir,
                "pcm",
                &pcm,
                base,
                policy,
                |full_size| match tracks.get(ch) {
                    Some(track) if available() => {
                        track.candidate(&pcm, start, frames, policy.max_depth, full_size)
                    }
                    _ => Ok(None),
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
    hash.update(suffix);
    let audio = json!({"format":format, "parts":parts, "frames":frames, "block":block,
                        "carry":carry as usize, "restart":restart, "blocks":blocks, "lens":lens,
                        "file":{"sha256":hex::encode(hash.finalize()), "size":size, "exact":exact}});
    Ok(Some(object::put(
        dir,
        "audio",
        &serde_json::to_vec(&audio)?,
    )?))
}

/// Reassemble the container from authenticated PCM records and check the
/// result before exposing it to the working tree.
pub fn restore(dir: &Path, audio: &Value) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    restore_to(dir, audio, &mut out)?;
    Ok(out)
}
pub(crate) fn restore_to(dir: &Path, audio: &Value, mut dst: impl Write) -> Result<String> {
    let audio = Audio::parse(audio)?;
    let fmt = audio.format;
    if fmt.kind == Kind::Flac {
        return flac_file::restore(dir, &audio, dst);
    }
    let parts = codec::read(dir, audio.parts.context("missing audio parts")?)?;
    let output = parts.data;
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
    let payload = fmt.payload.context("missing payload")?;
    let parsed = scan(audio.file.size, |p, n| {
        let offset = if p >= prefix + payload {
            p - payload
        } else if p.checked_add(n)? <= prefix {
            p
        } else {
            return None;
        };
        Some(output.get(offset..offset.checked_add(n)?)?.to_vec())
    });
    ensure!(parsed == Some(fmt), "audio format mismatch");
    let mut hash = Sha256::new();
    let mut emit = |b: &[u8]| -> Result<()> {
        hash.update(b);
        dst.write_all(b)?;
        Ok(())
    };
    emit(&output[..prefix])?;
    let mut buf = Vec::new();
    audio.visit(dir, |pcm, n| {
        buf.clear();
        buf.try_reserve(n.checked_mul(fmt.stride()).context("block too large")?)?;
        for i in 0..n {
            let off = 10 + fmt.word() * i;
            for c in pcm {
                fmt.pack(&c.data[off..], &mut buf);
            }
        }
        emit(&buf)
    })?;
    emit(&output[prefix..])?;
    let sum = hex::encode(hash.finalize());
    ensure!(sum == audio.file.sha256, "audio checksum mismatch");
    Ok(sum)
}
fn sample_hash(fmt: Format, frames: usize) -> Sha256 {
    let mut h = Sha256::new();
    h.update(b"samples");
    h.update(fmt.rate.to_le_bytes());
    h.update([fmt.bits, fmt.sample.marker(), fmt.channels as u8]);
    h.update((frames as u64).to_le_bytes());
    h
}
pub(crate) fn content(dir: &Path, value: &Value) -> Result<(usize, String)> {
    let a = Audio::parse(value)?;
    if a.file.exact == "bytes" {
        return Ok((a.file.size, restore_to(dir, value, std::io::sink())?));
    }
    let mut h = sample_hash(a.format, a.frames);
    let w = a.format.word();
    a.visit(dir, |row, n| {
        for j in 0..n {
            for ch in row {
                h.update(&ch.data[10 + w * j..10 + w * (j + 1)])
            }
        }
        Ok(())
    })?;
    Ok((a.frames, format!("samples:{}", hex::encode(h.finalize()))))
}
pub(crate) fn matches_samples(dir: &Path, value: &Value, path: &Path) -> Result<bool> {
    let a = Audio::parse(value)?;
    let mut f = std::fs::File::open(path)?;
    let Ok((fmt, mut data, n)) = decode_file(&mut f) else {
        return Ok(false);
    };
    if !a.format.same_samples(fmt) || a.frames != n {
        return Ok(false);
    }
    let mut buf = Vec::new();
    let mut same = true;
    a.visit(dir, |row, n| {
        buf.resize(n * fmt.stride(), 0);
        data.read_exact(&mut buf)?;
        for (i, c) in row.iter().enumerate() {
            same &= Input::Interleaved(&buf).block(fmt, i, 0, n)? == c.data;
        }
        Ok(())
    })?;
    Ok(same)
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
    if before.blocks == after.blocks && before.offsets == after.offsets {
        return Ok("no sample changes".to_owned());
    }
    spans(dir, &before, after.frames, |p, n| {
        after.read_range(dir, p, n)
    })
}

pub(crate) fn describe_work(dir: &Path, old: &Value, path: &Path) -> Result<Option<String>> {
    let before = Audio::parse(old)?;
    let mut f = std::fs::File::open(path)?;
    let size = usize::try_from(f.metadata()?.len())?;
    let (fmt, frames, offset) = if let Some(fmt) = detect(&mut f, size) {
        (
            fmt,
            fmt.payload.context("missing payload")? / fmt.stride(),
            fmt.prefix.context("missing prefix")?,
        )
    } else {
        f.rewind()?;
        let mut magic = [0; 4];
        if f.read_exact(&mut magic).is_err() || &magic != b"fLaC" {
            return Ok(None);
        }
        let Ok((fmt, decoded, frames)) = decode_file(&mut f) else {
            return Ok(None);
        };
        f = decoded;
        (fmt, frames, 0)
    };
    if !before.format.same_samples(fmt) {
        return Ok(Some("format changed".into()));
    }
    spans(dir, &before, frames, |p, n| {
        f.seek(SeekFrom::Start((offset + p * fmt.stride()) as u64))?;
        let mut data = vec![0; n * fmt.stride()];
        f.read_exact(&mut data)?;
        let input = Input::Interleaved(&data);
        (0..fmt.channels)
            .map(|ch| Ok(input.block(fmt, ch, 0, n)?.split_off(10)))
            .collect()
    })
    .map(Some)
}
fn spans(
    dir: &Path,
    before: &Audio<'_>,
    new_len: usize,
    mut read: impl FnMut(usize, usize) -> Result<Vec<Vec<u8>>>,
) -> Result<String> {
    let old_len = before.frames;
    let rate = before.format.rate;
    let w = before.format.word();
    let common = old_len.min(new_len);
    let mut count = |reverse: bool, limit: usize| -> Result<usize> {
        let mut done = 0;
        while done < limit {
            let n = (limit - done).min((16 << 20) / (w * before.format.channels));
            let pos = |len| if reverse { len - done - n } else { done };
            let left = before.read_range(dir, pos(old_len), n)?;
            let right = read(pos(new_len), n)?;
            if left != right {
                for j in 0..n {
                    let i = if reverse { n - 1 - j } else { j };
                    let range = i * w..(i + 1) * w;
                    if left
                        .iter()
                        .zip(&right)
                        .any(|(a, b)| a[range.clone()] != b[range.clone()])
                    {
                        return Ok(done + j);
                    }
                }
            }
            done += n;
        }
        Ok(done)
    };
    let start = count(false, common)?;
    let tail = count(true, common - start)?;
    let end_old = old_len - tail;
    let end_new = new_len - tail;
    let span = |end| format!("{}-{}", time(start, rate), time(end, rate));
    Ok(match (end_old == start, end_new == start) {
        (true, true) => "no sample changes".to_owned(),
        (true, false) => format!("added {}", span(end_new)),
        (false, true) => format!("removed {}", span(end_old)),
        (false, false) if end_old == end_new => format!("changed {}", span(end_new)),
        _ => format!("changed {} -> {}", span(end_old), span(end_new)),
    })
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
                budget: 3.,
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
                        budget: 3.,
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
        assert!(container(&wav(3, 64, &[0; 8])).is_some());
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
            ("/file/exact", json!("unknown")),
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
