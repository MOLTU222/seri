//! Candidate generation for a single aligned COPY (B.5, models 2, 3 and 7).
//! Floating point is confined to fitting. The predictor uses the quantized
//! parameters and the *actual* previous target samples, exactly as the
//! decoder will see them after adding the preceding residuals.
use crate::codec::poly;
use serde_json::{Value, json};

const MA: usize = 33;
const AR: usize = 16;
const ORDER: usize = MA + AR;
const POLY_ORDER: usize = ORDER + poly::COUNT;
const K: usize = 2400;

/// Least-squares fit of a continuous piecewise linear gain. Each sample
/// touches only two adjacent knots, so the normal matrix is tridiagonal.
fn fit_curve(base: &[i32], target: &[i32]) -> Option<Vec<i64>> {
    let len = target.len() / K + 2;
    let mut diag = vec![0.; len];
    let mut upper = vec![0.; len];
    let mut rhs = vec![0.; len];
    for (j, (&x, &y)) in base.iter().zip(target).enumerate() {
        let i = j / K;
        let b = f64::from(x) * ((j % K) as f64 / K as f64);
        let a = f64::from(x) - b;
        diag[i] += a * a;
        upper[i] += a * b;
        diag[i + 1] += b * b;
        rhs[i] += a * f64::from(y);
        rhs[i + 1] += b * f64::from(y);
    }
    let peak = diag.iter().copied().fold(0., f64::max);
    if peak == 0. {
        return None;
    }
    for i in 0..len {
        diag[i] += peak * 1e-12;
        if i > 0 {
            let ratio = upper[i - 1] / diag[i - 1];
            diag[i] -= ratio * upper[i - 1];
            rhs[i] -= ratio * rhs[i - 1];
        }
    }
    let mut next = 0.;
    for i in (0..len).rev() {
        next = (rhs[i] - upper[i] * next) / diag[i];
        rhs[i] = next;
    }
    Some(rhs.into_iter().map(|v| quantize(v, 28)).collect())
}

// The bound is an encoder choice. Even 33 taps of gain-scaled 24-bit
// samples plus 16 feedback taps cannot overflow an i64 with these bounds.
fn quantize(v: f64, q: u32) -> i64 {
    (v.clamp(-8., 8.) * f64::from(1u32 << q)).round_ties_even() as i64
}

fn source(base: &[i32], curve: Option<&[i64]>) -> Vec<i64> {
    // With b = 0 and equal lengths both 16-sample margins are zero.
    let mut src = vec![0_i64; base.len() + MA - 1];
    for (j, (&x, slot)) in base.iter().zip(&mut src[MA / 2..]).enumerate() {
        *slot = if let Some(g) = curve {
            let i = j / K;
            let rem = (j % K) as i64;
            let gain = (g[i] * (K as i64 - rem) + g[i + 1] * rem).div_euclid(K as i64);
            (gain * i64::from(x) + (1 << 27)) >> 28
        } else {
            i64::from(x)
        }
    }
    src
}

