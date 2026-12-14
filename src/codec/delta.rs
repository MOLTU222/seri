//! seri-diff 1, B.4–B.5. Parse and validate the entire program and its
//! streams before applying even the first predictor.
mod source;
use super::{MAX_N, array, decompress, fields, flac, int, number, parse, poly, residual};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use source::Source;

const P: usize = 48_004;
const MAX_OPS: usize = 2_000_000;
const MAX_HEADER: u64 = 64 << 20;

fn clip(v: i64) -> i64 {
    v.clamp(-8_388_608, 8_388_607)
}
fn round(v: i64, q: u32) -> i64 {
    v.wrapping_add(1i64 << (q - 1)) >> q
}
fn tap(acc: i64, c: i64, x: i64) -> i64 {
    acc.wrapping_add(c.wrapping_mul(x))
}
fn sample(x: &[i32], at: i64) -> i64 {
    usize::try_from(at)
        .ok()
        .and_then(|i| x.get(i))
        .map_or(0, |&v| i64::from(v))
}
fn dot(a: &[i32], b: &[i32]) -> i64 {
    a.iter()
        .zip(b)
        .fold(0, |s, (&x, &y)| tap(s, i64::from(x), i64::from(y)))
}

fn coefficients(v: &Value, n: usize) -> Result<Vec<i64>> {
    let a = array(v)?;
    ensure!(a.len() == n, "expected {n} coefficients");
    a.iter().map(int).collect()
}

type Taps = Vec<(i64, i64)>;
fn taps(v: &Value, first: i64) -> Result<Taps> {
    let a = array(v)?;
    ensure!(a.len() <= 4096, "too many taps");
    a.iter()
        .map(|pair| {
            let p = array(pair)?;
            ensure!(p.len() == 2, "expected offset and coefficient");
            Ok((number(&p[0], first, 48_002)?, int(&p[1])?))
        })
        .collect()
}

struct Gain {
    k: usize,
    g: Vec<i64>,
}

impl Gain {
    fn parse(op: &Value, n: usize) -> Result<Self> {
        let k = int(&op["K"])?;
        ensure!(matches!(k, 120 | 480 | 2400), "invalid gain interval");
        let k = k as usize;
        let values = array(&op["g"])?;
        ensure!(values.len() >= n / k + 2, "too few gain points");
        Ok(Self {
            k,
            g: values.iter().map(int).collect::<Result<_>>()?,
        })
    }

    fn scale(&self, j: i64, n: usize, value: i64) -> i64 {
        let gain = if j < 0 {
            self.g[0]
        } else if j >= n as i64 {
            self.g[self.g.len() - 1]
        } else {
            let i = j as usize / self.k;
            let f = j as usize % self.k;
            let a = self.g[i].wrapping_mul((self.k - f) as i64);
            tap(a, self.g[i + 1], f as i64).div_euclid(self.k as i64)
        };
        round(gain.wrapping_mul(value), 28)
    }
}

enum Model {
    Identity,
    Volume(Gain),
    Arx {
        ma: Vec<i64>,
        ar: Vec<i64>,
        lt: Taps,
        gain: Option<Gain>,
        mp: Option<Vec<i64>>,
    },
    Dense,
    Inverse {
        delay: i64,
        ma: i64,
        lt: Taps,
    },
    Forward(Taps),
}

struct CopyOp {
    b: i64,
    filtered: bool,
    model: Model,
}

