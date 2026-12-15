//! Retention, namespace reuse, and errors after beginning a ref update.
use std::{fs, path::Path, process::Command};

fn run(root: &Path, args: &[&str], success: bool) -> String {
    let o = Command::new(env!("CARGO_BIN_EXE_seri"))
        .current_dir(root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        o.status.success(),
        success,
        "{args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap()
}
fn ok(root: &Path, args: &[&str]) -> String {
    run(root, args, true)
}
fn start(root: &Path) {
    ok(root, &["init"]);
    ok(root, &["config", "user.name", "Test"]);
    ok(root, &["commit", "--allow-empty", "-m", "base"]);
}

#[test]
fn branch_and_subbranch_can_reuse_names_without_losing_logs() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    start(d);
    for (first, second) in [("foo/bar", "foo"), ("mix", "mix/alt")] {
        ok(d, &["branch", first]);
        ok(d, &["branch", "-d", first]);
        ok(d, &["branch", second]);
        assert!(ok(d, &["reflog", first]).contains("deleted"));
        assert!(ok(d, &["reflog", second]).contains("created"));
        ok(d, &["gc", "--prune-now"]);
        ok(d, &["branch", "-d", second]);
        ok(d, &["branch", first]);
        assert!(ok(d, &["reflog", first]).contains("deleted"));
        ok(d, &["fsck"]);
    }
}

#[test]
fn log_write_failure_rolls_back_branch_creation_and_deletion() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    start(d);
    ok(d, &["branch", "original"]);
    let logs = d.join(".seri/logs/refs/heads");
    let saved = t.path().join("saved");
    fs::rename(&logs, &saved).unwrap();
    fs::write(&logs, b"blocked").unwrap();
    run(d, &["branch", "new"], false);
    assert!(!d.join(".seri/refs/heads/new").exists());
    run(d, &["branch", "-d", "original"], false);
    assert!(d.join(".seri/refs/heads/original").is_file());
    assert!(!d.join(".seri/transaction-v1").exists());
    fs::remove_file(&logs).unwrap();
    fs::rename(saved, logs).unwrap();
    ok(d, &["fsck"]);
}

#[test]
fn expanding_retention_after_prune_does_not_revive_removed_commits() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    start(d);
    ok(d, &["switch", "-c", "alt"]);
    ok(d, &["commit", "--allow-empty", "-m", "alternative"]);
    let id = fs::read_to_string(d.join(".seri/refs/heads/alt")).unwrap();
    let id = id.trim();
    let object = d.join(".seri/objects").join(&id[..2]).join(&id[2..]);
    ok(d, &["switch", "main"]);
    ok(d, &["branch", "-D", "alt"]);
    ok(d, &["gc", "--prune-now"]);
    assert!(object.exists());
    ok(d, &["config", "gc.reflogExpireDays", "0"]);
    ok(d, &["gc", "--prune-now"]);
    assert!(!object.exists());
    ok(d, &["config", "gc.reflogExpireDays", "90"]);
    ok(d, &["fsck"]);
    ok(d, &["gc"]);
    ok(d, &["fsck"]);
}

#[test]
fn initial_example_does_not_replace_existing_rules_or_pollute_status() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    let path = d.join(".seriignore");
    ok(d, &["init"]);
    assert!(fs::read_to_string(&path).unwrap().contains("*.reapeaks"));
    assert!(ok(d, &["status", "-s"]).is_empty());
    fs::write(&path, b"*.mine\n").unwrap();
    ok(d, &["init"]);
    assert_eq!(fs::read(&path).unwrap(), b"*.mine\n");
    assert!(ok(d, &["status", "-s"]).contains(".seriignore"));
    let other = tempfile::tempdir().unwrap();
    let existing = other.path().join(".seriignore");
    fs::write(&existing, b"custom\n").unwrap();
    ok(other.path(), &["init"]);
    assert_eq!(fs::read(existing).unwrap(), b"custom\n");
}

#[test]
fn first_pull_can_adopt_tracked_ignore_rules_but_preserves_local_edits() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    fs::create_dir(&src).unwrap();
    start(&src);
    fs::write(src.join(".seriignore"), b"*.upstream\n").unwrap();
    ok(&src, &["add", ".seriignore"]);
    ok(&src, &["commit", "-m", "shared rules"]);
    for (target, edited) in [("clean", false), ("edited", true)] {
        ok(t.path(), &["init", target]);
        let d = t.path().join(target);
        let rules = d.join(".seriignore");
        ok(&d, &["remote", "add", "origin", src.to_str().unwrap()]);
        if edited {
            fs::write(&rules, b"*.local\n").unwrap();
        }
        run(&d, &["pull", "origin", "main"], !edited);
        let expected = if edited { "*.local\n" } else { "*.upstream\n" };
        assert_eq!(fs::read_to_string(&rules).unwrap(), expected);
        ok(&d, &["fsck"]);
    }
}
