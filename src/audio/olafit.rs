//! WSOLA parameter search. Floating point is only used to rank positions;
//! B.4's integer transform produces the actual predictor and residuals.
use super::{envelope::Estimate, tempo::Fit};
use serde_json::json;
use std::f64::consts::PI;

const Q: u32 = 22;
const SCALE: f64 = (1 << Q) as f64;

fn window(hop: usize) -> Vec<i32> {
    (0..=hop)
        .map(|j| (0.5 * (1. - (PI * j as f64 / hop as f64).cos()) * SCALE).round() as i32)
        .collect()
}

fn sample(x: &[i32], pos: i64) -> f32 {
    x.get(pos as usize).copied().unwrap_or(0) as f32
}

struct Search<'a> {
    base: &'a [i32],
    target: &'a [i32],
    anchors: &'a [(usize, Estimate)],
}

impl Search<'_> {
    // Once the previous fragment is fixed, the first half of this one is
    // the only unknown in the overlap. Score all lags on a sparse grid,
    // then re-evaluate the best few on the full overlap.
    fn greedy(&self, hop: usize, t0: i64, end: usize) -> (f64, Vec<i64>) {
        let weights: Vec<_> = window(hop)
            .iter()
            .map(|&v| v as f32 / SCALE as f32)
            .collect();
        let h = hop as i64;
        let mut starts: Vec<i64> = Vec::new();
        let mut t = t0;
        let mut loss = 0.;
        let mut scores = Vec::new();
        let mut wanted = vec![0.; hop];
        while t < end as i64 {
            let center = (t + h).max(0) as usize;
            let line = self
                .anchors
                .iter()
                .min_by_key(|(at, _)| at.abs_diff(center))
                .unwrap()
                .1;
            let predicted = (line.origin + t as f64 * line.rate).round() as i64;
            let previous = starts.last().copied();
            let step = (h as f64 * line.rate).round() as i64;
            let guess = previous.map_or(predicted, |s| {
                (s + step).clamp(predicted - 3 * h, predicted + 3 * h)
            });
            let radius = if previous.is_none() { 4 * h } else { h + h / 2 };
            let lo = (guess - radius).max(0) as usize;
            let hi = (guess + radius).min(self.base.len() as i64 - h);
            let first = (-t).clamp(0, h) as usize;
            let last = (end as i64 - t).min(h) as usize;
            let mut chosen = guess.clamp(-2 * h, self.base.len() as i64);
            // A leading fragment before time zero has no visible overlap.
            // Around its peak, the next fragment has negligible weight.
            let initial = previous.is_none();
            let span = if initial {
                (hop / 8).min(end)
            } else {
                last - first
            };
            let offset = if initial { (-t) as usize } else { first };
            let weight = |j: usize| if initial { 1. } else { weights[j] };
            for j in offset..offset + span {
                let y = sample(self.target, t + j as i64);
                wanted[j - offset] = match previous {
                    Some(s) => y - weights[hop - j] * sample(self.base, s + h + j as i64),
                    None => y,
                };
            }
            let hi = hi.min(self.base.len() as i64 - (offset + span) as i64);
            if hi >= lo as i64 && span > 0 {
                let count = hi as usize - lo + 1;
                scores.clear();
                scores.resize(count, 0_f32);
                let probes = span.min(40);
                for k in 0..probes {
                    let i = (2 * k + 1) * span / (2 * probes);
                    let j = i + offset;
                    let w = weight(j);
                    let y = wanted[i];
                    let x = &self.base[lo + j..lo + j + count];
                    for (e, &v) in scores.iter_mut().zip(x) {
                        let error = y - w * v as f32;
                        *e += error * error;
                    }
                }
                let mut best = f64::INFINITY;
                for _ in 0..4.min(count) {
                    let mut index = (guess - lo as i64).clamp(0, count as i64 - 1) as usize;
                    for (i, &v) in scores.iter().enumerate() {
                        if v < scores[index] {
                            index = i;
                        }
                    }
                    scores[index] = f32::INFINITY;
                    let s = lo + index;
                    let mut error = 0.;
                    for (i, &y) in wanted[..span].iter().enumerate() {
                        let j = i + offset;
                        let d = y - weight(j) * self.base[s + j] as f32;
                        error += f64::from(d).powi(2);
                    }
                    if error < best {
                        best = error;
                        chosen = s as i64;
                    }
                    if best == 0. {
                        break;
                    }
                }
            }
            if !initial {
                for j in (first..last).step_by(8) {
                    let d = wanted[j - first] - weights[j] * sample(self.base, chosen + j as i64);
                    loss += f64::from(d.abs()).ln_1p();
                }
            }
            starts.push(chosen);
            t += h;
        }
        (loss, starts)
    }
}

pub(super) fn fit(
    base: &[i32],
    target: &[i32],
    start: usize,
    anchors: &[(usize, Estimate)],
) -> Option<Fit> {
    if anchors.is_empty() || target.len() < 4096 || base.len() < 2048 {
        return None;
    }
    let search = Search {
        base,
        target,
        anchors,
    };
    let probe = target.len().min(65536);
    let mut best = f64::INFINITY;
    let mut selected = None;
    for hop in [1024, 512, 2048] {
        // Edits can start at the beginning of the file or at a block edge.
        let mut phases = vec![start % hop, 0, hop / 2];
        phases.sort_unstable();
        phases.dedup();
        for phase in phases {
            let t0 = -((hop + phase) as i64);
            let (loss, _) = search.greedy(hop, t0, probe);
            if loss < best {
                best = loss;
                selected = Some((hop, t0));
            }
        }
    }
    let (hop, t0) = selected?;
    let (_, mut starts) = search.greedy(hop, t0, target.len());
    let n = 2 * hop;
    let lo = (*starts.iter().min()?).max(0) as usize;
    let hi = (*starts.iter().max()? + n as i64).clamp(0, base.len() as i64) as usize;
    if hi <= lo {
        return None;
    }
    for s in &mut starts {
        *s -= lo as i64;
    }
    Some(Fit {
        params: json!({"N":n,"q":Q,"t0":t0,"n":target.len(),"s":starts}),
        coefficients: window(hop),
        range: lo..hi,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec;

    #[test]
    fn recovers_fragment_positions_with_an_imprecise_origin() -> anyhow::Result<()> {
        let mut rng = 77_u32;
        let base: Vec<_> = (0..32768)
            .map(|_| {
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                rng as i32 >> 11
            })
            .collect();
        let hop: usize = 1024;
        let n = 16 * hop + 337;
        let starts: Vec<_> = (0..=n.div_ceil(hop))
            .map(|i| 3072 + i * 1100 + i % 3 * 17)
            .collect();
        let params = json!({"ola":{"N":2*hop,"t0":-1024,"q":Q,"s":starts,"n":n}});
        let y = codec::render_source(&params, &window(hop), &base, n)?;
        let seed = Estimate {
            origin: 4600.,
            rate: 1.07,
            score: 0.95,
        };
        let fit = fit(&base, &y, 0, &[(0, seed)]).unwrap();
        assert_eq!(fit.params["N"], 2048);
        assert_eq!(fit.range.start, starts[0]);
        let recovered = codec::render_source(
            &json!({"ola":fit.params}),
            &fit.coefficients,
            &base[fit.range],
            n,
        )?;
        assert_eq!(recovered.iter().zip(&y).filter(|(a, b)| a != b).count(), 0);
        Ok(())
    }
}
