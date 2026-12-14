//! Record boundary cases beyond the B.8 corpus.
use anyhow::Result;
use serde_json::{Value, json};
use seri::{codec, object};
use std::{fs, path::Path};

#[test]
fn integer_floats_and_exceptional_bits() -> Result<()> {
    let root = tempfile::tempdir()?;
    for (words, expected, scale) in [
        (
            vec![
                (-1.0f32).to_bits(),
                0,
                0.5f32.to_bits(),
                (1.0f32 / 32768.0).to_bits(),
            ],
            "f32int",
            15,
        ),
        (
            vec![0, (-1.0f32 / 8388608.0).to_bits(), 0x3f7ffffe],
            "f32int",
            23,
        ),
        (vec![0, 0x80000000], "planes", 0),
        (vec![0xff800001, 0x7fc00123, 0x7fffffff], "planes", 0),
        (vec![0xff800000, 0x7f800000, 1], "planes", 0),
    ] {
        let mut pcm = vec![b'f', 32];
        pcm.extend((words.len() as u64).to_le_bytes());
        for v in words {
            pcm.extend(v.to_le_bytes());
        }
        let record = codec::encode("pcm", &pcm)?;
        let n = u32::from_le_bytes(record[4..8].try_into()?) as usize;
        let header = object::parse(&record[8..8 + n])?;
        assert_eq!(header["enc"], expected);
        if scale != 0 {
            assert_eq!(header["p"]["s"], scale);
        }
        assert_eq!(codec::decode(root.path(), &record)?.data, pcm);
    }
    Ok(())
}

#[test]
fn bindelta_dictionary_is_raw_content() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut base = b"\x37\xa4\x30\xec".to_vec(); // formatted dictionary magic
    for x in 0..4096u32 {
        base.extend(x.to_le_bytes());
    }
    let key = object::put(root.path(), "blob", &base)?;
    let mut data = base.clone();
    data[9000] ^= 0x80;
    let record = codec::encode_bindelta(&key, &base, &data)?;
    assert!(record.len() < codec::encode("blob", &data)?.len());
    let result = codec::decode(root.path(), &record)?;
    assert_eq!(result.deps, [key]);
    assert_eq!(result.depth, 1);
    assert_eq!(result.data, data);
    Ok(())
}

fn frame(header: &[u8], body: &[u8]) -> Vec<u8> {
    let mut record = b"SRO1".to_vec();
    record.extend((header.len() as u32).to_le_bytes());
    record.extend(header);
    record.extend(body);
    record
}

fn decode(dir: &Path, h: Value, body: &[u8]) -> Result<codec::Object> {
    codec::decode(dir, &frame(&serde_json::to_vec(&h)?, body))
}

fn diff(head: Value, residual: &[i32]) -> Result<Vec<u8>> {
    let head = zstd::bulk::compress(&serde_json::to_vec(&head)?, 1)?;
    let r = if residual.is_empty() {
        Vec::new()
    } else {
        codec::encode_flac(residual)?
    };
    let mut d = b"SRD1".to_vec();
    for len in [head.len(), r.len(), 0, 0] {
        d.extend((len as u32).to_le_bytes());
    }
    d.extend(head);
    d.extend(r);
    Ok(d)
}

#[test]
fn zstd_framing_and_header_limits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let src = b"frame without a size";
    let z = zstd::stream::encode_all(&src[..], 1)?;
    assert!(matches!(
        zstd::zstd_safe::get_frame_content_size(&z),
        Ok(None)
    ));
    let mut h = br#"{"type":"blob","enc":"raw","p":{},"deps":[]}"#.to_vec();
    for end in 0..z.len() {
        assert!(codec::decode(dir.path(), &frame(&h, &z[..end])).is_err());
    }
    assert!(codec::decode(dir.path(), &frame(&h, &z.repeat(2))).is_err());
    h.resize(4 << 20, b' ');
    assert_eq!(codec::decode(dir.path(), &frame(&h, &z))?.data, src);
    h.push(b' ');
    assert!(codec::decode(dir.path(), &frame(&h, &z)).is_err());
    for bad in [
        r#"{"type":"blob","enc":"raw","p":{},"deps":[],"deps":[]}"#,
        r#"{"type":"blob","enc":"raw","p":{"n":0},"deps":[]}"#,
        r#"{"type":"blob","enc":"raw","p":[],"deps":[]}"#,
        r#"{"type":"blob","enc":"raw","p":{},"deps":[],"extra":true}"#,
    ] {
        assert!(codec::decode(dir.path(), &frame(bad.as_bytes(), &z)).is_err());
    }
    Ok(())
}