fn fit<const N: usize>(src: &[i64], target: &[i32], max: bool) -> Option<[i64; N]> {
    // Store only the upper triangle and RHS. Cap the number of sampled
    // equations to keep long blocks affordable without storing a design matrix.
    let mut gram = vec![[0.; N]; N];
    let mut rhs = [0.; N];
    let budget = match (N == POLY_ORDER, max) {
        (true, true) => 16384,
        (true, false) => 8192,
        (false, true) => 65536,
        (false, false) => 24576,
    };
    let step = target.len().div_ceil(budget);
    for j in (0..target.len()).step_by(step) {
        let mut x = [0.; N];
        for (dst, &v) in x[..MA].iter_mut().zip(&src[j..]) {
            *dst = v as f64;
        }
        for (dst, &v) in x[MA..ORDER].iter_mut().zip(target[..j].iter().rev()) {
            *dst = f64::from(v);
        }
        if N == POLY_ORDER {
            for (dst, term) in x[ORDER..].iter_mut().zip(poly::features(&src[j + 13..])) {
                *dst = term as f64;
            }
        }
        for (i, row) in gram.iter_mut().enumerate() {
            rhs[i] += x[i] * f64::from(target[j]);
            for (dst, v) in row[i..].iter_mut().zip(&x[i..]) {
                *dst += x[i] * v;
            }
        }
    }

    // A small ridge keeps silent and near-periodic material well conditioned.
    // Symmetric elimination is sufficient for the resulting positive definite matrix.
    let trace = gram.iter().enumerate().map(|(i, row)| row[i]).sum::<f64>();
    let ridge = 1e-10 * trace / N as f64 + 1e-3;
    // Polynomial columns may have very different scales. A per-column
    // ridge here is equivalent to normalizing each column before solving.
    for (i, row) in gram.iter_mut().enumerate() {
        row[i] += if N == POLY_ORDER {
            row[i] * 1e-10 + 1e-3
        } else {
            ridge
        };
    }
    for i in 0..N {
        let pivot = gram[i];
        if pivot[i] <= 0. {
            return None;
        }
        for (k, row) in gram.iter_mut().enumerate().skip(i + 1) {
            let ratio = pivot[k] / pivot[i];
            rhs[k] -= ratio * rhs[i];
            for (dst, v) in row[k..].iter_mut().zip(&pivot[k..]) {
                *dst -= ratio * v;
            }
        }
    }
    let mut coeff = [0.; N];
    for i in (0..N).rev() {
        let row = &gram[i];
        let rest = row[i + 1..]
            .iter()
            .zip(&coeff[i + 1..])
            .map(|(a, b)| a * b)
            .sum::<f64>();
        coeff[i] = (rhs[i] - rest) / row[i];
    }
    if N == POLY_ORDER {
        return Some(
            coeff.map(|c| (c.clamp(-16., 16.) * f64::from(1 << 26)).round_ties_even() as i64),
        );
    }
    Some(coeff.map(|c| quantize(c, 26)))
}

fn candidate<const N: usize>(
    src: &[i64],
    target: &[i32],
    curve: Option<&[i64]>,
    max: bool,
    baseline: Option<&[i32]>,
) -> Option<(Value, Vec<i32>)> {
    let coeff = fit::<N>(src, target, max)?;
    let (ma, ar) = coeff[..ORDER].split_at(MA);
    let mp = &coeff[ORDER..];
    if N == POLY_ORDER && mp.iter().all(|&v| v == 0) {
        return None;
    }
    let error = |j: usize| {
        let forward = ma.iter().zip(&src[j..]).map(|(a, x)| a * x).sum::<i64>();
        let nonlinear = if N == POLY_ORDER {
            poly::prediction(mp, &src[j + 13..])
        } else {
            0
        };
        let feedback = ar
            .iter()
            .zip(target[..j].iter().rev())
            .map(|(a, &v)| a * i64::from(v))
            .sum::<i64>();
        let predicted =
            ((forward + nonlinear + feedback + (1 << 25)) >> 26).clamp(-8388608, 8388607);
        i64::from(target[j]) - predicted
    };
    // Avoid generating and compressing a long polynomial residual when
    // a small probe is no better than the ordinary ARX fit.
    if let Some(linear) = baseline {
        let mut savings = 0.;
        for j in (0..target.len()).step_by(target.len().div_ceil(2048)) {
            savings += f64::from(linear[j].abs()).ln_1p() - (error(j).abs() as f64).ln_1p();
        }
        if savings <= 0. {
            return None;
        }
    }
    let mut residual = Vec::with_capacity(target.len());
    for j in 0..target.len() {
        let r = error(j);
        if !(-8388608..8388608).contains(&r) {
            return None;
        }
        residual.push(r as i32);
    }
    let mut op = json!({"t":"COPY","m":2,"b":0,"n":target.len(),"ma":ma,"ar":ar});
    if N == POLY_ORDER {
        op["m"] = json!(7);
        op["mp"] = json!(mp);
    } else if let Some(g) = curve {
        op["m"] = json!(3);
        op["g"] = json!(g);
        op["K"] = json!(K);
    }
    Some((op, residual))
}

