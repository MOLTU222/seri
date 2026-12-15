//! SRO1 records (B.2–B.3). The ID always covers the decoded, validated object.
mod delta;
pub(crate) mod fdelta;
pub mod flac;
pub(crate) mod poly;
mod residual;

use crate::object::{id, parse, valid_id, validate};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Write},
    path::Path,
};
use zstd::zstd_safe;

const MAX_ZSTD: u64 = 1 << 32;
const MAX_N: i64 = i32::MAX as i64;
const MAX_HEADER: usize = 4 << 20;
const MAX_CHAIN: u8 = 64;

#[derive(Clone, Debug)]
pub struct Object {
    pub kind: String,
    pub data: Vec<u8>,
    pub deps: Vec<String>,
    pub depth: u8,
}

fn fields(obj: &Value, required: &[&str], optional: &[&str]) -> Result<()> {
    let map = obj.as_object().context("expected JSON object")?;
    for key in required {
        ensure!(map.contains_key(*key), "missing field: {key}");
    }
    for key in map.keys() {
        ensure!(
            required.contains(&key.as_str()) || optional.contains(&key.as_str()),
            "unexpected field: {key}"
        );
    }
    Ok(())
}

fn int(v: &Value) -> Result<i64> {
    v.as_i64().context("expected integer")
}

fn number(v: &Value, min: i64, max: i64) -> Result<i64> {
    let n = int(v)?;
    ensure!((min..=max).contains(&n), "value {n} outside {min}..={max}");
    Ok(n)
}

fn array(v: &Value) -> Result<&[Value]> {
    Ok(v.as_array().context("expected array")?)
}

fn identifier(v: &Value) -> Result<&str> {
    v.as_str()
        .filter(|s| valid_id(s))
        .context("invalid object ID")
}

fn decompress(input: &[u8], dict: &[u8], limit: u64) -> Result<Vec<u8>> {
    let limit = limit.min(MAX_ZSTD);
    ensure!(
        input.starts_with(b"\x28\xb5\x2f\xfd")
            && zstd_safe::find_frame_compressed_size(input) == Ok(input.len()),
        "expected exactly one zstd frame"
    );
    ensure!(
        zstd_safe::get_dict_id_from_frame(input).is_none(),
        "unexpected zstd dictionary ID"
    );
    if let Ok(Some(size)) = zstd_safe::get_frame_content_size(input) {
        ensure!(size <= limit, "zstd output too large");
    }
    // A prefix is always raw content, even when it starts with dictionary magic.
    let mut decoder = zstd::stream::read::Decoder::with_ref_prefix(input, dict)?.single_frame();
    decoder.window_log_max(31)?;
    let mut out = Vec::new();
    decoder.take(limit + 1).read_to_end(&mut out)?;
    ensure!((out.len() as u64) <= limit, "zstd output too large");
    Ok(out)
}

fn pcm(kind: u8, bits: u8, n: usize) -> Result<Vec<u8>> {
    ensure!(n as u64 <= MAX_N as u64, "too many samples");
    let mut data = Vec::new();
    data.try_reserve_exact(
        n.checked_mul(if bits == 64 { 8 } else { 4 })
            .and_then(|s| s.checked_add(10))
            .context("PCM too large")?,
    )?;
    data.extend([kind, bits]);
    data.extend((n as u64).to_le_bytes());
    Ok(data)
}

fn f32int(k: i32, s: u8) -> [u8; 4] {
    ((f64::from(k) / f64::from(1u32 << s)) as f32).to_le_bytes()
}

fn keyframe(enc: &str, p: &Value, body: &[u8]) -> Result<Vec<u8>> {
    let n = number(&p["n"], 0, MAX_N)? as usize;
    if enc == "planes" {
        fields(p, &["kind", "bits", "n"], &[])?;
        let (kind, bits) = match p["kind"].as_str() {
            Some("i") => (b'i', number(&p["bits"], 1, 32)? as u8),
            Some("f") if matches!(int(&p["bits"])?, 32 | 64) => (b'f', int(&p["bits"])? as u8),
            _ => bail!("unknown plane kind"),
        };
        let width = if bits == 64 { 8 } else { 4 };
        let bytes = decompress(body, &[], n as u64 * width)?;
        ensure!(
            bytes.len() as u64 == n as u64 * width,
            "planes size mismatch"
        );
        let mut data = pcm(kind, bits, n)?;
        for j in 0..n {
            for i in 0..width as usize {
                data.push(bytes[j + i * n]);
            }
        }
        return Ok(data);
    }
    if enc == "flac" {
        fields(p, &["bits", "n"], &[])?;
        let bits = number(&p["bits"], 1, 24)? as u8;
        let samples = flac::mono(body, n)?;
        let mut data = pcm(b'i', bits, n)?;
        for k in samples {
            data.extend(k.to_le_bytes());
        }
        Ok(data)
    } else {
        fields(p, &["s", "n"], &[])?;
        let s = int(&p["s"])?;
        ensure!(matches!(s, 15 | 23), "invalid f32int scale");
        let samples = flac::mono(body, n)?;
        let mut data = pcm(b'f', 32, n)?;
        for k in samples {
            data.extend(f32int(k, s as u8));
        }
        Ok(data)
    }
}

