//! Preserve edits made during a merge and select merge bases by ancestry.
use std::{fs, path::Path, process::Command};

fn run(root: &Path, args: &[&str], success: bool) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_seri"))
        .current_dir(root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .args(args)
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    assert_eq!(out.status.success(), success, "seri {args:?}: {report}");
    assert!(!report.contains("panicked"), "{report}");
    report
}

fn ok(root: &Path, args: &[&str]) {
    run(root, args, true);
}

fn record(root: &Path, path: &str, text: &str) {
    fs::write(root.join(path), text).unwrap();
    ok(root, &["add", path]);
    ok(root, &["commit", "-m", path]);
}

fn start(root: &Path) {
    ok(root, &["init"]);
    ok(root, &["config", "user.name", "Test"]);
    fs::write(root.join("voice"), "original").unwrap();
    ok(root, &["add", "voice"]);
    record(root, "mix", "A");
}

fn conflict(root: &Path) {
    start(root);
    ok(root, &["switch", "-c", "alternate"]);
    record(root, "mix", "alternate");
    ok(root, &["switch", "main"]);
    record(root, "mix", "main");
    assert!(run(root, &["merge", "alternate"], false).contains("CONFLICT"));
}

#[test]
fn abort_preserves_unrelated_staged_and_unstaged_edits() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    conflict(root);
    fs::write(root.join("voice"), "edited").unwrap();
    fs::write(root.join("notes"), "new").unwrap();
    ok(root, &["add", "notes"]);
    ok(root, &["merge", "--abort"]);
    assert_eq!(fs::read(root.join("voice")).unwrap(), b"edited");
    assert_eq!(fs::read(root.join("mix")).unwrap(), b"main");
    assert!(!root.join("mix~alternate").exists());
    assert!(!root.join(".seri/MERGE_STATE").exists());
    assert!(run(root, &["diff", "--cached"], true).contains("notes"));
    assert!(run(root, &["diff"], true).contains("voice"));
    ok(root, &["fsck"]);
}

#[test]
fn abort_refuses_a_new_edit_but_accepts_a_known_resolution() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    conflict(root);
    let index = root.join(".seri/index");
    let before = fs::read(&index).unwrap();
    fs::write(root.join("mix"), "post").unwrap();
    assert!(run(root, &["merge", "--abort"], false).contains("local changes"));
    assert_eq!(fs::read(&index).unwrap(), before);
    assert_eq!(fs::read(root.join("mix")).unwrap(), b"post");
    assert!(root.join("mix~alternate").exists());
    assert!(root.join(".seri/MERGE_HEAD").exists());
    fs::rename(root.join("mix"), root.join("saved")).unwrap();
    ok(root, &["checkout", "--theirs", "mix"]);
    ok(root, &["merge", "--abort"]);
    assert_eq!(fs::read(root.join("mix")).unwrap(), b"main");
    assert_eq!(fs::read(root.join("saved")).unwrap(), b"post");
}

#[test]
fn abort_refuses_edits_to_auto_merged_paths_before_writing_any_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    start(root);
    ok(root, &["switch", "-c", "alternate"]);
    fs::write(root.join("addition"), "added").unwrap();
    ok(root, &["add", "addition"]);
    record(root, "mix", "B");
    ok(root, &["switch", "main"]);
    ok(root, &["merge", "--no-ff", "--no-commit", "alternate"]);
    fs::write(root.join("mix"), "C").unwrap();
    assert!(run(root, &["merge", "--abort"], false).contains("local changes"));
    ok(root, &["add", "mix"]);
    assert!(run(root, &["merge", "--abort"], false).contains("staged changes"));
    assert_eq!(fs::read(root.join("mix")).unwrap(), b"C");
    assert_eq!(fs::read(root.join("addition")).unwrap(), b"added");
    ok(root, &["commit", "-m", "keep edits"]);
    assert!(!root.join(".seri/MERGE_STATE").exists());
}

#[test]
fn abort_can_reconstruct_a_merge_started_by_an_older_client() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    conflict(root);
    fs::remove_file(root.join(".seri/MERGE_STATE")).unwrap();
    fs::write(root.join("voice"), "edited").unwrap();
    ok(root, &["merge", "--abort"]);
    assert_eq!(fs::read(root.join("voice")).unwrap(), b"edited");
    assert!(!root.join("mix~alternate").exists());
}

#[test]
fn prefer_a_better_common_ancestor_even_when_it_is_more_edges_away() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    start(root);
    ok(root, &["branch", "early"]);
    record(root, "mix", "B");
    ok(root, &["branch", "revert"]);
    record(root, "x", "X");
    record(root, "y", "Y");
    ok(root, &["switch", "early"]);
    record(root, "z", "Z");
    ok(root, &["merge", "main"]);
    ok(root, &["switch", "revert"]);
    record(root, "mix", "A");
    ok(root, &["switch", "early"]);
    ok(root, &["merge", "revert"]);
    assert_eq!(fs::read(root.join("mix")).unwrap(), b"A");
    ok(root, &["fsck"]);
}

#[test]
fn refuse_an_ambiguous_criss_cross_without_changing_the_checkout() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    start(root);
    ok(root, &["branch", "side"]);
    record(root, "left", "L");
    ok(root, &["branch", "left-base"]);
    ok(root, &["switch", "side"]);
    record(root, "right", "R");
    ok(root, &["switch", "main"]);
    ok(root, &["merge", "side"]);
    ok(root, &["switch", "side"]);
    ok(root, &["merge", "left-base"]);
    let head = root.join(".seri/refs/heads/side");
    let before = fs::read(&head).unwrap();
    assert!(run(root, &["merge", "main"], false).contains("multiple merge bases"));
    assert_eq!(fs::read(head).unwrap(), before);
    assert!(!root.join(".seri/MERGE_HEAD").exists());
    ok(root, &["fsck"]);
}
