//! Extra CLI scenarios not exercised by the supplied acceptance scripts.
use std::{fs, path::Path, process::Command};

fn output(dir: &Path, args: &[&str], success: bool) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_seri"))
        .current_dir(dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        out.status.success(),
        success,
        "seri {args:?}\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stderr).contains("panicked"));
    String::from_utf8(out.stdout).unwrap()
}
fn ok(dir: &Path, args: &[&str]) {
    output(dir, args, true);
}
fn fail(dir: &Path, args: &[&str]) {
    output(dir, args, false);
}

fn start(dir: &Path) {
    ok(dir, &["init"]);
    ok(dir, &["config", "user.name", "Tester"]);
    fs::write(dir.join("memo.txt"), "base\n").unwrap();
    ok(dir, &["add", "."]);
    ok(dir, &["commit", "-m", "base"]);
}

#[test]
fn annotated_tag_history_is_valid_only_in_tag_logs() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    start(dir);
    ok(dir, &["tag", "-m", "annotated", "take"]);
    let tag = fs::read_to_string(dir.join(".seri/refs/tags/take")).unwrap();
    let head = fs::read_to_string(dir.join(".seri/refs/heads/main")).unwrap();
    let entry = fs::read_to_string(dir.join(".seri/logs/HEAD"))
        .unwrap()
        .replace(head.trim(), tag.trim());
    assert!(entry.contains(tag.trim()));
    let logs = dir.join(".seri/logs/refs/tags");
    fs::create_dir_all(&logs).unwrap();
    fs::write(logs.join("take"), &entry).unwrap();
    ok(dir, &["fsck"]);
    ok(dir, &["gc", "--prune-now"]);
    fs::write(dir.join(".seri/logs/refs/heads/main"), entry).unwrap();
    fail(dir, &["fsck"]);
}

#[test]
fn incompatible_repositories_are_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    start(dir);
    let cfg = dir.join(".seri/config");
    let initial = fs::read_to_string(&cfg).unwrap();
    assert!(initial.contains("[extensions]\n\tobjectformat = sha256\n"));
    let index = fs::read(dir.join(".seri/index")).unwrap();
    for change in [
        "[core]\nformat = 2\n",
        "[core]\nformat=2\nformat=1\n",
        "[core]\nformat=1\n[EXTENSIONS]\nnewThing=on\n",
        "[core]\nformat=1\n[extensions]\nOBJECTFORMAT=sha1\n",
        "[extensions]\nobjectformat=sha256\n",
    ] {
        fs::write(&cfg, change).unwrap();
        fail(dir, &["config", "user.name", "test"]);
        fail(dir, &["init"]);
        fail(dir, &["add", "memo.txt"]);
        assert_eq!(fs::read_to_string(&cfg).unwrap(), change);
        assert_eq!(fs::read(dir.join(".seri/index")).unwrap(), index);
    }
    for text in [
        "[core]\nformat=1\n",
        "[Core]\nFormat=1\n[Extensions]\nObjectFormat=sha256\n",
    ] {
        fs::write(&cfg, text).unwrap();
        ok(dir, &["log"]);
    }
    fail(dir, &["config", "extensions.new", "1"]);
    fail(dir, &["config", "extensions.objectformat", "sha1"]);
    ok(dir, &["config", "gpg.ssh.allowedSignersFile", "test list"]);
    assert!(
        fs::read_to_string(&cfg)
            .unwrap()
            .contains("[gpg \"ssh\"]\n\tallowedSignersFile = test list\n")
    );
    assert_eq!(
        output(dir, &["config", "gpg.ssh.allowedSignersFile"], true),
        "test list\n"
    );
    ok(dir, &["init", "--bare", "peer"]);
    ok(dir, &["remote", "add", "origin", "peer"]);
    fs::write(
        dir.join("peer/config"),
        "[core]\nformat=1\n[extensions]\nfuture=yes\n",
    )
    .unwrap();
    fail(dir, &["push"]);
    fail(dir, &["fetch"]);
    fail(dir, &["clone", "peer", "invalid-clone"]);
    assert!(!dir.join("invalid-clone").exists());
    assert!(!dir.join("peer/remote.lock").exists());
    assert!(!dir.join("peer/refs/heads/main").exists());
    assert!(
        fs::read_dir(dir.join("peer/objects"))
            .unwrap()
            .next()
            .is_none()
    );
}