pub(super) fn candidates(
    base: &[i32],
    target: &[i32],
    max: bool,
    allow_poly: bool,
) -> Vec<(Value, Vec<i32>)> {
    // Only aligned material with enough data to estimate all 49 taps.
    if target.len() < 4 * ORDER
        || base.len() != target.len()
        || !base
            .iter()
            .chain(target)
            .all(|v| (-8388608..8388608).contains(v))
    {
        return Vec::new();
    }
    let mut trials = Vec::new();
    let src = source(base, None);
    trials.extend(candidate::<ORDER>(&src, target, None, max, None));
    if allow_poly && target.len() >= 4 * POLY_ORDER {
        let linear = trials.first().map(|(_, values)| values.as_slice());
        // A one-bit bias can affect nearly half the samples after an EQ
        // export. Skip small errors only when they are also sparse. Dense
        // low-level errors benefit from the larger fitting sample.
        let small = linear.filter(|r| r.iter().all(|v| v.abs() <= 2));
        if small.is_none_or(|r| r.iter().filter(|&&v| v != 0).count() > r.len() / 4)
            && let Some(candidate) =
                candidate::<POLY_ORDER>(&src, target, None, max || small.is_some(), linear)
        {
            trials.push(candidate);
        }
    }
    drop(src);
    if max && let Some(curve) = fit_curve(base, target) {
        trials.extend(candidate::<ORDER>(
            &source(base, Some(&curve)),
            target,
            Some(&curve),
            max,
            None,
        ));
    }
    trials
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eq_and_fade_candidates() {
        let mut state = 9_u32;
        let base = (0..K * 8)
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                (state as i32) >> 12
            })
            .collect::<Vec<_>>();
        let mut eq = Vec::new();
        let mut prev = 0;
        for &x in &base {
            prev = (3 * x + prev + 2) >> 2;
            eq.push(prev);
        }
        let trials = candidates(&base, &eq, false, true);
        assert_eq!(trials.len(), 1);
        assert_eq!(trials[0].0["m"], 2);
        assert!(trials[0].1.iter().all(|r| r.abs() <= 2));
        let faded = eq
            .iter()
            .enumerate()
            .map(|(i, &y)| (i as i64 * i64::from(y) / eq.len() as i64) as i32)
            .collect::<Vec<_>>();
        let trials = candidates(&base, &faded, true, true);
        let gain = trials.iter().find(|(op, _)| op["m"] == 3).unwrap();
        assert_eq!(gain.0["g"].as_array().unwrap().len(), 10);
        let cost = |v: &[i32]| v.iter().map(|r| i64::from(r.abs())).sum::<i64>();
        assert!(cost(&gain.1) < cost(&trials[0].1) / 10);
    }

    #[test]
    fn frequent_one_unit_errors_still_try_polynomial_prediction() {
        let mut state = 7_u32;
        let base = (0..48000)
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                (state as i32) >> 9
            })
            .collect::<Vec<_>>();
        let target = base
            .iter()
            .map(|&x| x + i32::from(i64::from(x) * i64::from(x) >= (1 << 43)))
            .collect::<Vec<_>>();
        let trials = candidates(&base, &target, false, true);
        let nonzero = |r: &[i32]| r.iter().filter(|&&v| v != 0).count();
        let linear = &trials[0].1;
        assert!(linear.iter().all(|x| x.abs() <= 2));
        assert_eq!(trials[1].0["m"], 7);
        assert!(nonzero(&trials[1].1) < nonzero(linear));
    }

    #[test]
    fn short_and_silent_blocks() {
        assert!(candidates(&[0; 5], &[0; 5], true, true).is_empty());
        assert!(candidates(&[0; 512], &[i32::MIN; 512], true, true).is_empty());
        let trials = candidates(&[0; 512], &[0; 512], true, true);
        assert_eq!(trials.len(), 1);
        assert_eq!(trials[0].1, vec![0; 512]);
    }
}
