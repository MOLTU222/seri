//! Keep the FLAC frame grid independent of the repository block grid.
use super::*;
use std::fs::File;

pub(super) fn decode_file(f: &mut (impl Read + Seek)) -> Result<(Format, File, usize)> {
    f.rewind()?;
    let mut header = [0; 26];
    f.read_exact(&mut header)?;

    // STREAMINFO stores bits-1 in bits 40..36.
    let bits = (((u64::from_be_bytes(header[18..].try_into()?) >> 36) & 31) + 1) as u8;
    ensure!(matches!(bits, 16 | 24), "unsupported FLAC depth");
    f.rewind()?;
    let mut file = tempfile::tempfile()?;
    let mut buf = Vec::new();
    let (rate, bits, channels, frames) = flac::stream(f, None, |row| {
        buf.clear();
        for i in 0..row[0].len() {
            for ch in row {
                buf.extend_from_slice(&ch[i].to_le_bytes()[..bits as usize / 8]);
            }
        }
        file.write_all(&buf)?;
        Ok(())
    })?;
    let format = Format {
        kind: Kind::Flac,
        sample: Sample::I,
        bits,
        channels,
        rate,
        prefix: None,
        payload: None,
        order: None,
    };
    ensure!(format.supported(), "unsupported FLAC");
    file.rewind()?;
    Ok((format, file, frames))
}
pub(super) fn restore(dir: &Path, a: &Audio<'_>, mut dst: impl Write) -> Result<String> {
    let fmt = a.format;
    let mut encoded = tempfile::tempfile()?;
    encoded.write_all(&flac::stream_header(
        fmt.rate,
        fmt.bits,
        fmt.channels,
        a.frames,
    ))?;
    let mut pending = vec![Vec::<i32>::new(); fmt.channels];
    let mut frame = 0;
    let mut count = 0;
    let mut original = Sha256::new();
    a.visit(dir, |row, n| {
        for i in 0..n {
            for (ch, pcm) in pending.iter_mut().zip(row) {
                let b = pcm.data[10 + i * 4..14 + i * 4].try_into()?;
                ch.push(i32::from_le_bytes(b));
                original.update(b);
            }
            count += 1;
            if pending[0].len() == 4096 || count == a.frames {
                let slices = pending.iter().map(Vec::as_slice).collect::<Vec<_>>();
                encoded.write_all(&flac::encode_frame(&slices, fmt.bits, frame))?;
                for ch in &mut pending {
                    ch.clear()
                }
                frame += 1;
            }
        }
        Ok(())
    })?;
    encoded.rewind()?;
    let mut check = Sha256::new();
    let (rate, bits, channels, frames) = flac::stream(&mut encoded, None, |row| {
        for i in 0..row[0].len() {
            for ch in row {
                check.update(ch[i].to_le_bytes())
            }
        }
        Ok(())
    })?;
    ensure!(
        (rate, bits, channels, frames) == (fmt.rate, fmt.bits, fmt.channels, a.frames)
            && check.finalize() == original.finalize(),
        "FLAC round trip mismatch"
    );
    encoded.rewind()?;
    let mut digest = Sha256::new();
    let mut buf = vec![0; 131072];
    loop {
        let n = encoded.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
        dst.write_all(&buf[..n])?;
    }
    Ok(hex::encode(digest.finalize()))
}
