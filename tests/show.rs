//! Verify the CLI's raw stdout bytes, as well as the checked -o path.
use seri::{codec::flac, object};
use std::{fs, path::Path, process::Command};

fn invoke(cwd: &Path, args: &[&str], code: i32) -> std::process::Output {
    let result = Command::new(env!("CARGO_BIN_EXE_seri"))
        .current_dir(cwd)
        .env("USERPROFILE", cwd)
        .env("HOME", cwd)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(code), "{args:?} {result:?}");
    if code == 0 {
        assert!(result.stderr.is_empty(), "{args:?} {result:?}");
    } else {
        assert!(result.stdout.is_empty(), "{args:?} {result:?}");
    }
    result
}

fn commit(dir: &Path) {
    for args in [
        &["init"][..],
        &["config", "user.name", "Test"],
        &["add", "."],
        &["commit", "-m", "original"],
        &["tag", "-m", "first release", "v1"],
    ] {
        invoke(dir, args, 0);
    }
}

fn media() -> Vec<(&'static str, Vec<u8>)> {
    let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
    wav.extend(48000_u32.to_le_bytes());
    wav.extend(96000_u32.to_le_bytes());
    wav.extend(b"\x02\0\x10\0data\x08\0\0\0\0\x80\x0d\x0a\0\0\xff\x7fJUNK\x04\0\0\0tail");
    let len = (wav.len() - 8) as u32;
    wav[4..8].copy_from_slice(&len.to_le_bytes());

    let mut aiff = b"FORM\0\0\0\0AIFFCOMM\0\0\0\x12\0\x01\0\0\0\x02\0\x18".to_vec();
    aiff.extend([0x40, 0x0e, 0xac, 0x44, 0, 0, 0, 0, 0, 0]);
    aiff.extend(b"SSND\0\0\0\x0e\0\0\0\0\0\0\0\0\x80\0\0\x7f\xff\xff");
    let len = (aiff.len() - 8) as u32;
    aiff[4..8].copy_from_slice(&len.to_be_bytes());

    let mut flac = flac::encode_audio(48000, 16, &[vec![32767, 0, -32768, 123]]).unwrap();
    // Include a padding block to ensure sample equivalence is exercised.
    flac[4] &= 127;
    flac.splice(42..42, [129, 0, 0, 1, 0]);
    vec![
        ("mix.wav", wav),
        ("take.aiff", aiff),
        ("take.flac", flac.clone()),
        ("stem.flac", flac),
        (
            "notes.txt",
            "録音\r\nline two\nno newline".as_bytes().to_vec(),
        ),
        ("bytes.bin", vec![255, 13, 10, 26, 128, 0]),
    ]
}

#[test]
fn historical_bytes_and_flac_samples_to_pipe_and_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join(".seriattributes"), b"stem.flac samples\n").unwrap();
    let files = media();
    for (name, original) in &files {
        fs::write(dir.join(name), original).unwrap();
    }
    commit(dir);
    let index: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join(".seri/index")).unwrap()).unwrap();
    for (name, _) in &files {
        let kind = if matches!(*name, "notes.txt" | "bytes.bin" | "take.flac") {
            "blob"
        } else {
            "audio"
        };
        assert_eq!(index["entries"][name]["kind"], kind);
        fs::write(dir.join(name), b"new version").unwrap();
    }
    invoke(dir, &["commit", "-am", "second"], 0);
    fs::write(dir.join("mix.wav"), b"staged edit").unwrap();
    invoke(dir, &["add", "mix.wav"], 0);
    fs::write(dir.join("mix.wav"), b"work edit").unwrap();
    let paths = [
        ".seri/index",
        ".seri/HEAD",
        ".seri/refs/heads/main",
        "mix.wav",
        "take.aiff",
        "take.flac",
        "notes.txt",
        "bytes.bin",
    ];
    let state = || paths.map(|p| fs::read(dir.join(p)).unwrap());
    let before = state();
    for (name, original) in files {
        let rev = format!("v1:{name}");
        let piped = invoke(dir, &["show", &rev], 0).stdout;
        let output = format!("old {name}");
        assert!(
            invoke(dir, &["show", &rev, "-o", &output], 0)
                .stdout
                .is_empty()
        );
        assert_eq!(piped, fs::read(dir.join(output)).unwrap());
        if name == "stem.flac" {
            assert_ne!(piped, original);
            assert_eq!(
                flac::decode_audio(&piped).unwrap(),
                flac::decode_audio(&original).unwrap()
            );
        } else {
            assert_eq!(object::sha256(&piped), object::sha256(&original));
        }
    }
    assert_eq!(state(), before);
}

#[test]
fn paths_from_subdirectory_and_failed_exports() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let sub = dir.join("stems");
    fs::create_dir(&sub).unwrap();
    fs::write(dir.join("note"), b"root").unwrap();
    fs::write(sub.join("note"), b"sub").unwrap();
    commit(dir);
    assert_eq!(invoke(&sub, &["show", "v1:note"], 0).stdout, b"root");
    assert_eq!(invoke(&sub, &["show", "v1:./note"], 0).stdout, b"sub");
    invoke(&sub, &["show", "--output=old", "HEAD:stems/note"], 0);
    assert_eq!(fs::read(sub.join("old")).unwrap(), b"sub");
    for (spec, msg) in [
        ("v1:gone", "path 'gone' does not exist in 'v1'"),
        ("absent:note", "invalid object name 'absent'."),
    ] {
        let error = invoke(dir, &["show", spec, "-o", "missing"], 128);
        assert_eq!(
            String::from_utf8(error.stderr).unwrap().trim(),
            format!("fatal: {msg}")
        );
        assert!(!dir.join("missing").exists());
    }
    invoke(dir, &["show", "v1", "-o", "missing"], 129);
    invoke(dir, &["show", "v1:note", "-o", "stems/old"], 128);
    invoke(dir, &["show", "v1:note", "-o", "stems/note"], 128);
    assert_eq!(fs::read(sub.join("old")).unwrap(), b"sub");
    assert_eq!(fs::read(sub.join("note")).unwrap(), b"sub");
    fs::remove_file(sub.join("note")).unwrap();
    invoke(dir, &["show", "v1:note", "-o", "stems/note"], 128);
    assert!(!sub.join("note").exists());
    invoke(dir, &["show", "v1:note", "-o", ".seri/refs/injected"], 128);
    assert!(!dir.join(".seri/refs/injected").exists());
}

#[test]
fn corrupt_file_does_not_escape_to_stdout_or_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("note"), b"hello").unwrap();
    commit(dir);
    let id = object::id("blob", b"hello");
    fs::write(object::path(&dir.join(".seri"), &id), b"bad record").unwrap();
    invoke(dir, &["show", "HEAD:note"], 128);
    invoke(dir, &["show", "HEAD:note", "-o", "result"], 128);
    assert!(!dir.join("result").exists());
    assert_eq!(fs::read(dir.join("note")).unwrap(), b"hello");
}
