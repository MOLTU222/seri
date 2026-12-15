//! Signing policy must work without OpenSSH for ordinary unsigned commands.
//! Tests with real keys and OpenSSH are part of the interoperability suite.
use seri::{codec, object};
use std::{fs, path::Path, process::Command};

fn cli(dir: &Path, args: &[&str], expected: bool) {
    let result = Command::new(env!("CARGO_BIN_EXE_seri"))
        .current_dir(dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .args(args)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.success(), expected, "{args:?}: {err}");
    assert!(!err.contains("panicked"), "{err}");
}

#[test]
fn signing_policy_never_silently_downgrades_requested_signatures() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let head = dir.join(".seri/refs/heads/main");
    cli(dir, &["init"], true);
    cli(dir, &["config", "user.name", "Tester"], true);
    cli(dir, &["commit", "--allow-empty", "-S", "-m", "test"], false);
    assert!(!head.exists());

    cli(dir, &["config", "commit.gpgSign", "yes"], true);
    cli(dir, &["commit", "--allow-empty", "-m", "test"], false);
    cli(
        dir,
        &[
            "commit",
            "--allow-empty",
            "-S",
            "--no-gpg-sign",
            "-m",
            "base",
        ],
        true,
    );
    let original = fs::read(&head).unwrap();
    cli(dir, &["verify-commit", "HEAD"], false);
    cli(
        dir,
        &[
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "--gpg-sign",
            "-m",
            "fail",
        ],
        false,
    );
    assert_eq!(fs::read(&head).unwrap(), original);
    cli(dir, &["config", "tag.gpgSign", "true"], true);
    cli(dir, &["tag", "light"], true);
    cli(dir, &["tag", "-f", "-m", "", "light"], false);
    cli(dir, &["tag", "-s", "light", "-f"], false);
    assert_eq!(
        fs::read(dir.join(".seri/refs/tags/light")).unwrap(),
        original
    );
    cli(dir, &["verify-tag", "light"], false);
}

#[test]
fn both_signed_types_reject_malformed_signature_fields() -> anyhow::Result<()> {
    use serde_json::json;
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    cli(dir, &["init"], true);
    cli(dir, &["config", "user.name", "Tester"], true);
    cli(dir, &["commit", "--allow-empty", "-m", "base"], true);
    cli(dir, &["tag", "-m", "mix", "take"], true);
    let repo = dir.join(".seri");
    for (kind, name) in [("tag", "tags/take"), ("commit", "heads/main")] {
        let id = fs::read_to_string(repo.join("refs").join(name))?;
        let mut obj = object::parse(&codec::read(&repo, id.trim())?.data)?;
        obj["sig"] = json!({"format":"future","value":"opaque"});
        object::validate(kind, &serde_json::to_vec(&obj)?)?;
        for malformed in [
            json!(null),
            json!({"format":"ssh"}),
            json!({"format":1,"value":""}),
            json!({"format":"","value":""}),
            json!({"format":"ssh","value":false}),
            json!({"format":"ssh","value":"","extra":0}),
        ] {
            obj["sig"] = malformed;
            assert!(object::validate(kind, &serde_json::to_vec(&obj)?).is_err());
        }
    }
    Ok(())
}

#[test]
fn an_unknown_signature_is_readable_but_untrusted() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    cli(dir, &["init"], true);
    cli(dir, &["config", "user.name", "Tester"], true);
    cli(dir, &["commit", "--allow-empty", "-m", "base"], true);
    let repo = dir.join(".seri");
    let original = fs::read_to_string(repo.join("refs/heads/main"))?;
    let mut c = object::parse(&codec::read(&repo, original.trim())?.data)?;
    for format in ["future", "ssh"] {
        c["sig"] = serde_json::json!({"format":format, "value":"unverifiable"});
        let id = object::put(&repo, "commit", &serde_json::to_vec(&c)?)?;
        cli(dir, &["log", &id], true);
        cli(dir, &["verify-commit", &id], false);
    }
    cli(dir, &["fsck"], true);
    Ok(())
}
