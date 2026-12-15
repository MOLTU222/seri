//! Canonical object contents, hashes and verified loose-object writes.
mod arx;
use crate::{audio, codec};
use anyhow::{Context, Result, bail, ensure};
use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    fmt, fs,
    io::Write,
    path::{Path, PathBuf},
};
use unicode_normalization::is_nfc;

pub fn sha256(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}
pub fn id(kind: &str, data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(format!("{kind} {}\0", data.len()));
    h.update(data);
    hex::encode(h.finalize())
}
pub fn valid_id(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
pub fn path(dir: &Path, key: &str) -> PathBuf {
    if !valid_id(key) {
        return dir.join("objects").join("invalid-id");
    }
    dir.join("objects").join(&key[..2]).join(&key[2..])
}
pub fn atomic(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().context("missing parent directory")?;
    fs::create_dir_all(parent)?;
    // tempfile::persist uses Win32 paths directly. Leave room for the
    // temporary filename, and never resolve the destination leaf itself.
    #[cfg(windows)]
    if path.as_os_str().len() >= 248 && !path.as_os_str().as_encoded_bytes().starts_with(br"\\?\") {
        let parent = parent.canonicalize()?;
        let leaf = path.file_name().context("missing file name")?;
        return atomic_in(&parent, &parent.join(leaf), data);
    }
    atomic_in(parent, path, data)
}

fn atomic_in(parent: &Path, path: &Path, data: &[u8]) -> Result<()> {
    let mut f = tempfile::Builder::new()
        .suffix(".tmp")
        .tempfile_in(parent)?;
    f.write_all(data)?;
    f.as_file().sync_all()?;
    f.persist(path)
        .with_context(|| format!("could not replace {}", path.display()))?;
    Ok(())
}

// Standard Value deserialization silently overwrites duplicate keys. Bound nesting
// explicitly so that all 64 levels of {mix:[...]} can be represented.
#[derive(Clone, Copy)]
struct Json {
    remaining: u8,
    file: bool,
}
impl<'de> DeserializeSeed<'de> for Json {
    type Value = Value;
    fn deserialize<D: Deserializer<'de>>(mut self, d: D) -> Result<Value, D::Error> {
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| D::Error::custom("JSON nested too deeply"))?;
        d.deserialize_any(self)
    }
}
impl<'de> Visitor<'de> for Json {
    type Value = Value;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON with integer numbers")
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Value, M::Error> {
        let mut out = Map::new();
        while let Some(k) = map.next_key::<String>()? {
            if (!self.file && !k.is_ascii()) || out.contains_key(&k) {
                return Err(M::Error::custom("non-ASCII or duplicate key"));
            }
            out.insert(k, map.next_value_seed(self)?);
        }
        Ok(Value::Object(out))
    }
    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Value, S::Error> {
        let mut out = Vec::new();
        while let Some(v) = seq.next_element_seed(self)? {
            out.push(v)
        }
        Ok(Value::Array(out))
    }
    fn visit_bool<E: Error>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }
    fn visit_unit<E: Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_str<E: Error>(self, v: &str) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_i64<E: Error>(self, v: i64) -> Result<Value, E> {
        if !self.file && v.unsigned_abs() > ((1 << 53) - 1) {
            return Err(E::custom("number out of range"));
        }
        Ok(Value::from(v))
    }
    fn visit_u64<E: Error>(self, v: u64) -> Result<Value, E> {
        self.visit_i64(v.try_into().map_err(E::custom)?)
    }
}
fn parse_json(data: &[u8], file: bool) -> Result<Value> {
    let mut d = serde_json::Deserializer::from_slice(data);
    d.disable_recursion_limit();
    let v = Json {
        remaining: 144,
        file,
    }
    .deserialize(&mut d)?;
    d.end()?;
    Ok(v)
}
pub fn parse(data: &[u8]) -> Result<Value> {
    parse_json(data, false)
}
/// Work files have Unicode path keys and nanosecond timestamps (B.7).
pub fn parse_file(data: &[u8]) -> Result<Value> {
    parse_json(data, true)
}
pub(crate) fn string(v: &Value) -> Result<&str> {
    v.as_str().context("expected a string")
}
pub(crate) fn arr(v: &Value) -> Result<&[Value]> {
    v.as_array().map(Vec::as_slice).context("expected an array")
}
fn check_id(v: &Value) -> Result<()> {
    ensure!(valid_id(string(v)?), "invalid object ID");
    Ok(())
}
fn fields(v: &Value, fields: &[&str]) -> Result<()> {
    ensure!(
        v.as_object()
            .is_some_and(|o| o.len() == fields.len() && fields.iter().all(|k| o.contains_key(*k))),
        "unexpected or missing fields"
    );
    Ok(())
}
fn person(v: &Value) -> Result<()> {
    fields(v, &["name", "email", "tz", "time"])?;
    string(&v["name"])?;
    string(&v["email"])?;
    let tz = string(&v["tz"])?.as_bytes();
    ensure!(
        tz.len() == 5
            && matches!(tz[0], b'+' | b'-')
            && tz[1..].iter().all(u8::is_ascii_digit)
            && v["time"].is_i64(),
        "invalid timestamp"
    );
    Ok(())
}
// B.6 checks the envelope only. Trust decisions belong to verify-commit/tag.
fn signed_fields(v: &Value, required: &[&str]) -> Result<()> {
    let Some(sig) = v.get("sig") else {
        return fields(v, required);
    };
    let mut expected = required.to_vec();
    expected.push("sig");
    fields(v, &expected)?;
    fields(sig, &["format", "value"])?;
    ensure!(
        !string(&sig["format"])?.is_empty(),
        "empty signature format"
    );
    string(&sig["value"])?;
    Ok(())
}
pub fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | ".." | ".seri") && !name.contains(['/', '\0']) && is_nfc(name)
}
fn pcm(data: &[u8]) -> Result<()> {
    ensure!(data.len() >= 10, "short pcm");
    let n = u64::from_le_bytes(data[2..10].try_into()?);
    ensure!(
        n <= i32::MAX as u64
            && (data.len() - 10) as u64 == if data[1] == 64 { 8 * n } else { 4 * n },
        "invalid pcm length"
    );
    let bits = data[1];
    match (data[0], bits) {
        (b'f', 32 | 64) | (b'i', 32) => Ok(()),
        (b'i', 1..=31) => {
            let lim = 1_i32 << (bits - 1);
            for s in samples(data) {
                ensure!((-lim..lim).contains(&s), "sample outside {bits} bit range")
            }
            Ok(())
        }
        _ => bail!("unknown pcm format {:?}/{bits}", data[0]),
    }
}
pub(crate) fn samples(data: &[u8]) -> impl Iterator<Item = i32> + '_ {
    data[10..]
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(i32::from_le_bytes)
}
pub fn validate(kind: &str, data: &[u8]) -> Result<()> {
    if kind == "blob" {
        return Ok(());
    }
    if kind == "pcm" {
        return pcm(data);
    }
    let v = parse(data)?;
    ensure!(serde_json::to_vec(&v)? == data, "non-canonical object");
    match kind {
        "audio" => audio::validate(&v)?,
        "tree" => {
            fields(&v, &["entries"])?;
            let mut prev = "";
            for e in arr(&v["entries"])? {
                fields(e, &["name", "kind", "id", "exec"])?;
                let name = string(&e["name"])?;
                ensure!(
                    valid_name(name) && name > prev,
                    "invalid or unsorted tree name"
                );
                ensure!(
                    matches!(string(&e["kind"])?, "tree" | "blob" | "audio")
                        && e["exec"].is_boolean(),
                    "invalid tree entry kind or mode: {}",
                    e["kind"]
                );
                check_id(&e["id"])?;
                prev = name;
            }
        }
        "commit" => {
            signed_fields(
                &v,
                &[
                    "tree",
                    "parents",
                    "author",
                    "committer",
                    "message",
                    "software",
                ],
            )?;
            check_id(&v["tree"])?;
            for p in arr(&v["parents"])? {
                check_id(p)?
            }
            person(&v["author"])?;
            person(&v["committer"])?;
            string(&v["message"])?;
            string(&v["software"])?;
        }
        "tag" => {
            signed_fields(&v, &["object", "type", "tag", "tagger", "message"])?;
            check_id(&v["object"])?;
            ensure!(
                matches!(
                    string(&v["type"])?,
                    "blob" | "audio" | "pcm" | "tree" | "commit" | "tag"
                ),
                "invalid tag type"
            );
            person(&v["tagger"])?;
            string(&v["message"])?;
            string(&v["tag"])?;
        }
        _ => bail!("unknown object type"),
    }
    Ok(())
}

