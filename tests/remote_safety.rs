//! Local-only transfers. A short remote-tracking name is also a legal
//! branch or tag name and must never redirect the merge performed by pull.
use std::{fs, path::Path, process::Command};

fn run(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_seri"))
        .current_dir(dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .args(args)
        .output()
        .unwrap()
}

fn seri(dir: &Path, args: &[&str]) {
    let output = run(dir, args);
    assert!(
        output.status.success(),
        "seri {args:?}\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn record(dir: &Path, name: &str, bytes: &[u8]) {
    fs::write(dir.join(name), bytes).unwrap();
    seri(dir, &["add", name]);
    seri(dir, &["commit", "-m", name]);
}

fn upstream(root: &Path) -> std::path::PathBuf {
    let repo = root.join("src");
    seri(root, &["init", "src"]);
    seri(&repo, &["config", "user.name", "Upstream"]);
    record(&repo, "take", b"first");
    repo
}

fn tip(dir: &Path, name: &str) -> Vec<u8> {
    fs::read(dir.join(".seri/refs").join(name)).unwrap()
}

#[test]
fn pull_ignores_a_local_branch_with_the_tracking_name() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = upstream(root);
    seri(root, &["clone", "src", "dst"]);
    let dst = root.join("dst");
    let base = tip(&dst, "heads/main");
    seri(&dst, &["branch", "origin/main"]);
    record(&source, "take", b"second");
    seri(&dst, &["pull", "origin", "main"]);
    let fetched = tip(&source, "heads/main");
    assert_eq!(tip(&dst, "remotes/origin/main"), fetched);
    assert_eq!(tip(&dst, "heads/main"), fetched);
    assert_eq!(tip(&dst, "heads/origin/main"), base);
    assert_eq!(fs::read(dst.join("take")).unwrap(), b"second");
}

#[test]
fn pull_conflict_keeps_the_short_remote_side_label() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = upstream(root);
    seri(root, &["clone", "src", "dst"]);
    let dst = root.join("dst");
    seri(&dst, &["config", "user.name", "Local"]);
    seri(&dst, &["branch", "origin/main"]);
    record(&dst, "take", b"local");
    record(&source, "take", b"remote");
    let p = run(&dst, &["pull"]);
    assert!(!p.status.success());
    assert!(String::from_utf8_lossy(&p.stdout).contains("CONFLICT: take"));
    assert_eq!(fs::read(dst.join("take~origin+main")).unwrap(), b"remote");
    seri(&dst, &["checkout", "--theirs=origin/main", "take"]);
    assert_eq!(fs::read(dst.join("take")).unwrap(), b"remote");
    seri(&dst, &["commit", "-m", "resolve"]);
    seri(&dst, &["fsck"]);
}

#[test]
fn pull_merges_remote_changes_despite_a_shadowing_tag() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = upstream(root);
    seri(root, &["clone", "src", "dst"]);
    let dst = root.join("dst");
    let base = tip(&dst, "heads/main");
    seri(&dst, &["tag", "origin/main"]);
    seri(&dst, &["config", "user.name", "Local"]);
    record(&dst, "notes", b"local");
    record(&source, "take", b"second");
    seri(&dst, &["pull"]);
    assert_eq!(fs::read(dst.join("take")).unwrap(), b"second");
    assert_eq!(fs::read(dst.join("notes")).unwrap(), b"local");
    assert_eq!(tip(&dst, "tags/origin/main"), base);
    assert_eq!(tip(&dst, "remotes/origin/main"), tip(&source, "heads/main"));
    seri(&dst, &["fsck"]);
}

#[cfg(windows)]
#[test]
fn atomic_write_supports_long_temporary_and_final_names() {
    let tmp = tempfile::tempdir().unwrap();
    let mut parent = tmp.path().to_owned();
    for _ in 0..3 {
        parent.push("a".repeat(90));
    }
    let file = parent.join("index");
    seri::object::atomic(&file, b"one").unwrap();
    seri::object::atomic(&file, b"two").unwrap();
    assert_eq!(fs::read(file).unwrap(), b"two");
    assert_eq!(fs::read_dir(parent).unwrap().count(), 1);
}

#[cfg(windows)]
#[test]
fn clone_and_fetch_in_deep_directories() {
    use std::os::windows::ffi::OsStrExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = upstream(root);
    // The resulting user-facing path is short enough for Windows, but
    // staging + quarantine + an object ID takes the internal path past 260.
    let padding = 164usize.saturating_sub(root.as_os_str().encode_wide().count());
    let parent = root.join("d".repeat(padding.max(1)));
    fs::create_dir(&parent).unwrap();
    let existing = parent.join("empty");
    fs::create_dir(&existing).unwrap();
    seri(&parent, &["clone", "../src", "new"]);
    seri(&existing, &["clone", "../../src", "."]);
    record(&source, "take", b"second");
    for target in [parent.join("new"), existing] {
        assert_eq!(fs::read(target.join("take")).unwrap(), b"first");
        seri(&target, &["pull"]);
        assert_eq!(fs::read(target.join("take")).unwrap(), b"second");
        seri(&target, &["fsck"]);
    }
}
