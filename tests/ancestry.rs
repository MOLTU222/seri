//! A different commit may reuse the same PCM ID via a different history.
use anyhow::Result;
use seri::{codec, object};
use std::{fs, path::Path, process::Command};

fn run(root: &Path, args: &[&str]) -> Result<()> {
    let result = Command::new(env!("CARGO_BIN_EXE_seri"))
        .current_dir(root)
        .env("USERPROFILE", root)
        .env("HOME", root)
        .args(args)
        .output()?;
    anyhow::ensure!(
        result.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

fn pcm(dir: &Path) -> Result<String> {
    let index = object::parse_file(&fs::read(dir.join("index"))?)?;
    let id = index["entries"]["take.wav"]["id"].as_str().unwrap();
    let desc = object::parse(&codec::read(dir, id)?.data)?;
    Ok(desc["blocks"][0][0].as_str().unwrap().into())
}

#[test]
fn staging_and_reuse_do_not_export_unrelated_pcm() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let dir = &root.join(".seri");
    let path = root.join("take.wav");
    let cli = |args: &[&str]| run(root, args);
    cli(&["init"])?;
    cli(&["config", "user.name", "Test"])?;
    cli(&["commit", "--allow-empty", "-m", "root"])?;
    cli(&["switch", "-c", "private"])?;

    let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
    wav.extend(48000_u32.to_le_bytes());
    wav.extend(96000_u32.to_le_bytes());
    wav.extend(b"\x02\0\x10\0data");
    wav.extend(96000_u32.to_le_bytes());
    let mut rng = 1_u32;
    for _ in 0..48000 {
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        wav.extend(((rng >> 16) as u16).to_le_bytes());
    }
    let size = wav.len() as u32 - 8;
    wav[4..8].copy_from_slice(&size.to_le_bytes());
    fs::write(&path, &wav)?;
    cli(&["add", "."])?;
    cli(&["commit", "-m", "private base"])?;
    let secret = pcm(dir)?;
    wav[444] ^= 1;
    fs::write(&path, &wav)?;
    cli(&["commit", "-am", "private edit"])?;
    let edit = pcm(dir)?;
    assert_eq!(codec::read(dir, &edit)?.deps, std::slice::from_ref(&secret));

    // Independently import the final bytes on main. The PCM ID is already
    // present, but the earlier private take must not go to a fresh remote.
    cli(&["switch", "main"])?;
    fs::write(&path, &wav)?;
    cli(&["add", "."])?;
    cli(&["commit", "-m", "independent take"])?;
    assert_eq!(pcm(dir)?, edit);
    assert!(codec::read(dir, &edit)?.deps.is_empty());

    // Two consecutive adds must reference the committed version, never the
    // intermediate staged file.
    wav[544] ^= 1;
    fs::write(&path, &wav)?;
    cli(&["add", "."])?;
    let transient = pcm(dir)?;
    wav[644] ^= 1;
    fs::write(&path, &wav)?;
    cli(&["add", "."])?;
    assert_eq!(codec::read(dir, &pcm(dir)?)?.deps, [edit]);
    cli(&["commit", "-m", "new version"])?;
    cli(&["init", "--bare", "peer"])?;
    cli(&["remote", "add", "origin", "peer"])?;
    cli(&["push", "origin", "main"])?;
    for id in [&secret, &transient] {
        assert!(!object::path(&root.join("peer"), id).exists());
    }
    run(&root.join("peer"), &["fsck"])?;
    cli(&["fsck"])?;
    Ok(())
}