/// Edges in the logical graph and the on-disk dependency graph, with expected types.
pub fn typed_links(obj: &codec::Object) -> Result<Vec<(String, String)>> {
    let mut out: Vec<_> = obj
        .deps
        .iter()
        .map(|k| (k.clone(), obj.kind.clone()))
        .collect();
    if matches!(obj.kind.as_str(), "blob" | "pcm") {
        return Ok(out);
    }
    let v = parse(&obj.data)?;
    let mut add = |v: &Value, k: &str| -> Result<()> {
        out.push((string(v)?.to_owned(), k.to_owned()));
        Ok(())
    };
    match obj.kind.as_str() {
        "tree" => {
            for e in arr(&v["entries"])? {
                add(&e["id"], string(&e["kind"])?)?
            }
        }
        "commit" => {
            add(&v["tree"], "tree")?;
            for p in arr(&v["parents"])? {
                add(p, "commit")?
            }
        }
        "tag" => add(&v["object"], string(&v["type"])?)?,
        "audio" => {
            if !v["parts"].is_null() {
                add(&v["parts"], "blob")?
            }
            for b in arr(&v["blocks"])? {
                for p in arr(b)? {
                    add(p, "pcm")?
                }
            }
        }
        _ => bail!("unknown type"),
    }
    Ok(out)
}
pub fn links(obj: &codec::Object) -> Result<Vec<String>> {
    Ok(typed_links(obj)?.into_iter().map(|(k, _)| k).collect())
}
pub fn put(dir: &Path, kind: &str, data: &[u8]) -> Result<String> {
    store(dir, kind, data, None, Policy::default())
}

