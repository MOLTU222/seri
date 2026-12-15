//! CLI regressions for path checkout, preserved timestamps and Git metadata.
use std::{fs, path::Path, process::Command};

fn invoke(dir: &Path, args: &[&str], success: bool) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_seri"))
        .current_dir(dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .args(args)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.success(), success, "{args:?} {err}");
    assert!(!err.contains("panicked"));
    String::from_utf8(output.stdout).unwrap()
}

fn run(dir: &Path, args: &[&str]) -> String {
    invoke(dir, args, true)
}

fn repository() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    run(tmp.path(), &["init"]);
    run(tmp.path(), &["config", "user.name", "Recorder"]);
    tmp
}

fn wav(sample: i16) -> Vec<u8> {
    let mut data = b"RIFF".to_vec();
    data.extend(548u32.to_le_bytes());
    data.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    data.extend(48000u32.to_le_bytes());
    data.extend(96000u32.to_le_bytes());
    data.extend(b"\x02\0\x10\0data");
    data.extend(512u32.to_le_bytes());
    data.extend(sample.to_le_bytes().repeat(256));
    data
}

#[test]
fn path_checkout_overlays_but_restore_removes_missing_files() {
    let tmp = repository();
    let d = tmp.path();
    let notes = d.join("notes");
    let mix = d.join("mix.wav");
    fs::write(&notes, "old").unwrap();
    run(d, &["add", "."]);
    run(d, &["commit", "-m", "base"]);
    fs::write(&notes, "new").unwrap();
    fs::write(&mix, wav(1)).unwrap();
    run(d, &["add", "."]);
    run(d, &["commit", "-m", "new take"]);
    fs::write(&mix, wav(2)).unwrap();
    run(d, &["add", "mix.wav"]);
    fs::write(&mix, wav(3)).unwrap();
    invoke(d, &["checkout", "HEAD~1", "--", "notes", "mix.wav"], false);
    assert_eq!(fs::read(&notes).unwrap(), b"new");
    for args in [
        &["checkout", "HEAD~1", "--", "."][..],
        &["checkout", "HEAD~1", "."],
    ] {
        run(d, args);
        assert_eq!(fs::read(&notes).unwrap(), b"old");
        assert_eq!(fs::read(&mix).unwrap(), wav(3));
        assert!(run(d, &["status", "-s"]).contains("MM mix.wav"));
        run(d, &["restore", "-s", "HEAD", "-SW", "notes"]);
    }
    run(d, &["restore", "mix.wav"]);
    assert_eq!(fs::read(&mix).unwrap(), wav(2));
    run(d, &["restore", "-s", "HEAD~1", "-SW", "."]);
    assert!(!mix.exists());
    assert!(run(d, &["status", "-s"]).contains("D  mix.wav"));
}

#[test]
fn same_size_and_timestamp_never_authorize_discarding_an_edit() {
    let tmp = repository();
    let d = tmp.path();
    let mix = d.join("mix.wav");
    let memo = d.join("memo");
    fs::write(&mix, wav(1)).unwrap();
    fs::write(&memo, "one").unwrap();
    run(d, &["add", "."]);
    run(d, &["commit", "-m", "base"]);
    run(d, &["branch", "early"]);
    fs::write(&mix, wav(2)).unwrap();
    run(d, &["commit", "-am", "second"]);
    for (path, data) in [(&mix, wav(3)), (&memo, b"two".to_vec())] {
        let stamp = fs::metadata(path).unwrap().modified().unwrap();
        fs::write(path, data).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), stamp);
    }
    let status = run(d, &["status", "-s"]);
    let diff = run(d, &["diff"]);
    for name in ["mix.wav", "memo"] {
        assert!(status.contains(name) && diff.contains(name));
        invoke(d, &["rm", name], false);
    }
    invoke(d, &["switch", "early"], false);
    assert_eq!(fs::read(&mix).unwrap(), wav(3));
    run(d, &["add", "."]);
    assert!(run(d, &["diff", "--cached"]).contains("mix.wav"));
    run(d, &["commit", "-m", "preserved"]);
    fs::remove_file(&mix).unwrap();
    run(d, &["restore", "mix.wav"]);
    assert_eq!(fs::read(mix).unwrap(), wav(3));
}

#[test]
fn git_admin_paths_are_protected_even_if_a_rule_includes_them() {
    let tmp = repository();
    let d = tmp.path();
    let ignore = d.join(".seriignore");
    assert!(fs::read_to_string(&ignore).unwrap().contains("*.reapeaks"));
    assert!(run(d, &["status", "-s"]).is_empty());
    let rules = b"!.git\n!.git/**\n";
    fs::write(&ignore, rules).unwrap();
    run(d, &["init"]);
    assert_eq!(fs::read(&ignore).unwrap(), rules);
    for name in [".git/config", "sub/.git", "x/.GIT/config"] {
        let path = d.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "private").unwrap();
        invoke(d, &["add", name], false);
    }
    run(d, &["add", "."]);
    let staged = run(d, &["diff", "--cached"]);
    assert!(staged.contains(".seriignore"));
    assert!(!staged.to_lowercase().contains(".git"));
    invoke(d, &["mv", ".seriignore", ".git/new"], false);
    assert!(!d.join(".git/new").exists());
}

#[test]
fn a_previously_tracked_git_path_can_only_be_untracked() {
    let tmp = repository();
    let d = tmp.path();
    let config = d.join(".git/config");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "local").unwrap();
    fs::write(d.join("old"), "former copy").unwrap();
    run(d, &["add", "old"]);
    // Simulate an index created before Git metadata was excluded.
    let file = d.join(".seri/index");
    let mut index: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let entries = index["entries"].as_object_mut().unwrap();
    let entry = entries.remove("old").unwrap();
    entries.insert(".git/config".into(), entry);
    fs::write(file, serde_json::to_vec(&index).unwrap()).unwrap();
    invoke(d, &["restore", ".git/config"], false);
    invoke(d, &["rm", "-f", ".git/config"], false);
    run(d, &["rm", "--cached", ".git/config"]);
    assert_eq!(fs::read(config).unwrap(), b"local");
}
