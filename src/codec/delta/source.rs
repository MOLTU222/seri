//! B.4 source transforms. Only evaluate positions addressed by a COPY.
//! In particular, an untrusted Y length is never used for allocation.
use super::{MAX_N, array, clip, dot, fields, flac, int, number, round, sample, tap};
use anyhow::{Result, ensure};
use serde_json::Value;

pub(super) enum Source {
    Fir {
        h: Vec<i32>,
        q: u32,
    },
    Rs {
        t: usize,
        shift: u32,
        q: u32,
        r: i64,
        c: i64,
        n: i64,
        table: Vec<i32>,
    },
    Ola {
        hop: i64,
        q: u32,
        t0: i64,
        n: i64,
        starts: Vec<i64>,
        window: Vec<i32>,
    },
}

impl Source {
    pub(super) fn parse(h: &Value, len: i64, aux: &[u8]) -> Result<Option<Self>> {
        if let Some(f) = h.get("fir") {
            fields(f, &["N", "q"], &[])?;
            let n = int(&f["N"])?;
            ensure!(matches!(n, 4096 | 16384), "invalid FIR length");
            return Ok(Some(Self::Fir {
                q: number(&f["q"], 1, 62)? as u32,
                h: flac::mono(aux, n as usize)?,
            }));
        }
        if let Some(rs) = h.get("rs") {
            fields(rs, &["T", "P", "q", "r", "c", "n"], &[])?;
            let t = number(&rs["T"], 2, 64)? as usize;
            let p = number(&rs["P"], 4, 1024)? as usize;
            ensure!(
                t.is_multiple_of(2) && p.is_power_of_two(),
                "invalid rs filter shape"
            );
            let limit = (len + 65536).saturating_mul(1 << 32);
            return Ok(Some(Self::Rs {
                t,
                shift: 32 - p.ilog2(),
                q: number(&rs["q"], 1, 30)? as u32,
                r: number(&rs["r"], 1 << 31, 1 << 33)?,
                c: number(&rs["c"], -limit, limit)?,
                n: number(&rs["n"], 0, MAX_N)?,
                table: flac::mono(aux, (p + 1) * t)?,
            }));
        }
        if let Some(ola) = h.get("ola") {
            fields(ola, &["N", "q", "t0", "n", "s"], &[])?;
            let size = number(&ola["N"], 64, 16384)?;
            ensure!((size as u64).is_power_of_two(), "invalid ola window");
            let hop = size / 2;
            let n = number(&ola["n"], 0, MAX_N)?;
            let starts = array(&ola["s"])?;
            ensure!(
                starts.len() <= (n / hop + 3) as usize,
                "too many ola fragments"
            );
            let limit = len + 2 * size;
            return Ok(Some(Self::Ola {
                hop,
                n,
                q: number(&ola["q"], 1, 30)? as u32,
                t0: number(&ola["t0"], 1 - size, 0)?,
                starts: starts
                    .iter()
                    .map(|s| number(s, -limit, limit))
                    .collect::<Result<_>>()?,
                window: flac::mono(aux, hop as usize + 1)?,
            }));
        }
        Ok(None)
    }

    pub(super) fn at(&self, base: &[i32], i: i64) -> i64 {
        if i < 0 {
            return 0;
        }
        match *self {
            Self::Fir { ref h, q } if i < base.len() as i64 => {
                let start = i - h.len() as i64 / 2 + 1;
                let acc = dot(
                    &h[(-start).max(0) as usize..],
                    &base[start.max(0) as usize..],
                );
                clip(round(acc, q))
            }
            Self::Rs {
                t,
                shift,
                q,
                r,
                c,
                n,
                ref table,
            } if i < n => {
                let pos = c.wrapping_add(i.wrapping_mul(r));
                let p = pos >> 32;
                let f = pos & 0xffff_ffff;
                let row = (f >> shift) as usize * t;
                let fr = f & ((1_i64 << shift) - 1);
                let first = p - t as i64 / 2 + 1;
                let mut acc = 0;
                for k in 0..t {
                    let a = i64::from(table[row + k]);
                    let b = i64::from(table[row + t + k]);
                    let h = a + (((b - a) * fr) >> shift);
                    acc = tap(acc, h, sample(base, first + k as i64));
                }
                clip(round(acc, q))
            }
            Self::Ola {
                hop,
                q,
                t0,
                n,
                ref starts,
                ref window,
            } if i < n => {
                // At 50% overlap only these two fragments can contribute.
                let last = (i - t0) / hop;
                let mut acc = 0;
                for k in (last - 1).max(0)..=last {
                    if let Some(&start) = starts.get(k as usize) {
                        let m = i - t0 - k * hop;
                        let w = window[m.min(2 * hop - m) as usize];
                        acc = tap(acc, i64::from(w), sample(base, start + m));
                    }
                }
                clip(round(acc, q))
            }
            _ => 0,
        }
    }
}
