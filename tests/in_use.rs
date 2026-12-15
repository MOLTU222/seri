//! A different process (the test runner) keeps the WAVs readable but
//! denies deletion while the real CLI attempts a multi-file operation.
#![cfg(windows)]
#![forbid(unsafe_code)]

use std::fs::{self, File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;

fn run(root: &Path, args: &[&str], code: i32) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_seri"))
        .current_dir(root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .args(args)
        .output()
        .unwrap();
    let err = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(code), "{args:?}: {err}");
    err
}

const WAVS: [&str; 3] = ["a.wav", "mix.wav", "stem.wav"];

fn write_take(dir: &Path, value: i16) {
    // A mono PCM16 RIFF with a 256-sample data chunk.
    let mut wav = b"RIFF".to_vec();
    wav.extend(548u32.to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend(48000u32.to_le_bytes());
    wav.extend(96000u32.to_le_bytes());
    wav.extend(b"\x02\0\x10\0data");
    wav.extend(512u32.to_le_bytes());
    for _ in 0..256 {
        wav.extend(value.to_le_bytes());
    }
    for name in WAVS {
        fs::write(dir.join(name), &wav).unwrap();
    }
}

fn lock(dir: &Path) -> Vec<File> {
    WAVS[1..]
        .iter()
        .map(|name| {
            OpenOptions::new()
                .read(true)
                .share_mode(1 | 2)
                .open(dir.join(name))
                .unwrap()
        })
        .collect()
}

fn snapshot(dir: &Path) -> Vec<Vec<u8>> {
    let mut files: Vec<_> = WAVS.iter().map(|name| dir.join(name)).collect();
    files.extend(
        [
            "HEAD",
            "index",
            "refs/heads/main",
            "refs/heads/edited",
            "logs/HEAD",
            "logs/refs/heads/main",
            "logs/refs/heads/edited",
        ]
        .map(|n| dir.join(".seri").join(n)),
    );
    assert!(!dir.join(".seri/MERGE_HEAD").exists());
    assert!(!dir.join(".seri/MERGE_MSG").exists());
    files.iter().map(|path| fs::read(path).unwrap()).collect()
}

#[test]
fn open_recordings_block_writes_but_allow_add_and_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let ok = |args: &[&str]| {
        run(dir, args, 0);
    };
    ok(&["init"]);
    ok(&["config", "user.name", "Recorder"]);
    write_take(dir, 208);
    ok(&["add", "."]);
    ok(&["commit", "-m", "base"]);
    let base = fs::read(dir.join("mix.wav")).unwrap();
    ok(&["switch", "-c", "edited"]);
    write_take(dir, -603);
    let edited = fs::read(dir.join("mix.wav")).unwrap();
    let open = lock(dir);
    ok(&["add", "."]);
    ok(&["commit", "-am", "edit"]);
    drop(open);
    ok(&["switch", "main"]);

    let before = snapshot(dir);
    let open = lock(dir);
    for args in [
        &["switch", "edited"][..],
        &["checkout", "edited"],
        &["switch", "-c", "test", "edited"],
        &["restore", "--source=edited", "--staged", "--worktree", "."],
        &["checkout", "edited", "--", "."],
        &["merge", "edited"],
        &["rm", "a.wav", "mix.wav", "stem.wav"],
    ] {
        let err = run(dir, args, 1);
        assert!(
            err.starts_with("error: ") && err.contains("in use"),
            "{args:?}: {err}"
        );
        for name in &WAVS[1..] {
            assert!(err.contains(name), "{args:?}: {err}");
        }
        assert_eq!(snapshot(dir), before, "{args:?}");
        assert!(!dir.join(".seri/refs/heads/test").exists());
    }
    drop(open);
    ok(&["switch", "edited"]);
    assert_eq!(fs::read(dir.join("mix.wav")).unwrap(), edited);

    write_take(dir, 1070);
    let before = snapshot(dir);
    let open = lock(dir);
    let err = run(dir, &["restore", "."], 1);
    assert!(err.contains("mix.wav") && err.contains("stem.wav"), "{err}");
    assert_eq!(snapshot(dir), before);
    drop(open);
    ok(&["restore", "."]);
    for name in WAVS {
        assert_eq!(fs::read(dir.join(name)).unwrap(), edited);
    }
    ok(&["switch", "main"]);
    assert_eq!(fs::read(dir.join("a.wav")).unwrap(), base);
    ok(&["merge", "edited"]);
    ok(&["fsck"]);
}