#[test]
fn tag_patterns_notes_and_partial_delete() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    start(dir);
    ok(dir, &["tag", "take/1"]);
    ok(dir, &["tag", "take/2", "-m", "歌入れ\n二行目"]);
    ok(dir, &["tag", "-m", "", "empty"]);
    ok(dir, &["tag", "keep.tmp", "-m", "retain"]);
    let names = output(dir, &["tag", "-l", "take/[1-2]", "take/1", "*.tmp"], true);
    assert_eq!(
        names.lines().collect::<Vec<_>>(),
        ["keep.tmp", "take/1", "take/2"]
    );
    let notes = output(dir, &["tag", "-n", "-l", "take/*"], true);
    let lines: Vec<_> = notes
        .lines()
        .map(|s| s.split_whitespace().collect::<Vec<_>>())
        .collect();
    assert_eq!(lines, [vec!["take/1", "base"], vec!["take/2", "歌入れ"]]);
    let repo = dir.join(".seri");
    let id = fs::read_to_string(repo.join("refs/tags/empty")).unwrap();
    let tag = seri::codec::read(&repo, id.trim()).unwrap();
    assert_eq!(tag.kind, "tag");
    assert_eq!(seri::object::parse(&tag.data).unwrap()["message"], "");
    fail(dir, &["tag", "-d", "take/1", "missing", "take/2"]);
    assert!(output(dir, &["tag", "-l", "take/*"], true).is_empty());
    ok(dir, &["tag", "take"]);
    ok(dir, &["gc", "--prune-now"]);
    ok(dir, &["show", "keep.tmp"]);
}

#[test]
fn tag_note_limit_applies_per_tag_and_preserves_blank_lines() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    start(dir);
    ok(
        dir,
        &["commit", "--allow-empty", "-m", "base 2\nnext\nlast"],
    );
    ok(dir, &["tag", "a"]);
    ok(dir, &["tag", "b", "-m", "mix\n\nfinal"]);
    let two = output(dir, &["tag", "-n", "2"], true);
    assert_eq!(
        two,
        format!(
            "{:15} base 2\n{:20}next\n{:15} mix\n{:20}\n",
            "a", "", "b", ""
        )
    );
    assert_eq!(output(dir, &["tag", "-n2"], true), two);
    let notes = output(dir, &["tag", "-n", "20", "-l", "b"], true);
    assert_eq!(
        notes,
        format!("{:15} mix\n{:20}\n{:20}final\n", "b", "", "")
    );
    assert_eq!(output(dir, &["tag", "-n", "0"], true), "a\nb\n");
    fail(dir, &["tag", "-n", "-1"]);
    fail(dir, &["tag", "-n", "1.5"]);
}

#[test]
fn lf_refs_and_non_ascii_space_in_names() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    start(dir);
    ok(dir, &["tag", "音　源.tmp"]);
    ok(dir, &["branch", "音　源"]);
    for path in [
        "refs/heads/main",
        "refs/heads/音　源",
        "refs/tags/音　源.tmp",
    ] {
        let data = fs::read(dir.join(".seri").join(path)).unwrap();
        assert_eq!(data.len(), 65);
        assert_eq!(data[64], b'\n');
        assert!(data[..64].iter().all(u8::is_ascii_hexdigit));
    }
    assert_eq!(output(dir, &["tag"], true), "音　源.tmp\n");
    fail(dir, &["tag", "ascii space"]);
    fail(dir, &["tag", "control\u{7f}"]);
}

#[test]
fn all_ref_creation_commands_validate_the_short_name() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    start(dir);
    for bad in [
        "@",
        "-bad",
        "name.lock/ok",
        "dir//x",
        "dir/.hidden",
        "dir/@{x",
    ] {
        fail(dir, &["tag", bad]);
        fail(dir, &["branch", bad]);
        fail(dir, &["switch", "-c", bad]);
    }
    assert_eq!(
        fs::read_to_string(dir.join(".seri/HEAD")).unwrap(),
        "ref: refs/heads/main\n"
    );
    ok(dir, &["switch", "-c", "edit/-v2"]);
    ok(dir, &["fsck"]);
}

