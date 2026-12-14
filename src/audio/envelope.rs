//! Encoder only. Estimate the local map base_sample = origin + rate * target_sample.
//! The decoded waveform is always produced by the integer B.4 transforms.
#[derive(Clone, Copy, Debug)]
pub(super) struct Estimate {
    pub rate: f64,
    pub origin: f64,
    pub score: f64,
}

// Return a fractional lag and normalized correlation. Subtracting the local
// mean makes the log-energy comparison insensitive to a constant gain.
fn peak(src: &[f64], pattern: &[f64]) -> Option<(f64, f64)> {
    let n = pattern.len();
    if n < 2 || src.len() < n {
        return None;
    }
    let mean = pattern.iter().sum::<f64>() / n as f64;
    let x: Vec<_> = pattern.iter().map(|x| x - mean).collect();
    let energy = x.iter().map(|x| x * x).sum::<f64>();
    if energy < 1e-6 * n as f64 {
        return None;
    }
    let mut scores = Vec::with_capacity(src.len() - n + 1);
    let mut best = 0;
    for (i, y) in src.windows(n).enumerate() {
        let (mut sum, mut squares, mut dot) = (0., 0., 0.);
        for (&a, &b) in x.iter().zip(y) {
            sum += b;
            squares += b * b;
            dot += a * b;
        }
        let norm = (squares - sum * sum / n as f64) * energy;
        let mut score = 0.;
        if norm > 1e-12 {
            score = (dot / norm.sqrt()).clamp(-1., 1.)
        }
        scores.push(score);
        if score > scores[best] {
            best = i;
        }
    }
    let top = scores[best];
    let mut lag = best as f64;
    if best > 0 && best + 1 < scores.len() {
        let l = scores[best - 1];
        let r = scores[best + 1];
        let d = l + r - 2. * top;
        if d < -1e-12 {
            lag += 0.5 * (l - r) / d;
        }
    }
    Some((lag, top))
}

fn energy_envelope(samples: &[i32], hop: usize) -> Vec<f64> {
    samples
        .chunks_exact(hop)
        .map(|frame| {
            let energy = frame.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
            (energy / hop as f64).sqrt().ln_1p()
        })
        .collect()
}

fn pooled(env: &[f64], width: usize) -> Vec<f64> {
    env.chunks_exact(width)
        .map(|x| x.iter().sum::<f64>() / width as f64)
        .collect()
}

fn interp(x: &[f64], p: f64) -> f64 {
    let p = p.clamp(0., (x.len() - 1) as f64);
    let i = p.floor() as usize;
    let a = x[i];
    let b = x[(i + 1).min(x.len() - 1)];
    a + (p - i as f64) * (b - a)
}

// Fine search uses the actual energy tracks. Compare the same support at
// each rate, extending edge values for small overhangs at the boundaries.
fn similarity(src: &[f64], tgt: &[f64], rate: f64, origin: f64) -> f64 {
    let len = tgt.len() as f64;
    let overhang = 2. + 0.02 * len;
    if !(0.5..=2.).contains(&rate)
        || origin < -overhang
        || origin + len * rate > src.len() as f64 + overhang
    {
        return -1.;
    }
    let (mut sx, mut sy, mut xx, mut yy, mut xy) = (0., 0., 0., 0., 0.);
    for (i, &x) in tgt.iter().enumerate() {
        let y = interp(src, origin + (i as f64 + 0.5) * rate - 0.5);
        sx += x;
        sy += y;
        xx += x * x;
        yy += y * y;
        xy += x * y;
    }
    let var_x = xx - sx * sx / len;
    let var_y = yy - sy * sy / len;
    if var_x < 1e-6 * len || var_y < 1e-6 * len {
        return -1.;
    }
    ((xy - sx * sy / len) / (var_x * var_y).sqrt()).clamp(-1., 1.)
}

