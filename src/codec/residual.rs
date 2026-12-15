//! B.4 stores zigzag values as three separate little-endian byte planes.
use super::{MAX_ZSTD, decompress, encode_flac, flac};
use anyhow::{Result, ensure};
use serde_json::Value;

pub(super) fn decode(stream: &[u8], nr: usize, zstd: bool) -> Result<Vec<i32>> {
    if !zstd {
        return flac::mono(stream, nr);
    }
    let expected = 3 * nr as u64;
    ensure!(expected <= MAX_ZSTD, "residual stream too long");
    let planes = decompress(stream, &[], expected)?;
    ensure!(planes.len() as u64 == expected, "residual length mismatch");
    let mut values = Vec::new();
    values.try_reserve_exact(nr)?;
    for i in 0..nr {
        let z = i32::from_le_bytes([planes[i], planes[nr + i], planes[2 * nr + i], 0]);
        values.push((z >> 1) ^ -(z & 1));
    }
    Ok(values)
}

fn zigzag(values: &[i32]) -> Result<Vec<u8>> {
    let n = values.len();
    let mut planes = vec![0; n * 3];
    for (i, &r) in values.iter().enumerate() {
        ensure!(
            (-8388608..8388608).contains(&r),
            "residual outside signed 24 bits"
        );
        let r = i64::from(r);
        let z = ((r << 1) ^ (r >> 63)).to_le_bytes();
        planes[i] = z[0];
        planes[n + i] = z[1];
        planes[2 * n + i] = z[2];
    }
    Ok(planes)
}

pub(super) fn encode(head: &mut Value, values: &[i32]) -> Result<Vec<u8>> {
    if values.is_empty() {
        return Ok(Vec::new());
    }
    let flac = encode_flac(values)?;
    if 3 * values.len() as u64 <= MAX_ZSTD {
        let planes = zigzag(values)?;
        let mut frame = zstd::bulk::compress(&planes, 3)?;
        // EQ residuals often have repeated runs of very small values.
        // Reserve the slower second pass for promising ARX candidates.
        let model = head["ops"][0]["m"].as_i64();
        if matches!(model, Some(2 | 3 | 7)) && frame.len() < values.len() / 2 {
            let level = if model == Some(7) { 19 } else { 18 };
            let compact = zstd::bulk::compress(&planes, level)?;
            if compact.len() < frame.len() {
                frame = compact;
            }
        }
        if frame.len() < flac.len() {
            head["res"] = Value::from("zstd");
            return Ok(frame);
        }
    }
    Ok(flac)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn zigzag_extremes_and_single_frame() -> Result<()> {
        let v = [-8388608, -1, 0, 1, 8388607];
        let planes = zigzag(&v)?;
        assert_eq!(
            planes,
            [255, 1, 0, 2, 254, 255, 0, 0, 0, 255, 255, 0, 0, 0, 255]
        );
        let frame = zstd::stream::encode_all(&planes[..], 3)?;
        assert_eq!(decode(&frame, 5, true)?, v);
        assert!(decode(&frame, 4, true).is_err());
        assert!(decode(&frame, 6, true).is_err());
        assert!(decode(&frame[..frame.len() - 1], 5, true).is_err());
        let empty = zstd::bulk::compress(&[], 3)?;
        assert!(decode(&empty, 0, true)?.is_empty());
        assert!(decode(&[], 0, true).is_err());
        assert!(decode(&[&frame[..], &empty].concat(), 5, true).is_err());
        assert!(decode(&[&frame[..], &[0]].concat(), 5, true).is_err());
        Ok(())
    }

    #[test]
    fn smaller_stream_wins() -> Result<()> {
        for v in [vec![0; 96000], (0..96000).collect()] {
            let mut head = json!({});
            let stream = encode(&mut head, &v)?;
            let z = zstd::bulk::compress(&zigzag(&v)?, 3)?;
            let f = encode_flac(&v)?;
            assert_eq!(head["res"] == "zstd", z.len() < f.len());
            assert_eq!(stream.len(), z.len().min(f.len()));
            assert_eq!(decode(&stream, v.len(), head["res"] == "zstd")?, v);
        }
        Ok(())
    }
}