impl CopyOp {
    fn parse(
        op: &Value,
        n: usize,
        len: usize,
        has_transform: bool,
        has_dense: bool,
    ) -> Result<Self> {
        let m = number(&op["m"], 0, 7)?;
        let b = number(&op["b"], -48_000, len as i64 + 48_000)?;
        let filtered = op.get("src").is_some();
        if filtered {
            ensure!(
                has_transform && m <= 3 && int(&op["src"])? == 1,
                "invalid src"
            );
        }
        let extras: &[&str] = match m {
            0 | 4 => &["src"],
            1 => &["g", "K", "src"],
            2 => &["ma", "ar", "lt", "src"],
            3 => &["ma", "ar", "lt", "g", "K", "src"],
            5 => &["D", "ma1", "lt"],
            7 => &["ma", "ar", "mp"],
            _ => &["taps"],
        };
        fields(op, &["t", "n", "b", "m"], extras)?;
        let model = match m {
            0 => Model::Identity,
            1 => Model::Volume(Gain::parse(op, n)?),
            2 | 3 => Model::Arx {
                mp: None,
                ma: coefficients(&op["ma"], 33)?,
                ar: coefficients(&op["ar"], 16)?,
                lt: op
                    .get("lt")
                    .map(|v| taps(v, 1))
                    .transpose()?
                    .unwrap_or_default(),
                gain: if m == 3 {
                    Some(Gain::parse(op, n)?)
                } else {
                    None
                },
            },
            4 => {
                ensure!(has_dense, "missing dense parameters");
                Model::Dense
            }
            5 => Model::Inverse {
                delay: number(&op["D"], 0, 4096)?,
                ma: int(&op["ma1"])?,
                lt: taps(&op["lt"], 1)?,
            },
            7 => {
                let ma = coefficients(&op["ma"], 33)?;
                let ar = coefficients(&op["ar"], 16)?;
                let mp = coefficients(&op["mp"], poly::COUNT)?;
                ensure!(
                    ma.iter()
                        .chain(&ar)
                        .chain(&mp)
                        .all(|v| v.unsigned_abs() <= 1 << 30),
                    "model 7 coefficient out of range"
                );
                Model::Arx {
                    ma,
                    ar,
                    mp: Some(mp),
                    gain: None,
                    lt: Vec::new(),
                }
            }
            _ => Model::Forward(taps(&op["taps"], -48_002)?),
        };
        Ok(Self { b, filtered, model })
    }

    fn run(
        &self,
        source: &[i32],
        transform: Option<&Source>,
        dense: Option<&Dense>,
        out: &mut Vec<i32>,
        r: &[i32],
    ) -> Result<()> {
        let b = self.b;
        let read = |i| match transform {
            Some(y) if self.filtered => y.at(source, i),
            _ => sample(source, i),
        };
        let n = r.len();
        let mut t = Vec::new();
        if let Model::Arx { gain, .. } = &self.model {
            t.try_reserve_exact(n + 32)?;
            for j in -16..n as i64 + 16 {
                let s = read(b + j);
                t.push(match gain {
                    Some(g) => g.scale(j, n, s),
                    None => s,
                });
            }
        }
        for (j, &residual) in r.iter().enumerate() {
            let at = b + j as i64;
            let feedback = |s: i64, lt: &[(i64, i64)]| {
                lt.iter().fold(s, |acc, &(o, c)| {
                    tap(acc, c, i64::from(out[out.len() - o as usize]))
                })
            };
            let prediction = match &self.model {
                Model::Identity => read(at),
                Model::Volume(g) => g.scale(j as i64, n, read(at)),
                Model::Arx { ma, ar, lt, mp, .. } => {
                    let mut acc = ma.iter().zip(&t[j..]).fold(0, |s, (&c, &x)| tap(s, c, x));
                    if let Some(mp) = mp {
                        // t starts at b-16, so b+j-3 is t[j+13].
                        acc += poly::prediction(mp, &t[j + 13..]);
                    }
                    let acc = ar
                        .iter()
                        .zip(out.iter().rev())
                        .fold(acc, |s, (&c, &x)| tap(s, c, i64::from(x)));
                    round(feedback(acc, lt), 26)
                }
                Model::Dense => {
                    let d = dense.context("missing dense model")?;
                    let past = &out[out.len() - d.ga.len()..];
                    round(
                        tap(dot(&d.ga, past), d.ma, sample(source, at + d.delay)),
                        d.q,
                    )
                }
                Model::Inverse { delay, ma, lt } => {
                    let acc = ma.wrapping_mul(sample(source, at + delay));
                    round(feedback(acc, lt), 26)
                }
                Model::Forward(taps) => round(
                    taps.iter()
                        .fold(0, |s, &(k, c)| tap(s, c, sample(source, at - k))),
                    26,
                ),
            };
            // No second clip. This sum fits i32; B.3 bit range is checked
            // by object validation after the PCM record is assembled.
            out.push(clip(prediction) as i32 + residual);
        }
        Ok(())
    }
}

