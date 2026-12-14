//! Integer features for both sides of B.5 model 7. The input is the
//! zero-padded reference window b+j-3 ..= b+j+3.
pub(crate) const COUNT: usize = 8 * 7;

pub(crate) fn features(window: &[i64]) -> [i64; COUNT] {
    let mut terms = [0; COUNT];
    for (k, &x) in window.iter().take(7).enumerate() {
        let magnitude = x.abs();
        let (mut odd, mut even) = (x, magnitude);
        for f in 0..4 {
            // Shift after every product. In particular, negating an even
            // term would round negative non-integral products incorrectly.
            odd = (odd * magnitude) >> 23;
            even = (even * magnitude) >> 23;
            terms[7 * f + k] = odd;
            terms[7 * (f + 4) + k] = even;
        }
    }
    terms
}

pub(crate) fn prediction(mp: &[i64], window: &[i64]) -> i64 {
    mp.iter()
        .zip(features(window))
        .map(|(c, term)| c * term)
        .sum()
}
