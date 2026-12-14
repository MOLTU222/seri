//! Optional constant-speed search for the encoder. The floating-point estimates
//! only select parameters. The caller uses the B.4 integer decoder to produce Y.
use super::tempo::Fit;
use serde_json::json;
use std::f64::consts::PI;

const ONE: f64 = (1_u64 << 32) as f64;
const Q: u32 = 22;
const SCALE: f64 = (1 << Q) as f64;
const PROBES: usize = 1536;

// Modified Bessel function for the Kaiser window. Its argument is in [0, 9].
fn i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    for k in 1..=24 {
        term *= x * x / (4 * k * k) as f64;
        sum += term;
    }
    sum
}

struct Kernel {
    taps: usize,
    phases: usize,
    coeff: Vec<i32>,
}

impl Kernel {
    fn linear() -> Self {
        Self {
            taps: 2,
            phases: 4,
            coeff: (0..=4)
                .flat_map(|p| [(4 - p) << (Q - 2), p << (Q - 2)])
                .collect(),
        }
    }

    fn sinc(rate: f64) -> Self {
        let cutoff = (0.97 / rate).min(1.);
        let taps = (2 * (16. / cutoff).ceil() as usize).min(64);
        let phases = 256;
        let mut coeff = Vec::with_capacity(taps * (phases + 1));
        for p in 0..=phases {
            let mut row = [0.; 64];
            let mut sum = 0.;
            for (k, v) in row[..taps].iter_mut().enumerate() {
                let d = k as f64 - (taps / 2 - 1) as f64 - p as f64 / phases as f64;
                let arg = PI * d * cutoff;
                let sinc = if arg == 0. { 1. } else { arg.sin() / arg };
                *v = sinc * i0(9. * (1. - (2. * d / taps as f64).powi(2)).max(0.).sqrt());
                sum += *v;
            }
            // Unity DC gain at every phase. Q22 leaves room for the +1 tap.
            coeff.extend(row[..taps].iter().map(|v| (v * SCALE / sum).round() as i32));
        }
        Self {
            taps,
            phases,
            coeff,
        }
    }

    fn estimate(&self, base: &[i32], pos: f64) -> f64 {
        let p = pos.floor();
        let phase = ((pos - p) * self.phases as f64).min(self.phases as f64);
        let row = (phase as usize).min(self.phases - 1);
        let weight = phase - row as f64;
        let tab = &self.coeff[row * self.taps..];
        let mut sum = 0.;
        let start = p as isize - (self.taps / 2 - 1) as isize;
        for k in 0..self.taps {
            let x = base
                .get((start + k as isize) as usize)
                .copied()
                .unwrap_or(0);
            let a = f64::from(tab[k]);
            let b = f64::from(tab[k + self.taps]);
            sum += f64::from(x) * (a + weight * (b - a));
        }
        sum / SCALE
    }
}

/// Fit a target block starting at `start` in an edit of `total` samples.
/// The initial rate comes from the complete tracks, so no block boundary is
/// assumed to coincide with a boundary in the original recording.
pub(super) fn fit(base: &[i32], target: &[i32], start: usize, total: usize) -> Option<Fit> {
    let n = target.len();
    if n < 4096
        || n > i32::MAX as usize
        || start.checked_add(n)? > total
        || base.len() == total
        || base.len() > i32::MAX as usize
    {
        return None;
    }
    let rate = base.len() as f64 / total as f64;
    if !(0.4999..=2.0001).contains(&rate) {
        return None;
    }
    fit_at(base, target, rate * start as f64, rate)
}