struct Dense {
    ga: Vec<i32>,
    q: u32,
    ma: i64,
    delay: i64,
}

fn split(body: &[u8]) -> Result<[&[u8]; 4]> {
    ensure!(
        body.len() >= 20 && body.starts_with(b"SRD1"),
        "bad seri-diff magic"
    );
    let mut streams = [&body[0..0]; 4];
    let mut rest = &body[20..];
    for (bytes, dest) in body[4..20].as_chunks::<4>().0.iter().zip(&mut streams) {
        let n = u32::from_le_bytes(*bytes) as usize;
        (*dest, rest) = rest.split_at_checked(n).context("short seri-diff stream")?;
    }
    ensure!(rest.is_empty(), "trailing seri-diff data");
    Ok(streams)
}

// Render Y with exactly the same B.4 arithmetic and auxiliary stream that
// will be used at decode time. Only the encoder fits floating-point parameters.
pub(super) fn render(diff: &Value, aux: &[u8], base: &[i32], n: usize) -> Result<Vec<i32>> {
    let source = Source::parse(diff, base.len() as i64, aux)?.context("missing transform")?;
    Ok((0..n).map(|i| source.at(base, i as i64) as i32).collect())
}

pub(super) fn header(body: &[u8]) -> Result<Value> {
    let [head, ..] = split(body)?;
    let h = parse(&decompress(head, &[], MAX_HEADER)?)?;
    let ops = array(&h["ops"])?;
    ensure!(ops.len() <= MAX_OPS, "too many operations");
    for op in ops {
        if let Some(m) = op["m"].as_i64() {
            ensure!(m < 1000, "missing local extension: model {m}");
        }
    }
    fields(&h, &["ops"], &["fir", "dense", "rs", "ola", "res"])?;
    ensure!(
        ["fir", "dense", "rs", "ola"]
            .iter()
            .filter(|&&k| h.get(k).is_some())
            .count()
            <= 1,
        "conflicting auxiliary streams"
    );
    if let Some(res) = h.get("res") {
        ensure!(res == "zstd", "invalid residual encoding");
    }
    Ok(h)
}

