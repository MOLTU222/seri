//! B.10.3–5. A finite binary value is (-1)^neg * m * 2^e.
use super::*;

#[derive(Clone, Copy)]
struct Binary {
    neg: bool,
    m: u128,
    e: i32,
}
fn rounded(m: u128, shift: i32) -> u128 {
    if shift <= 0 {
        return m << (-shift);
    }
    if shift >= 128 {
        return 0;
    }
    let q = m >> shift;
    let half = 1u128 << (shift - 1);
    let r = m & ((half << 1) - 1);
    q + u128::from(r > half || (r == half && q & 1 != 0))
}
impl Binary {
    fn from(u: u64, w: i32) -> Option<Self> {
        let (bias, sign) = if w == 52 { (1023, 63) } else { (127, 31) };
        let field = ((u >> w) as i32) & (2 * bias + 1);
        if field > 2 * bias {
            return None;
        }
        Some(Self {
            neg: u >> sign != 0,
            m: ((u & ((1 << w) - 1)) | (u64::from(field != 0) << w)) as u128,
            e: field.max(1) - bias - w,
        })
    }
    fn pack(self, w: i32) -> Option<u64> {
        let (bias, sign) = if w == 52 { (1023, 63) } else { (127, 31) };
        let s = (self.neg as u64) << sign;
        if self.m == 0 {
            return Some(s);
        }
        let e = (self.e + self.m.ilog2() as i32).max(1 - bias);
        if e > bias {
            return None;
        }
        let m = rounded(self.m, e - w - self.e) as u64;
        // Including the implicit bit in the sum also normalizes a rounding carry.
        let bits = (((e + bias - 1) as u64) << w) + m;
        (bits >> w <= 2 * bias as u64).then_some(s | bits)
    }
    fn rn(self) -> Option<Self> {
        Self::from(self.pack(52)?, 52)
    }
    fn mul(self, b: Self) -> Option<Self> {
        Self {
            neg: self.neg ^ b.neg,
            m: self.m * b.m,
            e: self.e + b.e,
        }
        .rn()
    }
    fn add(self, b: Self) -> Option<Self> {
        let (a, b) = if self.e >= b.e { (self, b) } else { (b, self) };
        if a.m == 0 && b.m == 0 {
            return Some(Self {
                neg: a.neg && b.neg,
                ..a
            });
        }
        if a.m == 0 {
            return Some(b);
        }
        let d = a.e - b.e;
        // Both operands have already been rounded to binary64. Beyond this
        // distance even at a binade boundary the smaller term cannot affect RN.
        if d > 70 {
            return Some(a);
        }
        let signed = |x: Self| if x.neg { -(x.m as i128) } else { x.m as i128 };
        let m = (signed(a) << d) + signed(b);
        Self {
            neg: m < 0,
            m: m.unsigned_abs(),
            e: b.e,
        }
        .rn()
    }
}
fn predict(x: u32, n: usize, g: Binary, d: Binary) -> Option<u32> {
    let gain = if d.m == 0 {
        g
    } else {
        g.add(d.mul(Binary {
            neg: false,
            m: n as u128,
            e: 0,
        })?)?
    };
    Some(Binary::from(x as u64, 23)?.mul(gain)?.pack(23)? as u32)
}
fn integer(u: u32) -> i32 {
    let mag = u & 0x7fffffff;
    if mag > 0x7f800000 {
        return 0;
    }
    let v = if mag >= 0x3f800000 {
        1 << 23
    } else {
        let exp = mag >> 23;
        rounded(
            ((mag & 0x7fffff) | (((exp != 0) as u32) << 23)) as u128,
            127 - exp.max(1) as i32,
        ) as i32
    };
    if u >> 31 != 0 { -v } else { v.min(8388607) }
}
const GROUP: u32 = 0x34000000;
const ZERO: u32 = 0x33800000;
fn range(i: i32) -> (u32, u32) {
    if i == 0 {
        return (0, GROUP * 2);
    }
    let k = i.unsigned_abs();
    let edge = |n: u32| {
        let top = n.ilog2();
        ((top + 103) << 23) | ((n << (23 - top)) & 0x7fffff)
    };
    let lo = edge(2 * k - 1) + (k & 1);
    let hi = if k == 8388608 || i == 8388607 {
        0x7f800000
    } else {
        edge(2 * k + 1) - (k & 1)
    };
    (lo | ((i as u32) & 0x80000000), hi - lo + 1)
}
fn rank(u: u32, i: i32, lo: u32) -> u32 {
    if i != 0 {
        return u - lo;
    }
    let mag = u & 0x7fffffff;
    (u >> 31) * GROUP
        + if mag <= ZERO {
            mag
        } else {
            mag - 0x7f800000 + ZERO
        }
}
fn unrank(r: u32, i: i32, lo: u32) -> u32 {
    if i != 0 {
        return lo + r;
    }
    let m = r % GROUP;
    ((r / GROUP) << 31) | if m <= ZERO { m } else { m - ZERO + 0x7f800000 }
}
fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (x, rest) = b.split_at_checked(n).context("short fdelta")?;
    *b = rest;
    Ok(x)
}
fn word(b: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(take(b, 4)?.try_into()?))
}
fn param(b: &mut &[u8]) -> Result<Binary> {
    Binary::from(u64::from_le_bytes(take(b, 8)?.try_into()?), 52).context("nonfinite gain")
}
fn position(b: &mut &[u8]) -> Result<u64> {
    let mut d = 0;
    for j in 0..5 {
        let x = take(b, 1)?[0];
        d |= ((x & 127) as u64) << (7 * j);
        if x < 128 {
            ensure!(j == 0 || x != 0, "nonminimal ULEB128");
            return Ok(d);
        }
    }
    bail!("long ULEB128")
}
fn words(b: &[u8]) -> impl Iterator<Item = u32> + '_ {
    b.as_chunks::<4>().0.iter().copied().map(u32::from_le_bytes)
}
fn gain(mut b: &[u8], src: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let g = param(&mut b)?;
    let d = param(&mut b)?;
    let count = word(&mut b)? as usize;
    ensure!(
        count <= src.len() / 4 && count <= b.len() / 5,
        "invalid exception count"
    );
    let size = b.len() - 4 * count;
    let mut positions = take(&mut b, size)?;
    let mut it = words(src).enumerate();
    let mut next = 0u64;
    for _ in 0..count {
        next += position(&mut positions)?;
        ensure!(next < (src.len() / 4) as u64, "exception out of range");
        for (j, x) in it.by_ref() {
            let p = predict(x, j, g, d);
            if j as u64 == next {
                let y = word(&mut b)?;
                ensure!(p != Some(y), "redundant gain exception");
                out.extend(y.to_le_bytes());
                break;
            }
            out.extend(p.context("missing gain exception")?.to_le_bytes());
        }
        next += 1;
    }
    for (j, x) in it {
        out.extend(
            predict(x, j, g, d)
                .context("missing gain exception")?
                .to_le_bytes(),
        );
    }
    ensure!(positions.is_empty(), "extra position data");
    Ok(())
}