pub(super) fn fit_at(base: &[i32], target: &[i32], initial: f64, rate: f64) -> Option<Fit> {
    let n = target.len();
    if n < 4096 || !initial.is_finite() || !(0.4999..=2.0001).contains(&rate) {
        return None;
    }
    let probes: Vec<_> = (0..PROBES)
        .map(|i| ((2 * i + 1) as f64 * n as f64 / (2 * PROBES) as f64) as usize)
        .map(|i| (i as f64, f64::from(target[i])))
        .collect();
    let energy = probes.iter().map(|(_, y)| y * y).sum::<f64>();
    if energy == 0. {
        return None;
    }
    let linear = Kernel::linear();
    // With untrimmed sample-rate conversions the duration error is typically
    // less than one output sample. Reject unrelated edits before the full fit.
    let mut origin = initial;
    let mut mismatch = f64::INFINITY;
    for shift in -6..=6 {
        let c = initial + shift as f64 / 2.;
        let err = probes
            .iter()
            .map(|&(i, y)| (linear.estimate(base, c + i * rate) - y).powi(2))
            .sum::<f64>();
        if err < mismatch {
            mismatch = err;
            origin = c;
        }
    }
    if mismatch > energy * 0.64 {
        return None;
    }

    // Parameterize the line by its midpoint and total span so both search
    // increments are in sample units. Log error favors compressible residuals.
    let length = (n - 1) as f64;
    let cost = |filter: &Kernel, center: f64, span: f64| -> f64 {
        let r = span / length;
        let c = center - 0.5 * span;
        probes
            .iter()
            .map(|&(i, y)| (filter.estimate(base, c + i * r) - y).abs().ln_1p())
            .sum()
    };
    let sinc = Kernel::sinc(rate);
    let mut span = rate * length;
    let mut center = origin + span * 0.5;
    let mut best = cost(&sinc, center, span);
    let mut step = 1.;
    for _ in 0..48 {
        let before = best;
        let (mid, distance) = (center, span);
        for (dx, ds) in [
            (-1., 0.),
            (1., 0.),
            (0., -2.),
            (0., 2.),
            (-0.5, -1.),
            (-0.5, 1.),
            (0.5, -1.),
            (0.5, 1.),
        ] {
            let x = mid + dx * step;
            let s = distance + ds * step;
            let error = cost(&sinc, x, s);
            if error < best {
                best = error;
                center = x;
                span = s;
            }
        }
        if before == best {
            step *= 0.5;
            if step < 1e-6 {
                break;
            }
        }
    }
    let kernel = if cost(&linear, center, span) < best {
        linear
    } else {
        sinc
    };
    let r = ((span / length).clamp(0.5, 2.) * ONE).round() as i64;
    let first = center - 0.5 * length * (r as f64 / ONE);
    let last = center + 0.5 * length * (r as f64 / ONE);
    // Bound c independently of the position in the track (JSON integers are
    // limited to 53 bits). Retain the filter's support on both sides.
    let lo = (first.floor() as usize).saturating_sub(kernel.taps / 2);
    let hi = (last.floor() as usize + kernel.taps / 2 + 2).min(base.len());
    if hi <= lo {
        return None;
    }
    let c = ((first - lo as f64) * ONE).round() as i64;
    if c.unsigned_abs() >= 1 << 53 {
        return None;
    }
    c.checked_add(r.checked_mul((n - 1) as i64)?)?;
    Some(Fit {
        params: json!({"T":kernel.taps,"P":kernel.phases,"q":Q,"r":r,"c":c,"n":n}),
        coefficients: kernel.coeff,
        range: lo..hi,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_a_late_resampled_block() {
        let base: Vec<_> = (0..2_300_000)
            .map(|i| (((i as f64) * 0.083).sin() * 200_000.) as i32)
            .collect();
        let start = 4_400_000;
        let target: Vec<_> = (start..start + 8192)
            .map(|i| (base[i / 2] + base[i.div_ceil(2)]) / 2)
            .collect();
        let fit = fit(&base, &target, start, base.len() * 2).unwrap();
        assert!(fit.range.contains(&(start / 2)));
        assert!(fit.params["c"].as_i64().unwrap().unsigned_abs() < 1 << 53);
        assert!((fit.params["r"].as_i64().unwrap() - (1_i64 << 31)).abs() < 1024);
        assert_eq!(
            fit.coefficients.len() as u64,
            fit.params["T"].as_u64().unwrap() * (fit.params["P"].as_u64().unwrap() + 1)
        );
        assert!(
            fit.coefficients
                .iter()
                .all(|x| (-8_388_608..8_388_608).contains(x))
        );
    }

    #[test]
    fn skips_non_matches() {
        let input = vec![1; 8192];
        assert!(fit(&input, &input, 0, input.len()).is_none());
        assert!(fit(&input, &vec![-1; 4096], 0, 4096).is_none());
        assert!(fit(&input, &vec![0; 4096], 0, 4096).is_none());
        assert!(fit(&input, &input, usize::MAX, 4096).is_none());
    }
}