fn window_ids<'a>(v: &'a Value, ids: &mut HashSet<&'a str>, level: u8) -> Result<()> {
    if let Some(m) = v.get("mix") {
        fields(v, &["mix"], &[])?;
        let pair = array(m)?;
        ensure!(level < MAX_CHAIN && pair.len() == 2, "invalid mix window");
        for child in pair {
            window_ids(child, ids, level + 1)?;
        }
    } else {
        fields(v, &["cat", "off", "len"], &[])?;
        let cat = array(&v["cat"])?;
        ensure!((1..=64).contains(&cat.len()), "invalid cat window");
        for item in cat {
            ids.insert(identifier(item)?);
        }
        number(&v["off"], 0, MAX_N * 64)?;
        number(&v["len"], 0, MAX_N * 64)?;
    }
    Ok(())
}

// Called only after window_ids. Slice each component before copying, so a
// narrow window into a long concatenation never allocates the whole source.
fn window(v: &Value, objects: &HashMap<String, Object>) -> Result<Vec<i32>> {
    if let Some(m) = v.get("mix") {
        let mut left = window(&m[0], objects)?;
        let right = window(&m[1], objects)?;
        left.truncate(right.len());
        for (a, b) in left.iter_mut().zip(right) {
            *a = (*a + b) >> 1;
        }
        return Ok(left);
    }
    let mut off = usize::try_from(int(&v["off"])?)?;
    let mut len = usize::try_from(int(&v["len"])?)?;
    let mut out = Vec::new();
    for item in array(&v["cat"])? {
        let obj = objects
            .get(identifier(item)?)
            .context("missing window operand")?;
        ensure!(
            obj.kind == "pcm" && obj.data[0] == b'i' && obj.data[1] <= 24,
            "window requires integer PCM of at most 24 bits"
        );
        let bytes = &obj.data[10..];
        let n = bytes.len() / 4;
        let skip = n.min(off);
        let count = (n - skip).min(len);
        out.try_reserve(count)?;
        for b in bytes[skip * 4..(skip + count) * 4].as_chunks::<4>().0 {
            out.push(i32::from_le_bytes(*b));
        }
        off -= skip;
        len -= count;
    }
    ensure!(off == 0 && len == 0, "out of bounds window");
    Ok(out)
}

struct Header {
    kind: String,
    enc: String,
    params: Value,
    deps: Vec<String>,
    start: usize,
    diff: Option<Value>,
}

fn header(record: &[u8]) -> Result<Header> {
    ensure!(record.len() as u64 <= u32::MAX as u64, "record too large");
    ensure!(record.starts_with(b"SRO1"), "bad record magic");
    let len = u32::from_le_bytes(record.get(4..8).context("short record")?.try_into()?) as usize;
    ensure!(len <= MAX_HEADER, "record header too long");
    let start = 8 + len;
    let mut h = parse(record.get(8..start).context("short record header")?)?;
    fields(&h, &["type", "enc", "p", "deps"], &[])?;
    let kind = h["type"]
        .as_str()
        .context("missing record type")?
        .to_owned();
    let enc = h["enc"].as_str().context("missing encoding")?.to_owned();
    ensure!(
        !enc.starts_with("x-"),
        "missing local extension: encoding {enc:?}"
    );
    ensure!(
        matches!(
            kind.as_str(),
            "blob" | "tree" | "pcm" | "audio" | "commit" | "tag"
        ),
        "unknown object type {kind}"
    );
    let params = h["p"].take();
    let p = &params;
    let mut expected = HashSet::new();
    match (kind.as_str(), enc.as_str()) {
        (_, "raw") => fields(p, &[], &[])?,
        ("pcm", "flac" | "planes" | "f32int") => {}
        ("blob", "bindelta") => {
            fields(p, &["base"], &[])?;
            expected.insert(identifier(&p["base"])?);
        }
        ("pcm", "fdelta") => {
            fields(p, &["base", "depth", "n"], &[])?;
            number(&p["depth"], 1, 64)?;
            number(&p["n"], 1, MAX_N)?;
            expected.insert(identifier(&p["base"])?);
        }
        ("pcm", "delta") => {
            fields(p, &["base", "hist", "bits", "depth"], &[])?;
            number(&p["depth"], 1, i64::from(MAX_CHAIN))?;
            number(&p["bits"], 1, 24)?;
            window_ids(&p["base"], &mut expected, 0)?;
            if !p["hist"].is_null() {
                window_ids(&p["hist"], &mut expected, 0)?;
            }
        }
        _ => bail!("invalid record type/encoding: {kind}/{enc}"),
    }
    let mut deps = Vec::new();
    for item in array(&h["deps"])? {
        let dep = identifier(item)?;
        ensure!(expected.remove(dep), "unexpected or repeated dependency");
        deps.push(dep.to_owned());
    }
    ensure!(expected.is_empty(), "missing record dependency");
    let diff = if enc == "delta" {
        Some(delta::header(&record[start..])?)
    } else {
        None
    };
    Ok(Header {
        kind,
        enc,
        params,
        deps,
        start,
        diff,
    })
}