pub(super) fn apply(h: Value, body: &[u8], base: &[i32], hist: &[i32]) -> Result<Vec<i32>> {
    let [_, residual, literal, aux] = split(body)?;
    let transform = Source::parse(&h, base.len() as i64, aux)?;
    let mut dense = None;
    if let Some(d) = h.get("dense") {
        fields(d, &["L", "q", "ma", "D"], &[])?;
        let len = number(&d["L"], 1, 32768)? as usize;
        let mut ga = flac::mono(aux, len)?;
        ga.reverse(); // dot against past samples in chronological order
        dense = Some(Dense {
            ga,
            q: number(&d["q"], 1, 62)? as u32,
            ma: int(&d["ma"])?,
            delay: number(&d["D"], 0, 32768)?,
        });
    } else if transform.is_none() {
        ensure!(aux.is_empty(), "unexpected auxiliary stream");
    }
    let ops = array(&h["ops"])?;
    let mut program = Vec::with_capacity(ops.len());
    let (mut lr, mut ll) = (0usize, 0usize);
    for op in ops {
        let n = number(&op["n"], 1, MAX_N)? as usize;
        ensure!(
            (lr + ll) as u64 + n as u64 <= MAX_N as u64,
            "delta output too long"
        );
        match op["t"].as_str() {
            Some("ADD") => {
                fields(op, &["t", "n"], &[])?;
                program.push((ll..ll + n, None));
                ll += n;
            }
            Some("COPY") => {
                let copy = CopyOp::parse(op, n, base.len(), transform.is_some(), dense.is_some())?;
                program.push((lr..lr + n, Some(Box::new(copy))));
                lr += n;
            }
            _ => bail!("unknown seri-diff operation"),
        }
    }
    let zstd = h.get("res").is_some();
    drop(h);
    let residual = residual::decode(residual, lr, zstd)?;
    let literal = flac::mono(literal, ll)?;
    let mut out = Vec::new();
    out.try_reserve_exact(P + lr + ll)?;
    let hist = &hist[hist.len().saturating_sub(P - 2)..];
    out.resize(P - hist.len(), 0);
    out.extend_from_slice(hist);
    for (range, op) in program {
        if let Some(copy) = op {
            copy.run(
                base,
                transform.as_ref(),
                dense.as_ref(),
                &mut out,
                &residual[range],
            )?;
        } else {
            out.extend_from_slice(&literal[range]);
        }
    }
    out.drain(..P);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{encode_delta, encode_flac};
    use serde_json::json;

    fn body(diff: Value, res: &[i32], aux: &[i32]) -> Result<Vec<u8>> {
        let record = encode_delta(json!({}), diff, res, aux)?;
        Ok(record[10..].to_vec())
    }

    #[test]
    fn polynomial_signed_shifts_history_and_zero_padding() -> Result<()> {
        let mut ar = vec![0; 16];
        ar[0] = 1 << 26;
        let mut mp = vec![0; 56];
        mp[3] = 1 << 26; // odd degree 2 at b+j
        mp[7 * 4 + 4] = 1 << 26; // even degree 2 at b+j+1
        let op = json!({"t":"COPY","m":7,"b":-1,"n":3,"ma":vec![0;33],"ar":ar,"mp":mp});
        let b = body(json!({"ops":[op]}), &[1, 2, 3], &[])?;
        // x = -1 gives odd = -1, even = 0. Out of range reads are 0.
        assert_eq!(apply(header(&b)?, &b, &[-1], &[11])?, [12, 13, 16]);
        // Even terms of the most negative PCM value are exactly +2^23,
        // not saturated to +2^23 - 1 before entering the accumulator.
        let terms = poly::features(&[-8_388_608]);
        for f in 0..4 {
            assert_eq!(terms[7 * f], -8_388_608);
            assert_eq!(terms[7 * (f + 4)], 8_388_608);
        }
        Ok(())
    }

    #[test]
    fn polynomial_coefficient_limits_and_fields() {
        let op = json!({"t":"COPY","m":7,"b":0,"n":1,
            "ma":vec![0;33],"ar":vec![0;16],"mp":vec![0;56]});
        let valid = |v: &Value| CopyOp::parse(v, 1, 1, true, false).is_ok();
        for (field, n) in [("ma", 33), ("ar", 16), ("mp", 56)] {
            let mut v = op.clone();
            for sign in [-1, 1] {
                v[field][0] = json!(sign * (1 << 30));
                assert!(valid(&v));
                v[field][0] = json!(sign * ((1 << 30) + 1));
                assert!(!valid(&v));
            }
            v[field][0] = json!(false);
            assert!(!valid(&v));
            for k in [n - 1, n + 1] {
                v[field] = json!(vec![0; k]);
                assert!(!valid(&v));
            }
            v.as_object_mut().unwrap().remove(field);
            assert!(!valid(&v));
        }
        for field in ["src", "lt", "K", "g"] {
            let mut v = op.clone();
            v[field] = json!(1);
            assert!(!valid(&v));
        }
    }

    #[test]
    fn operation_and_total_sample_limits() -> Result<()> {
        let limit = i64::from(i32::MAX);
        let copy = |n: i64| json!({"t":"COPY","m":0,"b":0,"n":n});
        let add = |n: i64| json!({"t":"ADD","n":n});
        // Stop at the intentionally missing streams for legal lengths. An
        // oversized program must fail earlier, even when each op is legal.
        let failure = |ops: Value| -> Result<String> {
            let b = body(json!({"ops":ops}), &[], &[])?;
            Ok(apply(header(&b)?, &b, &[], &[]).unwrap_err().to_string())
        };
        for ops in [
            json!([copy(limit)]),
            json!([add(limit)]),
            json!([copy(limit - 1), add(1)]),
        ] {
            assert_eq!(failure(ops)?, "empty FLAC stream");
        }
        for n in [0, limit + 1] {
            for op in [copy(n), add(n)] {
                assert!(failure(json!([op]))?.contains("outside"));
            }
        }
        for ops in [json!([copy(limit), add(1)]), json!([add(limit), copy(1)])] {
            assert_eq!(failure(ops)?, "delta output too long");
        }
        Ok(())
    }

    #[test]
    fn source_sample_limit_and_auxiliary_presence() -> Result<()> {
        let limit = i64::from(i32::MAX);
        let op = json!({"t":"COPY","n":1,"m":0,"b":0,"src":1});
        for (kind, params, count) in [
            (
                "rs",
                json!({"T":2,"P":4,"q":1,"r":1_i64<<32,"c":0,"n":limit}),
                10,
            ),
            ("ola", json!({"N":64,"q":1,"t0":0,"s":[0],"n":limit}), 33),
        ] {
            let mut h = json!({"ops":[op],(kind):params});
            let aux = vec![2; count];
            // The COPY reads only the first sample of a maximum-length Y.
            let b = body(h.clone(), &[0], &aux)?;
            assert_eq!(apply(header(&b)?, &b, &[7], &[])?, [7]);
            let missing = body(h.clone(), &[0], &[])?;
            assert!(apply(header(&missing)?, &missing, &[7], &[]).is_err());
            h[kind]["n"] = json!(limit + 1);
            let b = body(h, &[0], &aux)?;
            assert!(apply(header(&b)?, &b, &[7], &[]).is_err());
        }
        let extra = body(json!({"ops":[]}), &[], &[1])?;
        assert!(apply(header(&extra)?, &extra, &[], &[]).is_err());
        Ok(())
    }

    #[test]
    fn header_constraints() -> Result<()> {
        for value in [json!(null), json!("flac"), json!(1), json!("unknown")] {
            assert!(header(&body(json!({"ops":[],"res":value}), &[], &[])?).is_err());
        }
        for a in ["fir", "rs", "ola", "dense"] {
            for b in ["fir", "rs", "ola", "dense"] {
                if a != b {
                    assert!(header(&body(json!({"ops":[], (a):{}, (b):{}}), &[], &[])?).is_err());
                }
            }
        }
        for model in 4..=6 {
            assert!(
                CopyOp::parse(
                    &json!({"t":"COPY","m":model,"src":1,"b":0,"n":1}),
                    1,
                    1,
                    true,
                    false
                )
                .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn rs_rounds_negative_interpolation_toward_minus_infinity() -> Result<()> {
        let h = json!({"rs":{"T":2,"P":4,"q":1,"r":1_i64<<32,"c":1,"n":1}});
        let aux = encode_flac(&[2, 0, 1, 0, 0, 0, 0, 0, 0, 0])?;
        let y = Source::parse(&h, 1, &aux)?.unwrap();
        assert_eq!(y.at(&[2], 0), 1);
        assert_eq!(sample(&[2], -(1_i64 << 32)), 0);
        assert_eq!(sample(&[2], 1_i64 << 32), 0);
        Ok(())
    }

    #[test]
    fn rs_negative_phase_and_all_four_models() -> Result<()> {
        let rs = json!({"T":2,"P":4,"q":3,"r":1_i64<<31,"c":-(1_i64<<29),"n":3});
        let aux = [8, 0, 6, 2, 4, 4, 2, 6, 0, 8];
        let mut ops = Vec::new();
        for m in 0..4 {
            let mut op = json!({"t":"COPY","m":m,"b":-1,"n":5,"src":1});
            if m >= 2 {
                let mut ma = [0; 33];
                ma[16] = 1 << 26;
                op["ma"] = json!(&ma[..]);
                op["ar"] = json!(vec![0; 16]);
            }
            if m % 2 == 1 {
                op["K"] = json!(120);
                op["g"] = json!([1 << 28, 1 << 28]);
            }
            ops.push(op);
        }
        ops.push(json!({"t":"COPY","m":0,"b":0,"n":2}));
        let b = body(json!({"ops":ops,"rs":rs}), &[0; 22], &aux)?;
        let out = apply(header(&b)?, &b, &[8, -8], &[])?;
        assert_eq!(out, [[0, 7, 2, -6, 0].repeat(4), vec![8, -8]].concat());
        Ok(())
    }

    #[test]
    fn ola_mirrors_and_rounds_after_summing() -> Result<()> {
        let mut w = [0; 33];
        w[1] = 1;
        w[31] = 1;
        w[32] = 4;
        let ola = json!({"N":64,"q":1,"s":[-33,-1],"t0":-32,"n":2});
        let y = Source::parse(&json!({"ola":ola}), 1, &encode_flac(&w)?)?.unwrap();
        assert_eq!(y.at(&[1], 1), 1);
        assert_eq!(y.at(&[-1], 1), -1);
        assert_eq!(y.at(&[1], 2), 0);
        assert_eq!(y.at(&[1], -1), 0);
        Ok(())
    }

    #[test]
    fn source_ranges_and_aux_length() -> Result<()> {
        let rs = json!({"rs":{"T":2,"P":4,"q":30,"r":1_i64<<33,"c":0,"n":0}});
        let ola = json!({"ola":{"N":64,"q":1,"t0":-63,"n":0,"s":[129,-129,0]}});
        for (name, h, len, invalid) in [
            (
                "rs",
                rs,
                10,
                vec![
                    ("P", json!(6)),
                    ("T", json!(3)),
                    ("q", json!(31)),
                    ("r", json!((1_i64 << 31) - 1)),
                    ("r", json!((1_i64 << 33) + 1)),
                    ("c", json!((65537_i64 << 32) + 1)),
                    ("n", json!(-1)),
                ],
            ),
            (
                "ola",
                ola,
                33,
                vec![
                    ("N", json!(96)),
                    ("q", json!(0)),
                    ("s", json!([130])),
                    ("s", json!(vec![0; 4])),
                    ("s", json!([false])),
                    ("t0", json!(-64)),
                    ("t0", json!(1)),
                    ("n", json!(MAX_N + 1)),
                ],
            ),
        ] {
            let aux = encode_flac(&vec![1; len])?;
            assert!(Source::parse(&h, 1, &aux)?.is_some());
            for n in [len - 1, len + 1] {
                assert!(Source::parse(&h, 1, &encode_flac(&vec![1; n])?).is_err());
            }
            for (k, v) in invalid {
                let mut bad = h.clone();
                bad[name][k] = v;
                assert!(Source::parse(&bad, 1, &aux).is_err(), "{bad}");
            }
        }
        Ok(())
    }

    #[test]
    fn signed_rounding_and_overflow() {
        assert_eq!(round(-5, 1), -2);
        assert_eq!(round(-6, 1), -3);
        assert_eq!(round(i64::MAX, 1), i64::MIN >> 1);
        assert_eq!(tap(i64::MAX, 2, 1), i64::MIN + 1);
        let gain = Gain {
            k: 120,
            g: vec![-1, 0, 1],
        };
        assert_eq!(gain.scale(1, 120, 1 << 28), -1);
    }
}