fn split(mut b: &[u8], src: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let size = word(&mut b)? as usize;
    let body = take(&mut b, size)?;
    let base: Vec<_> = words(src).map(integer).collect();
    let values = delta::apply(delta::header(body)?, body, &base, &[])?;
    ensure!(values.len() == base.len(), "wrong split length");
    let mut buf = 0u64;
    let mut bits = 0;
    for i in values {
        ensure!((-8388608..8388608).contains(&i), "invalid split integer");
        let (lo, w) = range(i);
        let n = w.ilog2();
        let cut = (2 << n) - w;
        let mut read = |n: u32| -> Result<u32> {
            while bits < n {
                buf = (buf << 8) | take(&mut b, 1)?[0] as u64;
                bits += 8;
            }
            bits -= n;
            Ok(((buf >> bits) & ((1 << n) - 1)) as u32)
        };
        let r = read(n)?;
        let r = if r < cut { r } else { 2 * r + read(1)? - cut };
        let u = unrank(r, i, lo);
        ensure!(integer(u) == i, "invalid split rank");
        out.extend(u.to_le_bytes());
    }
    ensure!(
        b.is_empty() && buf & ((1 << bits) - 1) == 0,
        "bad rank padding"
    );
    Ok(())
}
pub(super) fn decode(mut body: &[u8], base: &Object, n: usize) -> Result<Vec<u8>> {
    ensure!(
        base.kind == "pcm" && base.data.starts_with(&[b'f', 32]) && base.data.len() == 10 + 4 * n,
        "invalid fdelta base"
    );
    ensure!(take(&mut body, 4)? == b"SFD1", "bad fdelta magic");
    let flag = take(&mut body, 1)?[0];
    let len = word(&mut body)? as usize;
    let decoded;
    let mut b = match flag {
        0 => body,
        1 => {
            decoded = decompress(body, &[], len as u64)?;
            &decoded[..]
        }
        _ => bail!("unknown fdelta flag"),
    };
    ensure!(b.len() == len, "wrong decoded length");
    let count = word(&mut b)? as usize;
    ensure!((1..=n.min(65536)).contains(&count), "bad segment count");
    let mut src = &base.data[10..];
    let mut out = pcm(b'f', 32, n)?;
    for _ in 0..count {
        let mode = take(&mut b, 1)?[0];
        let size = word(&mut b)? as usize;
        ensure!(size > 0 && size <= src.len() / 4, "bad segment length");
        let x = take(&mut src, size * 4)?;
        let l = word(&mut b)? as usize;
        let payload = take(&mut b, l)?;
        match mode {
            0 if l == 0 => out.extend(x),
            1 => gain(payload, x, &mut out)?,
            2 => split(payload, x, &mut out)?,
            3 if l == x.len() => out.extend(payload),
            _ => bail!("invalid fdelta segment {mode}"),
        }
    }
    ensure!(b.is_empty() && src.is_empty(), "wrong fdelta length");
    Ok(out)
}
fn ranks(dst: &[u8], out: &mut Vec<u8>) {
    let mut buf = 0u64;
    let mut bits = 0;
    for y in words(dst) {
        let i = integer(y);
        let (lo, w) = range(i);
        let r = rank(y, i, lo);
        let n = w.ilog2();
        let cut = (2 << n) - w;
        let (r, n) = if r < cut { (r, n) } else { (r + cut, n + 1) };
        buf = (buf << n) | r as u64;
        bits += n;
        while bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8)
        }
    }
    if bits > 0 {
        out.push((buf << (8 - bits)) as u8)
    }
}
fn segment(out: &mut Vec<u8>, mode: u8, n: usize, b: &[u8]) -> Result<()> {
    out.push(mode);
    out.extend((n as u32).to_le_bytes());
    out.extend(u32::try_from(b.len())?.to_le_bytes());
    out.extend(b);
    Ok(())
}
fn record(id: &str, depth: u8, n: usize, data: Vec<u8>) -> Result<Vec<u8>> {
    let zip = zstd::bulk::compress(&data, 3)?;
    let mut body = b"SFD1".to_vec();
    let small = zip.len() < data.len();
    body.push(small as u8);
    body.extend(u32::try_from(data.len())?.to_le_bytes());
    body.extend(if small { zip } else { data });
    pack(
        json!({"type":"pcm","p":{"base":id,"n":n,"depth":depth},"deps":[id],"enc":"fdelta"}),
        body,
    )
}
fn exceptions(x: &[u8], y: &[u8], g: f64, d: f64, limit: usize) -> Option<Vec<u8>> {
    let mut b = g.to_le_bytes().to_vec();
    b.extend(d.to_le_bytes());
    b.extend([0; 4]);
    let (g, d) = (
        Binary::from(g.to_bits(), 52)?,
        Binary::from(d.to_bits(), 52)?,
    );
    let mut raw = Vec::new();
    let mut prev = 0;
    for (j, (x, y)) in words(x).zip(words(y)).enumerate() {
        if predict(x, j, g, d) != Some(y) {
            let mut skip = j - prev;
            prev = j + 1;
            while skip >= 128 {
                b.push(skip as u8 | 128);
                skip >>= 7
            }
            b.push(skip as u8);
            raw.extend(y.to_le_bytes());
            if b.len() + raw.len() >= limit {
                return None;
            }
        }
    }
    b[16..20].copy_from_slice(&((raw.len() / 4) as u32).to_le_bytes());
    b.extend(raw);
    Some(b)
}
// Intersect the rounding intervals, then check the candidate using the
// integer predictor. Midpoint ties and double rounding need no heuristics.
fn intersection(x: &[u8], y: &[u8]) -> Option<f64> {
    let (mut lo, mut hi) = (f64::NEG_INFINITY, f64::INFINITY);
    for (a, b) in words(x).zip(words(y)) {
        let a = f32::from_bits(a) as f64;
        let b = f32::from_bits(b);
        if a == 0. || !a.is_finite() || !b.is_finite() {
            continue;
        }
        let u = (b.next_down() as f64 + b as f64) / (2. * a);
        let v = (b.next_up() as f64 + b as f64) / (2. * a);
        lo = lo.max(u.min(v));
        hi = hi.min(u.max(v));
        if lo > hi {
            return None;
        }
    }
    Some((lo + hi) * 0.5)
}
fn fit(x: &[u8], y: &[u8]) -> Option<Vec<u8>> {
    let mut ratios: Vec<_> = words(x)
        .zip(words(y))
        .enumerate()
        .step_by((x.len() / 2048).max(1))
        .filter_map(|(j, (a, b))| {
            let q = f32::from_bits(b) as f64 / f32::from_bits(a) as f64;
            q.is_finite().then_some((j as f64, q))
        })
        .collect();
    let n = ratios.len() as f64;
    if n == 0. {
        return None;
    }
    let mx = ratios.iter().map(|r| r.0).sum::<f64>() / n;
    let my = ratios.iter().map(|r| r.1).sum::<f64>() / n;
    let slope = ratios
        .iter()
        .map(|&(i, q)| (i - mx) * (q - my))
        .sum::<f64>()
        / ratios.iter().map(|r| (r.0 - mx).powi(2)).sum::<f64>();
    ratios.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
    let med = ratios[ratios.len() / 2].1;
    if let Some(g) = intersection(x, y)
        && let Some(b) = exceptions(x, y, g, 0., 21)
    {
        return Some(b);
    }
    let mut best = None;
    for (g, d) in [
        (1., 0.),
        (med as f32 as f64, 0.),
        (med, 0.),
        (my - slope * mx, slope),
    ] {
        let limit = best.as_ref().map_or(x.len(), Vec::len);
        if limit <= 20 {
            break;
        }
        if let Some(b) = exceptions(x, y, g, d, limit) {
            best = Some(b)
        }
    }
    best
}
pub(crate) fn encode(id: &str, old: &Object, data: &[u8], max: bool) -> Result<Option<Vec<u8>>> {
    let (x, y) = (&old.data[10..], &data[10..]);
    let n = x.len() / 4;
    let wrap = |v| record(id, old.depth + 1, n, v);
    let mut best = None;
    for size in [x.len(), 16384] {
        if size == 16384 && x.len() <= size && best.is_some() {
            break;
        }
        let count = x.len().div_ceil(size);
        if count > 65536 {
            continue;
        }
        let mut v = (count as u32).to_le_bytes().to_vec();
        for (a, b) in x.chunks(size).zip(y.chunks(size)) {
            let len = a.len() / 4;
            if a == b {
                segment(&mut v, 0, len, &[])?
            } else if let Some(p) = fit(a, b) {
                segment(&mut v, 1, len, &p)?
            } else {
                segment(&mut v, 3, len, b)?
            }
        }
        let r = wrap(v)?;
        if best.as_ref().is_none_or(|b: &Vec<u8>| r.len() < b.len()) {
            best = Some(r)
        }
        if best.as_ref().is_some_and(|b| b.len() < n / 16) {
            return Ok(best);
        }
    }
    let layer = |b: &[u8]| words(b).map(integer).collect::<Vec<_>>();
    if let Some(rec) =
        crate::object::best_pcm_delta(&json!({}), json!({}), &[], &layer(x), &layer(y), max)?
    {
        let diff = &rec[10..]; // SRO1 plus the two-byte empty JSON header
        let mut p = (diff.len() as u32).to_le_bytes().to_vec();
        p.extend(diff);
        ranks(y, &mut p);
        let mut v = 1u32.to_le_bytes().to_vec();
        segment(&mut v, 2, n, &p)?;
        let r = wrap(v)?;
        if best.as_ref().is_none_or(|b| r.len() < b.len()) {
            best = Some(r)
        }
    }
    Ok(best)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn integer_predictor_and_rank_boundaries() {
        let mut seed = 37u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for u in [
            0,
            1,
            0x80000000,
            0x7fffffff,
            0xffffffff,
            0x7f800000,
            0xff800000,
            ZERO,
            ZERO + 1,
            0xbf800000,
        ]
        .into_iter()
        .chain((0..100000).map(|_| next() as u32))
        {
            let i = integer(u);
            let (lo, w) = range(i);
            let r = rank(u, i, lo);
            assert!(r < w);
            assert_eq!(unrank(r, i, lo), u);
        }
        for j in 0..50000 {
            let u = next() as u32;
            let g = f64::from_bits(next());
            let d = f64::from_bits(next());
            if !g.is_finite() || !d.is_finite() {
                continue;
            }
            let t = (j as f64) * d;
            let p = (f32::from_bits(u) as f64 * if d == 0. { g } else { g + t }) as f32;
            assert_eq!(
                predict(
                    u,
                    j,
                    Binary::from(g.to_bits(), 52).unwrap(),
                    Binary::from(d.to_bits(), 52).unwrap()
                ),
                p.is_finite().then(|| p.to_bits())
            );
        }
    }
}