pub(super) fn estimate(
    base: &[i32],
    target: &[i32],
    expected: f64,
    hint_rate: f64,
    sample_rate: u32,
) -> Option<Estimate> {
    if target.len() < 4096
        || base.len() < 2048
        || sample_rate == 0
        || !expected.is_finite()
        || !hint_rate.is_finite()
    {
        return None;
    }
    let n = target.len() as f64;
    let radius = (10. * f64::from(sample_rate)).clamp(2. * n, 4. * n);
    let expected = expected.clamp(0., base.len() as f64);
    let lo = (expected - radius) as usize;
    let hi = ((expected + radius + 2. * n) as usize).min(base.len());
    let hop = (sample_rate as usize / 200).clamp(target.len().div_ceil(8192), target.len() / 64);
    let tgt = energy_envelope(target, hop);
    let src = energy_envelope(&base[lo..hi], hop);
    // Cap the grid independently of track duration. A rate trial corresponds
    // to one possible duration of the warped pattern on the coarse grid.
    let width = tgt.len().div_ceil(112);
    let a = pooled(&src, width);
    let b = pooled(&tgt, width);
    if b.len() < 32 || a.len() < b.len() / 2 {
        return None;
    }
    let prior = (expected - lo as f64) / hop as f64;
    let mut coarse = Estimate {
        rate: 1.,
        origin: 0.,
        score: -1.,
    };
    for m in b.len().div_ceil(2)..=a.len().min(2 * b.len()) {
        let rate = m as f64 / b.len() as f64;
        let warped: Vec<_> = (0..m)
            .map(|i| interp(&b, (i as f64 + 0.5) / rate - 0.5))
            .collect();
        if let Some((lag, score)) = peak(&a, &warped) {
            // Repeated phrases often have almost identical envelopes.
            // A weak position prior breaks ties on the coarse grid only.
            let origin = lag * width as f64;
            let penalty = 0.06 * ((origin - prior).abs() / tgt.len() as f64).min(1.);
            if score - penalty > coarse.score {
                coarse = Estimate {
                    rate,
                    origin,
                    score: score - penalty,
                };
            }
        }
    }
    let mut best = Estimate {
        rate: hint_rate,
        origin: prior,
        score: -1.,
    };
    best.score = similarity(&src, &tgt, best.rate, best.origin);
    // Move the two endpoints independently. Halving both increments on
    // each pass also refines sub-frame positions and non-grid rates.
    let mut step = width as f64;
    let mut line = coarse;
    line.score = similarity(&src, &tgt, line.rate, line.origin);
    while step >= 0.02 {
        let prev = line;
        for l in -2..=2 {
            for r in -2..=2 {
                let origin = prev.origin + f64::from(l) * step;
                let rate = prev.rate + f64::from(r - l) * step / tgt.len() as f64;
                let score = similarity(&src, &tgt, rate, origin);
                if score > line.score {
                    line = Estimate {
                        rate,
                        origin,
                        score,
                    };
                }
            }
        }
        step *= 0.5;
    }
    if line.score > best.score {
        best = line;
    }
    best.origin = lo as f64 + best.origin * hop as f64;
    (best.score >= 0.75).then_some(best)
}