pub fn dependencies(record: &[u8]) -> Result<Vec<String>> {
    Ok(header(record)?.deps)
}

fn unpack(header: Header, body: &[u8], objects: &HashMap<String, Object>) -> Result<Object> {
    let Header {
        kind,
        enc,
        params: p,
        deps,
        ..
    } = header;
    let mut depth = 0;
    for dep in &deps {
        depth = depth.max(objects.get(dep).context("missing dependency")?.depth + 1);
    }
    ensure!(depth <= MAX_CHAIN, "dependency chain exceeds 64");
    let data = match enc.as_str() {
        "raw" => decompress(body, &[], MAX_ZSTD)?,
        "bindelta" => {
            let base = objects
                .get(identifier(&p["base"])?)
                .context("missing bindelta base")?;
            ensure!(base.kind == "blob", "bindelta base is not a blob");
            decompress(body, &base.data, MAX_ZSTD)?
        }
        "fdelta" => {
            ensure!(int(&p["depth"])? == depth as i64, "wrong fdelta depth");
            fdelta::decode(
                body,
                objects
                    .get(identifier(&p["base"])?)
                    .context("missing fdelta base")?,
                int(&p["n"])? as usize,
            )?
        }
        "delta" => {
            let base = window(&p["base"], objects)?;
            let hist = if p["hist"].is_null() {
                Vec::new()
            } else {
                window(&p["hist"], objects)?
            };
            let samples = delta::apply(header.diff.context("missing diff")?, body, &base, &hist)?;
            let mut data = pcm(b'i', int(&p["bits"])? as u8, samples.len())?;
            for s in samples {
                data.extend(s.to_le_bytes());
            }
            data
        }
        _ => keyframe(&enc, &p, body)?,
    };
    validate(&kind, &data)?;
    Ok(Object {
        kind,
        data,
        deps,
        depth,
    })
}

fn fetch(dir: &Path, name: &str) -> Result<Vec<u8>> {
    ensure!(valid_id(name), "invalid object ID");
    let path = crate::object::path(dir, name);
    ensure!(
        !path.is_symlink() && !path.parent().is_some_and(Path::is_symlink),
        "symlink in object path"
    );
    fs::read(path).with_context(|| format!("cannot read object {name}"))
}

pub fn decode(dir: &Path, record: &[u8]) -> Result<Object> {
    // Explicit stack keeps a legal 64-link chain independent of thread stack
    // size. A shared operand is decoded and hash-checked once per read.
    let mut stack = vec![(String::new(), Cow::Borrowed(record), header(record)?, 0)];
    let mut objects = HashMap::new();
    while let Some((_, _, h, index)) = stack.last_mut() {
        if let Some(dep) = h.deps.get(*index) {
            *index += 1;
            if objects.contains_key(dep) {
                continue;
            }
            let dep = dep.clone();
            ensure!(
                stack.len() <= usize::from(MAX_CHAIN) && !stack.iter().any(|row| row.0 == dep),
                "cyclic or too deep dependency"
            );
            let bytes = fetch(dir, &dep)?;
            let head = header(&bytes)?;
            stack.push((dep, Cow::Owned(bytes), head, 0));
        } else {
            let (key, bytes, h, _) = stack.pop().context("missing record")?;
            let body = &bytes[h.start..];
            let obj = unpack(h, body, &objects)?;
            if key.is_empty() {
                return Ok(obj);
            }
            ensure!(
                id(&obj.kind, &obj.data) == key,
                "dependency ID mismatch: {key}"
            );
            objects.insert(key, obj);
        }
    }
    bail!("empty record")
}

pub fn read(dir: &Path, name: &str) -> Result<Object> {
    let obj = decode(dir, &fetch(dir, name)?).with_context(|| format!("object {name}"))?;
    ensure!(
        id(&obj.kind, &obj.data) == name,
        "object ID mismatch: {name}"
    );
    Ok(obj)
}

pub fn encode_flac(samples: &[i32]) -> Result<Vec<u8>> {
    flac::encode(48000, 24, &[samples])
}