#[test]
fn conflicting_tag_does_not_block_other_updates_or_overwrite_on_fetch() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    start(dir);
    let origin = dir.join("shared");
    ok(dir, &["init", "--bare", "shared"]);
    ok(dir, &["remote", "add", "origin", "shared"]);
    ok(dir, &["tag", "locked"]);
    ok(dir, &["push", "--tags"]);
    let old = fs::read(origin.join("refs/tags/locked")).unwrap();
    ok(dir, &["commit", "--allow-empty", "-m", "next"]);
    ok(dir, &["tag", "-f", "locked"]);
    ok(dir, &["tag", "new.tmp"]);
    let new = fs::read(dir.join(".seri/refs/heads/main")).unwrap();
    assert_ne!(old, new);
    fail(dir, &["push", "--tags"]);
    assert_eq!(fs::read(origin.join("refs/tags/locked")).unwrap(), old);
    for path in ["refs/heads/main", "refs/tags/new.tmp"] {
        assert_eq!(fs::read(origin.join(path)).unwrap(), new);
    }
    ok(dir, &["fetch"]);
    assert_eq!(fs::read(dir.join(".seri/refs/tags/locked")).unwrap(), new);
    ok(dir, &["push", "--force", "origin", "locked"]);
    assert_eq!(fs::read(origin.join("refs/tags/locked")).unwrap(), new);
}

#[test]
fn remote_delete_disambiguates_branch_and_tag() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    start(dir);
    ok(dir, &["init", "--bare", "shared"]);
    ok(dir, &["remote", "add", "origin", "shared"]);
    ok(dir, &["branch", "release"]);
    ok(dir, &["tag", "release"]);
    ok(dir, &["push", "origin", "release", "--tags"]);
    let branch = dir.join("shared/refs/heads/release");
    let tag = dir.join("shared/refs/tags/release");
    fail(dir, &["push", "--delete", "origin", "release"]);
    assert!(branch.is_file() && tag.is_file());
    ok(dir, &["push", "--delete", "origin", "refs/tags/release"]);
    assert!(branch.is_file() && !tag.exists());
    ok(dir, &["push", "--delete", "origin", "release"]);
    assert!(!branch.exists());
    assert!(!dir.join(".seri/refs/remotes/origin/release").exists());
    assert!(dir.join(".seri/refs/tags/release").is_file());
    assert!(dir.join(".seri/refs/heads/release").is_file());
}

#[test]
fn remote_delete_never_reinterprets_a_full_ref_as_a_short_name() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    start(dir);
    ok(dir, &["init", "--bare", "shared"]);
    ok(dir, &["remote", "add", "origin", "shared"]);
    ok(dir, &["tag", "v1"]);
    ok(dir, &["tag", "refs/tags/v1"]);
    ok(dir, &["tag", "refs/other"]);
    ok(dir, &["push", "--tags"]);
    let tags = dir.join("shared/refs/tags");
    ok(dir, &["push", "--delete", "origin", "refs/tags/v1"]);
    assert!(!tags.join("v1").exists());
    fail(dir, &["push", "--delete", "origin", "refs/tags/v1"]);
    fail(dir, &["push", "--delete", "origin", "refs/other"]);
    assert!(tags.join("refs/tags/v1").is_file());
    assert!(tags.join("refs/other").is_file());
}

#[test]
fn gc_preserves_unreadable_extensions_and_their_bases() {
    use seri::{codec, object};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    ok(dir, &["init"]);
    ok(dir, &["config", "user.name", "Tester"]);
    let repo = dir.join(".seri");
    let base = object::put(&repo, "blob", b"base").unwrap();
    let id = object::put(&repo, "blob", b"custom").unwrap();
    let path = object::path(&repo, &id);
    let mut record = codec::encode("blob", b"custom").unwrap();
    let start = record.windows(3).position(|v| v == b"raw").unwrap();
    record[start..start + 3].copy_from_slice(b"x-a");
    fs::write(&path, &record).unwrap();
    fail(dir, &["gc", "--prune-now"]);
    assert_eq!(fs::read(path).unwrap(), record);
    assert!(object::path(&repo, &base).is_file());
}