#[derive(Clone, Copy)]
pub struct Policy {
    pub max_depth: u8,
    pub try_gain: bool,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            max_depth: 8,
            try_gain: false,
        }
    }
}
pub fn store(
    dir: &Path,
    kind: &str,
    data: &[u8],
    base: Option<&str>,
    policy: Policy,
) -> Result<String> {
    store_with_candidate(dir, kind, data, base, policy, |_| Ok(None))
}

pub(crate) fn store_with_candidate(
    dir: &Path,
    kind: &str,
    data: &[u8],
    base: Option<&str>,
    policy: Policy,
    extra: impl FnOnce(usize) -> Result<Option<Vec<u8>>>,
) -> Result<String> {
    validate(kind, data)?;
    let key = id(kind, data);
    let dest = path(dir, &key);
    ensure!(
        !dest.is_symlink() && !dest.parent().is_some_and(Path::is_symlink),
        "symlink in object path"
    );
    if dest.exists() {
        codec::read(dir, &key)?;
        return Ok(key);
    }
    let mut record = codec::encode(kind, data)?;
    let mut best = extra(record.len())?;
    if let Some(base) = base
        && policy.max_depth > 0
        && let Some(delta) = candidate(dir, kind, data, base, policy)?
        && best.as_ref().is_none_or(|other| delta.len() < other.len())
    {
        best = Some(delta);
    }
    if let Some(delta) = best
        && delta.len() < record.len()
    {
        let obj = codec::decode(dir, &delta)?;
        ensure!(
            obj.data == data && obj.kind == kind,
            "delta self-check failed"
        );
        record = delta;
    }
    atomic(&dest, &record)?;
    Ok(key)
}

fn candidate(
    dir: &Path,
    kind: &str,
    data: &[u8],
    base: &str,
    policy: Policy,
) -> Result<Option<Vec<u8>>> {
    let old = codec::read(dir, base)?;
    if old.depth >= policy.max_depth.min(64) || old.kind != kind {
        return Ok(None);
    }
    match kind {
        "pcm"
            if data.starts_with(&[b'f', 32]) && old.data[..10] == data[..10] && data.len() > 10 =>
        {
            codec::fdelta::encode(base, &old, data, policy.try_gain)
        }
        "blob" => Ok(Some(codec::encode_bindelta(base, &old.data, data)?)),
        "pcm"
            if data.len() > 10
                && data[0] == b'i'
                && data[1] <= 24
                && old.data[..2] == data[..2] =>
        {
            let source = samples(&old.data).collect::<Vec<_>>();
            let target = samples(data).collect::<Vec<_>>();
            let header = json!({"type":"pcm","enc":"delta","deps":[base],"p":{
                "bits":data[1],"base":{"cat":[base],"off":0,"len":source.len()},"hist":null,"depth":old.depth+1
            }});
            best_pcm_delta(&header, json!({}), &[], &source, &target, policy.try_gain)
        }
        _ => Ok(None),
    }
}

