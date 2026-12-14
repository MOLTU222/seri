use anyhow::Result;
use seri::{codec, object};

fn pcm(values: &[i32]) -> Vec<u8> {
    let mut bytes = vec![b'i', 24];
    bytes.extend((values.len() as u64).to_le_bytes());
    bytes.extend(values.iter().flat_map(|x| x.to_le_bytes()));
    bytes
}

#[test]
fn arx_and_gain_arx_written_and_verified() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let mut rng = 11_u32;
    let original: Vec<_> = (0..48000)
        .map(|_| {
            rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
            (rng as i32) >> 11
        })
        .collect();
    let mut y = 0;
    let filtered: Vec<_> = original
        .iter()
        .map(|x| {
            y = (3 * x + y + 2) >> 2;
            y
        })
        .collect();
    let faded: Vec<_> = filtered
        .iter()
        .enumerate()
        .map(|(i, &v)| (i as i64 * i64::from(v) / filtered.len() as i64) as i32)
        .collect();
    let base = object::put(dir, "pcm", &pcm(&original))?;
    for (samples, model) in [(&filtered, 2), (&faded, 3)] {
        let data = pcm(samples);
        let policy = object::Policy {
            max_depth: 8,
            try_gain: model == 3,
        };
        let key = object::store(dir, "pcm", &data, Some(&base), policy)?;
        assert_eq!(codec::read(dir, &key)?.data, data);
        let record = std::fs::read(object::path(dir, &key))?;
        let len = u32::from_le_bytes(record[4..8].try_into()?) as usize;
        let diff = &record[len + 8..];
        assert_eq!(&diff[..4], b"SRD1");
        let size = u32::from_le_bytes(diff[4..8].try_into()?) as usize;
        let h = object::parse(&zstd::bulk::decompress(&diff[20..20 + size], 1 << 20)?)?;
        assert_eq!(h["ops"][0]["m"], model);
    }
    Ok(())
}

#[test]
fn polynomial_soft_clip_written_and_verified() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut state = 733_u32;
    let original: Vec<_> = (0..48000)
        .map(|_| {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            (state as i32) >> 9
        })
        .collect();
    let clipped: Vec<_> = original
        .iter()
        .map(|&x| ((3. * f64::from(x) / 8388608.).tanh() * 4194304.).round() as i32)
        .collect();
    let base = object::put(tmp.path(), "pcm", &pcm(&original))?;
    let data = pcm(&clipped);
    let key = object::store(
        tmp.path(),
        "pcm",
        &data,
        Some(&base),
        object::Policy {
            max_depth: 8,
            try_gain: false,
        },
    )?;
    assert_eq!(codec::read(tmp.path(), &key)?.data, data);
    let record = std::fs::read(object::path(tmp.path(), &key))?;
    let len = u32::from_le_bytes(record[4..8].try_into()?) as usize;
    let diff = &record[len + 8..];
    assert_eq!(&diff[..4], b"SRD1");
    let size = u32::from_le_bytes(diff[4..8].try_into()?) as usize;
    let h = object::parse(&zstd::bulk::decompress(&diff[20..20 + size], 1 << 20)?)?;
    assert_eq!(h["ops"][0]["m"], 7);
    assert!(h["ops"][0].get("src").is_none());
    Ok(())
}

#[test]
fn delta_candidates_must_be_smaller_and_exact() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let mut rng = 7_u32;
    let mut pcm = vec![b'i', 24];
    let n = 32768_u64;
    pcm.extend(n.to_le_bytes());
    for _ in 0..n {
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        pcm.extend((((rng as i32) >> 9) * 2).to_le_bytes());
    }
    let base = object::put(dir, "pcm", &pcm)?;
    let mut quiet = pcm.clone();
    for word in quiet[10..].as_chunks_mut::<4>().0 {
        *word = (i32::from_le_bytes(*word) / 2).to_le_bytes();
    }
    let policy = object::Policy {
        max_depth: 1,
        try_gain: true,
    };
    let id = object::store(dir, "pcm", &quiet, Some(&base), policy)?;
    let o = codec::read(dir, &id)?;
    assert_eq!(o.depth, 1);
    assert_eq!(o.data, quiet);
    assert!(object::path(dir, &id).metadata()?.len() < 1024);
    quiet[10] ^= 1;
    let next = object::store(dir, "pcm", &quiet, Some(&id), policy)?;
    assert_eq!(codec::read(dir, &next)?.depth, 0);
    let dict = object::put(dir, "blob", &pcm)?;
    pcm[22] ^= 0x40;
    let key = object::store(dir, "blob", &pcm, Some(&dict), policy)?;
    let blob = codec::read(dir, &key)?;
    assert_eq!(blob.deps, [dict]);
    assert_eq!(blob.data, pcm);
    Ok(())
}