#[test]
fn conflict_abort_and_ours() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    start(dir);
    ok(dir, &["switch", "-c", "test/branch"]);
    fs::write(dir.join("memo.txt"), "theirs\n").unwrap();
    ok(dir, &["commit", "-a", "-m", "alternate"]);
    ok(dir, &["switch", "main"]);
    fs::write(dir.join("memo.txt"), "ours\n").unwrap();
    ok(dir, &["commit", "-a", "-m", "current"]);
    fail(dir, &["merge", "test/branch"]);
    let preview = dir.join("memo~test+branch.txt");
    assert!(preview.is_file());
    ok(dir, &["gc", "--prune-now"]);
    ok(dir, &["merge", "--abort"]);
    assert!(!preview.exists());
    assert_eq!(fs::read_to_string(dir.join("memo.txt")).unwrap(), "ours\n");
    ok(dir, &["config", "merge.sideFiles", "false"]);
    fail(dir, &["merge", "test/branch"]);
    assert!(!preview.exists());
    ok(dir, &["checkout", "--ours", "memo.txt"]);
    ok(dir, &["commit"]);
    ok(dir, &["show", "HEAD^2"]);
    ok(dir, &["fsck"]);
}

#[test]
fn unicode_tags_and_nonbare_protection() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let origin = dir.join("music project");
    fs::create_dir(&origin).unwrap();
    start(&origin);
    ok(&origin, &["tag", "-a", "納品", "-m", "v1"]);
    ok(dir, &["init", "--bare", "shared"]);
    ok(&origin, &["remote", "add", "origin", "../shared"]);
    ok(&origin, &["push", "--tags"]);
    ok(dir, &["clone", "shared", "copy"]);
    let copy = dir.join("copy");
    ok(&copy, &["show", "納品"]);
    ok(&copy, &["remote", "add", "worktree", "../music project"]);
    ok(&copy, &["config", "user.name", "Tester"]);
    ok(&copy, &["commit", "--allow-empty", "-m", "another"]);
    fail(&copy, &["push", "worktree", "main", "--force"]);
    ok(&copy, &["remote", "remove", "worktree"]);
    ok(&copy, &["push"]);
    ok(&origin, &["fetch"]);
    ok(&origin, &["show", "origin/main"]);
    ok(&origin, &["fsck"]);
}

#[test]
fn paths_and_staging_are_isolated() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    start(dir);
    fs::write(dir.join(".seriignore"), "*.pk\n!save.pk\n/stems/local/\n").unwrap();
    fs::create_dir_all(dir.join("stems/local")).unwrap();
    for name in [
        "save.pk",
        "skip.pk",
        "stems/local/take",
        "stems/か\u{3099}.txt",
    ] {
        fs::write(dir.join(name), b"saved").unwrap();
    }
    ok(dir, &["add", "."]);
    ok(dir, &["commit", "-m", "snapshot"]);
    let idx = seri::object::parse_file(&fs::read(dir.join(".seri/index")).unwrap()).unwrap();
    for name in ["save.pk", "stems/が.txt"] {
        assert!(idx["entries"][name]["id"].is_string());
    }
    for name in ["skip.pk", "stems/local/take"] {
        assert!(idx["entries"].get(name).is_none());
    }
    ok(dir, &["branch", "other", "HEAD~1"]);
    fs::write(dir.join("memo.txt"), b"staged").unwrap();
    ok(dir, &["add", "memo.txt"]);
    fs::write(dir.join("memo.txt"), b"working copy").unwrap();
    ok(dir, &["switch", "other"]);
    ok(dir, &["switch", "main"]);
    assert_eq!(fs::read(dir.join("memo.txt")).unwrap(), b"working copy");
    ok(dir, &["restore", "memo.txt"]);
    assert_eq!(fs::read(dir.join("memo.txt")).unwrap(), b"staged");
    ok(dir, &["restore", "--worktree", "--staged", "memo.txt"]);
    assert_eq!(fs::read(dir.join("memo.txt")).unwrap(), b"base\n");
    fail(dir, &["add", ".seri/config"]);
    fail(dir, &["restore", "../outside"]);
    fail(dir, &["branch", "../bad"]);
    ok(dir, &["switch", "other"]);
    ok(dir, &["switch", "main"]);
    assert_eq!(fs::read(dir.join("stems/が.txt")).unwrap(), b"saved");
    fs::write(dir.join(".seri/config"), b"[core]\nformat = 2\n").unwrap();
    fail(dir, &["fsck"]);
}