// All source types compete using the same models and complete record size.
// For single-COPY transformed sources S is Y; its margins are zero (B.4).
pub(crate) fn best_pcm_delta(
    header: &Value,
    mut diff: Value,
    aux: &[i32],
    source: &[i32],
    target: &[i32],
    max: bool,
) -> Result<Option<Vec<u8>>> {
    let mut best: Option<Vec<u8>> = None;
    let mut consider = |mut op: Value, residual: &[i32]| -> Result<()> {
        if !aux.is_empty() {
            op["src"] = json!(1);
        }
        diff["ops"] = json!([op]);
        let candidate = codec::encode_delta(header.clone(), diff.clone(), residual, aux)?;
        if best.as_ref().is_none_or(|b| candidate.len() < b.len()) {
            best = Some(candidate);
        }
        Ok(())
    };
    let n = target.len();
    if let Some(values) = residual(source, target, None) {
        consider(json!({"t":"COPY","b":0,"m":0,"n":n}), &values)?;
    }
    if max
        && let Some(g) = fit_gain(source, target)
        && let Some(values) = residual(source, target, Some(g))
    {
        consider(
            json!({"t":"COPY","b":0,"m":1,"n":n,"K":2400,"g":vec![g;n/2400+2]}),
            &values,
        )?;
    }
    for (op, values) in arx::candidates(source, target, max, aux.is_empty()) {
        consider(op, &values)?;
    }
    Ok(best)
}

// Least squares fit for a constant gain. The quantized Q28 predictor uses B.5.
fn fit_gain(source: &[i32], target: &[i32]) -> Option<i64> {
    let (mut xy, mut xx) = (0_i128, 0_i128);
    for (&x, &y) in source.iter().zip(target) {
        let x = i128::from(x);
        xy += x * i128::from(y);
        xx += x * x;
    }
    if xx == 0 {
        return None;
    }
    let g = ((xy << 28) + xx / 2).div_euclid(xx);
    (g != (1 << 28) && g.abs() < (1 << 38)).then_some(g as i64)
}

fn residual(source: &[i32], target: &[i32], gain: Option<i64>) -> Option<Vec<i32>> {
    let mut values = Vec::with_capacity(target.len());
    for (j, &x) in target.iter().enumerate() {
        let y = source.get(j).copied().unwrap_or_default();
        let prediction = gain.map_or(y, |g| {
            ((g.wrapping_mul(i64::from(y)).wrapping_add(1 << 27)) >> 28).clamp(-8388608, 8388607)
                as i32
        });
        let r = x - prediction;
        if !(-8388608..8388608).contains(&r) {
            return None;
        }
        values.push(r);
    }
    Some(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn json_limits() {
        for s in [
            r#"{"x":true,"\u0078":false}"#,
            r#"{"日":0}"#,
            "-9007199254740992",
            "9007199254740992",
            "1.0",
            "2e1",
            "true false",
        ] {
            assert!(parse(s.as_bytes()).is_err(), "{s}")
        }
        assert!(parse(format!("{}0{}", "[".repeat(130), "]".repeat(130)).as_bytes()).is_ok());
        assert!(parse(&[b'['; 4096]).is_err());
        assert!(parse_file(r#"{"名前":1797085922474810300}"#.as_bytes()).is_ok());
    }
    #[test]
    fn trees_and_samples() {
        let e = |name| json!({"exec":false,"kind":"blob","id":"a".repeat(64),"name":name});
        for entries in [
            vec![e("")],
            vec![e("..")],
            vec![e("か\u{3099}")],
            vec![e("x"), e("x")],
            vec![e("y"), e("x")],
        ] {
            assert!(
                validate(
                    "tree",
                    &serde_json::to_vec(&json!({"entries":entries})).unwrap()
                )
                .is_err()
            );
        }
        let mut p = vec![b'i', 1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0];
        assert!(validate("pcm", &p).is_err());
        p[10..].fill(255);
        validate("pcm", &p).unwrap();
    }
}