// Resampling preserves fine waveform structure. Use a few short waveform
// matches to refine both endpoints before searching the expensive FIR.
pub(super) fn refine_rs(base: &[i32], target: &[i32], estimate: &Estimate) -> Option<Estimate> {
    let rate = estimate.rate;
    if target.len() < 4096 || !(0.5..=2.).contains(&rate) || !estimate.origin.is_finite() {
        return None;
    }
    let radius = (target.len() / 200).clamp(256, 2400);
    let mut matches = Vec::new();
    for part in 0..16 {
        let start = ((target.len() - 512) as u64 * part / 15) as usize;
        let predicted = estimate.origin + start as f64 * rate;
        let lo = (predicted - radius as f64) as usize;
        let hi = ((predicted + radius as f64 + 256.) as usize).min(base.len());
        if lo >= hi {
            continue;
        }
        let samples: Vec<_> = target[start..start + 512]
            .iter()
            .map(|&v| f64::from(v))
            .collect();
        let warped: Vec<_> = (0..256)
            .map(|i| interp(&samples, i as f64 / rate))
            .collect();
        let region: Vec<_> = base[lo..hi].iter().map(|&v| f64::from(v)).collect();
        if let Some((offset, score)) = peak(&region, &warped)
            && score > 0.80
        {
            matches.push((start as f64 + 127.5 / rate, lo as f64 + offset + 127.5));
        }
    }
    // Repeated tones yield multiple correlation peaks. Only fit positions
    // that agree on a single affine time map across the block.
    let mut inliers = Vec::new();
    for &(x0, y0) in &matches {
        for &(x1, y1) in &matches {
            if x1 - x0 < target.len() as f64 / 4. {
                continue;
            }
            let slope = (y1 - y0) / (x1 - x0);
            let selected: Vec<_> = matches
                .iter()
                .copied()
                .filter(|&(x, y)| (y - y0 - slope * (x - x0)).abs() < 2.)
                .collect();
            if selected.len() > inliers.len() {
                inliers = selected;
            }
        }
    }
    if inliers.len() < 4.max(matches.len().div_ceil(2)) {
        return None;
    }
    let count = inliers.len() as f64;
    let mx = inliers.iter().map(|&(x, _)| x).sum::<f64>() / count;
    let my = inliers.iter().map(|&(_, y)| y).sum::<f64>() / count;
    let xx = inliers.iter().map(|&(x, _)| (x - mx).powi(2)).sum::<f64>();
    let xy = inliers
        .iter()
        .map(|&(x, y)| (x - mx) * (y - my))
        .sum::<f64>();
    let rate = xy / xx;
    (0.4999..=2.0001).contains(&rate).then_some(Estimate {
        rate,
        origin: my - rate * mx,
        score: estimate.score,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_an_offset_and_local_speed_despite_unit_hint() {
        // A sequence of notes with different dynamics. Only an interior
        // excerpt is changed, and its beginning moves in the edited track.
        let base: Vec<i32> = (0..160_000)
            .map(|i| {
                let level = 10_000. * (1. + (i / 1703 * 17 % 29) as f64);
                let phase = i as f64;
                (level
                    * ((0.04 * phase).sin()
                        + (0.31 * phase).cos()
                        + (0.000042 * phase * phase).sin() / 2.)) as i32
            })
            .collect();
        let origin = 36_317.;
        let rate = 1.073;
        let target: Vec<_> = (0..65_536)
            .map(|j| {
                let pos = origin + rate * j as f64;
                let i = pos as usize;
                let a = base[i] as f64;
                let b = base[i + 1] as f64;
                ((a + (b - a) * pos.fract()) * 0.6) as i32
            })
            .collect();
        let seed = estimate(&base, &target, 42_000., 1., 8000).unwrap();
        assert!(
            seed.score > 0.9 && (seed.rate - rate).abs() < 0.003,
            "{seed:?}"
        );
        assert!((seed.origin - origin).abs() < 150., "{seed:?}");
        let aligned = refine_rs(&base, &target, &seed).unwrap();
        assert!((aligned.origin - origin).abs() < 1., "{aligned:?}");
        assert!(
            (aligned.rate - rate).abs() * (target.len() as f64) < 1.,
            "{aligned:?}"
        );
    }

    #[test]
    fn empty_and_flat_envelopes_do_not_propose_a_rate() {
        let flat = [100; 8192];
        assert!(estimate(&[], &flat, 0., 1., 48000).is_none());
        assert!(estimate(&flat, &[], 0., 1., 48000).is_none());
        assert!(estimate(&flat, &flat, 0., 1., 48000).is_none());
        assert!(estimate(&flat, &flat, 0., 1., 0).is_none());
        assert!(estimate(&flat, &flat, f64::NAN, 1., 48000).is_none());
    }
}