fn pack(header: Value, body: Vec<u8>) -> Result<Vec<u8>> {
    let header = serde_json::to_vec(&header)?;
    ensure!(header.len() <= MAX_HEADER, "record header too long");
    ensure!(
        8 + header.len() as u64 + body.len() as u64 <= u32::MAX as u64,
        "record too large"
    );
    let mut out = b"SRO1".to_vec();
    out.extend((header.len() as u32).to_le_bytes());
    out.extend(header);
    out.extend(body);
    Ok(out)
}

/// Assemble a COPY-only candidate. The caller compares complete SRO1 records.
pub(crate) fn encode_delta(
    header: Value,
    diff: Value,
    values: &[i32],
    aux: &[i32],
) -> Result<Vec<u8>> {
    let a = if aux.is_empty() {
        Vec::new()
    } else {
        encode_flac(aux)?
    };
    assemble_delta(header, diff, values, a)
}

pub(crate) fn render_source(
    diff: &Value,
    coefficients: &[i32],
    base: &[i32],
    n: usize,
) -> Result<Vec<i32>> {
    delta::render(diff, &encode_flac(coefficients)?, base, n)
}

fn assemble_delta(header: Value, mut diff: Value, values: &[i32], a: Vec<u8>) -> Result<Vec<u8>> {
    let r = residual::encode(&mut diff, values)?;
    let h = zstd::bulk::compress(&serde_json::to_vec(&diff)?, 3)?;
    let mut body = b"SRD1".to_vec();
    for size in [h.len(), r.len(), 0, a.len()] {
        body.extend(u32::try_from(size)?.to_le_bytes());
    }
    body.extend(h);
    body.extend(r);
    body.extend(a);
    pack(header, body)
}

/// Prepare a candidate record. The caller compares its size with a keyframe,
/// enforces the chain limit, and checks the decoded content before saving it.
pub fn encode_bindelta(base_id: &str, base: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        base_id == id("blob", base) && base != data,
        "invalid bindelta base"
    );
    ensure!(data.len() as u64 <= MAX_ZSTD, "object too large");
    let mut encoder = zstd::stream::write::Encoder::with_ref_prefix(Vec::new(), 3, base)?;
    encoder.set_pledged_src_size(Some(data.len() as u64))?;
    encoder.write_all(data)?;
    pack(
        json!({"type":"blob","enc":"bindelta","deps":[base_id],"p":{"base":base_id}}),
        encoder.finish()?,
    )
}

// Test the decoder's exact bytes, not floating-point equality. In particular,
// negative zero and all NaN payloads must take the byte-plane path.
fn as_integers(samples: &[[u8; 4]]) -> Option<(u8, Vec<i32>)> {
    for s in [15, 23] {
        let values: Option<Vec<i32>> = samples
            .iter()
            .map(|&bytes| {
                let x = f32::from_le_bytes(bytes);
                let k = (f64::from(x) * f64::from(1u32 << s)) as i32;
                ((-8_388_608..8_388_608).contains(&k) && f32int(k, s) == bytes).then_some(k)
            })
            .collect();
        if let Some(values) = values {
            return Some((s, values));
        }
    }
    None
}

pub fn encode(kind: &str, data: &[u8]) -> Result<Vec<u8>> {
    validate(kind, data)?;
    let (enc, p, body) = if kind == "pcm" {
        let bits = data[1];
        let words = data[10..].as_chunks::<4>().0;
        let width = if bits == 64 { 8 } else { 4 };
        let n = (data.len() - 10) / width;
        if data[0] == b'i' && bits <= 24 {
            let mut samples = Vec::with_capacity(n);
            for b in words {
                samples.push(i32::from_le_bytes(*b));
            }
            ("flac", json!({"bits":bits,"n":n}), encode_flac(&samples)?)
        } else if data[0] == b'f'
            && bits == 32
            && !words.is_empty()
            && let Some((s, samples)) = as_integers(words)
        {
            ("f32int", json!({"s":s,"n":n}), encode_flac(&samples)?)
        } else {
            ensure!(
                n as u64 * width as u64 <= MAX_ZSTD,
                "PCM too large for planes"
            );
            let mut planes = Vec::with_capacity(n * width);
            for index in 0..width {
                planes.extend(data[10..].chunks_exact(width).map(|b| b[index]));
            }
            (
                "planes",
                json!({"kind":char::from(data[0]),"bits":bits,"n":n}),
                zstd::bulk::compress(&planes, 3)?,
            )
        }
    } else {
        ensure!(data.len() as u64 <= MAX_ZSTD, "object too large");
        ("raw", json!({}), zstd::bulk::compress(data, 3)?)
    };
    pack(json!({"type":kind,"enc":enc,"deps":[],"p":p}), body)
}