#[test]
fn keyframe_limits_and_empty_payloads() -> Result<()> {
    let root = tempfile::tempdir()?;
    let read = |enc: &str, p: Value, data: &[u8]| {
        decode(
            root.path(),
            json!({"type":"pcm","enc":enc,"p":p,"deps":[]}),
            data,
        )
    };
    assert_eq!(read("flac", json!({"bits":24,"n":0}), &[])?.data.len(), 10);
    assert_eq!(read("f32int", json!({"s":15,"n":0}), &[])?.data.len(), 10);
    assert!(read("flac", json!({"bits":25,"n":0}), &[]).is_err());
    assert!(read("f32int", json!({"s":16,"n":0}), &[]).is_err());
    let params = json!({"kind":"f","bits":32,"n":0});
    assert!(read("planes", params.clone(), &[]).is_err());
    assert_eq!(
        read("planes", params, &zstd::bulk::compress(&[], 1)?)?
            .data
            .len(),
        10
    );
    let data = zstd::bulk::compress(&[1, 0, 0, 0], 1)?;
    assert!(read("planes", json!({"kind":"i","bits":1,"n":1}), &data).is_err());
    assert!(read("planes", json!({"kind":"f","bits":16,"n":1}), &data).is_err());
    Ok(())
}

#[test]
fn pcm_sample_limit_precedes_payload_decoding() -> Result<()> {
    let root = tempfile::tempdir()?;
    let limit = i64::from(i32::MAX);
    // The empty payload lets us check the inclusive bound without allocating
    // gigabytes. Only an in-range count can reach the stream decoder.
    for (enc, params, stream_error) in [
        ("flac", json!({"bits":24}), "empty FLAC stream"),
        ("f32int", json!({"s":23}), "empty FLAC stream"),
        (
            "planes",
            json!({"kind":"i","bits":24}),
            "expected exactly one zstd frame",
        ),
    ] {
        let mut h = json!({"type":"pcm","enc":enc,"p":params,"deps":[]});
        h["p"]["n"] = json!(limit);
        assert_eq!(
            decode(root.path(), h.clone(), &[]).unwrap_err().to_string(),
            stream_error
        );
        h["p"]["n"] = json!(limit + 1);
        let err = decode(root.path(), h, &[]).unwrap_err();
        assert!(err.to_string().contains("outside"), "{enc}: {err}");
    }
    let mut raw = vec![b'i', 24];
    raw.extend((1_u64 << 31).to_le_bytes());
    let h = json!({"type":"pcm","enc":"raw","p":{},"deps":[]});
    let err = decode(root.path(), h, &zstd::bulk::compress(&raw, 1)?).unwrap_err();
    assert_eq!(err.to_string(), "invalid pcm length");
    Ok(())
}

#[test]
fn bindelta_chain_limits_and_base_type() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let header =
        |base: &str| json!({"type":"blob","enc":"bindelta","deps":[base],"p":{"base":base}});
    let wrong = object::put(dir.path(), "tree", br#"{"entries":[]}"#)?;
    assert!(decode(dir.path(), header(&wrong), &zstd::bulk::compress(b"x", 1)?).is_err());

    // Each frame happens to need no back-reference. The chain length and
    // dictionary type must nevertheless be checked before decompression.
    let mut base = object::put(
        dir.path(),
        "blob",
        b"\x37\xa4\x30\xecnot a formatted dictionary",
    )?;
    for x in 1..=65u8 {
        let next = object::id("blob", &[x]);
        let path = object::path(dir.path(), &next);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(
            path,
            frame(
                &serde_json::to_vec(&header(&base))?,
                &zstd::bulk::compress(&[x], 1)?,
            ),
        )?;
        base = next;
        match x {
            64 => assert_eq!(codec::read(dir.path(), &base)?.depth, 64),
            65 => assert!(codec::read(dir.path(), &base).is_err()),
            _ => {}
        }
    }
    Ok(())
}

#[test]
fn windows_and_copy_validation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let data = b"i\x18\x01\0\0\0\0\0\0\0\xff\xff\xff\xff";
    let base = object::put(dir, "pcm", data)?;
    let leaf = json!({"cat":[base,base],"off":1,"len":1});
    let mut header = json!({"type":"pcm","enc":"delta","deps":[base],"p":{"base":leaf,"hist":null,"depth":1,"bits":24}});
    let copy = json!({"t":"COPY","m":0,"b":0,"n":1});
    let body = diff(json!({"ops":[copy]}), &[0])?;
    for _ in 0..64 {
        let child = header["p"]["base"].take();
        let mut mix = json!({"mix":[leaf,null]});
        mix["mix"][1] = child;
        header["p"]["base"] = mix;
    }
    assert_eq!(decode(dir, header.clone(), &body)?.data, data);
    let child = header["p"]["base"].take();
    header["p"]["base"] = json!({"mix":[leaf,null]});
    header["p"]["base"]["mix"][1] = child;
    assert!(decode(dir, header.clone(), &body).is_err());
    header["p"]["base"] = leaf;
    header["deps"] = json!([base, base]);
    assert!(decode(dir, header.clone(), &body).is_err());
    header["deps"] = json!([base]);
    assert_eq!(
        decode(dir, header.clone(), &diff(json!({"ops":[]}), &[])?)?
            .data
            .len(),
        10
    );
    for (key, v) in [
        ("b", json!(48002)),
        ("n", json!(0)),
        ("m", json!(4)),
        ("src", json!(true)),
        ("src", json!(1)),
        ("K", json!(120)),
    ] {
        let mut op = copy.clone();
        op[key] = v;
        assert!(
            decode(dir, header.clone(), &diff(json!({"ops":[op]}), &[0])?).is_err(),
            "{key}"
        );
    }
    Ok(())
}
