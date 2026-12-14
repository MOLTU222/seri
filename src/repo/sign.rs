//! B.6: OpenSSH verifies SSHSIG and the allowed_signers policy. The object
//! reader checks only the shape of sig, independently of trust or key type.
use super::*;
use std::{io::Seek, process::Command};

fn configured_path(dir: &Path, setting: &str) -> Result<PathBuf> {
    let value = config(dir, setting, "")?;
    ensure!(!value.is_empty(), "set {setting} to a file path");
    let p = Path::new(&value);
    if let Ok(rest) = p.strip_prefix("~") {
        return Ok(std::env::home_dir()
            .context("home directory not found")?
            .join(rest));
    }
    Ok(p.to_owned())
}

fn run(cmd: &mut Command, message: &Value) -> Result<String> {
    // Canonical B.1 JSON, without a terminal newline. A regular stdin file
    // also prevents pipe deadlocks for long messages or failed commands.
    let mut input = tempfile::tempfile()?;
    serde_json::to_writer(&mut input, message)?;
    input.rewind()?;
    let output = cmd
        .stdin(input)
        .output()
        .context("cannot execute OpenSSH ssh-keygen")?;
    ensure!(
        output.status.success(),
        "ssh-keygen: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?.replace("\r\n", "\n"))
}

// The first 33 bytes are fixed for a plain Ed25519 SSHSIG: "SSHSIG",
// version 1, a 51-byte public blob, "ssh-ed25519", and key length 32.
// OpenSSH itself authenticates the complete signature, namespace and hash.
fn require_ed25519(armor: &str) -> Result<()> {
    const PREFIX: &[u8] = b"U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAg";
    let mut lines = armor.trim().lines();
    ensure!(
        lines.next() == Some("-----BEGIN SSH SIGNATURE-----")
            && lines
                .flat_map(|line| line.trim().bytes())
                .take(PREFIX.len())
                .eq(PREFIX.iter().copied()),
        "expected an Ed25519 SSH signature"
    );
    Ok(())
}

pub(super) fn attach(
    dir: &Path,
    message: &mut Value,
    setting: &str,
    requested: Option<bool>,
) -> Result<()> {
    let enabled = match requested {
        Some(flag) => flag,
        None => match config(dir, setting, "false")?.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => true,
            "false" | "no" | "off" | "0" | "" => false,
            _ => bail!("invalid boolean for {setting}"),
        },
    };
    if enabled {
        let key = configured_path(dir, "user.signingKey")?;
        let value = run(
            Command::new("ssh-keygen")
                .args(["-Y", "sign", "-n", "seri", "-O", "hashalg=sha512", "-f"])
                .arg(key),
            message,
        )?;
        require_ed25519(&value)?;
        message["sig"] = json!({"format":"ssh","value":value.trim_end()});
    }
    Ok(())
}

fn check(dir: &Path, name: &str, tag: bool) -> Result<()> {
    let (mut message, signer) = if tag {
        let id = read_ref(dir, &format!("refs/tags/{name}"))?.context("tag not found")?;
        (json_object(dir, &id, "tag")?, "tagger")
    } else {
        (
            json_object(dir, &resolve(dir, name)?, "commit")?,
            "committer",
        )
    };
    let sig = message
        .as_object_mut()
        .and_then(|obj| obj.remove("sig"))
        .context("no signature")?;
    ensure!(sig["format"] == "ssh", "unsupported signature format");
    let armor = string(&sig["value"])?;
    require_ed25519(armor)?;
    let email = string(&message[signer]["email"])?;
    ensure!(!email.chars().any(char::is_control), "invalid signer email");
    let allowed = configured_path(dir, "gpg.ssh.allowedSignersFile")?;
    let mut file = tempfile::NamedTempFile::new()?;
    writeln!(file, "{}", armor.trim_end())?;
    let path = file.into_temp_path();
    let report = run(
        Command::new("ssh-keygen")
            .args(["-Y", "verify", "-n", "seri", "-f"])
            .arg(allowed)
            .arg("-I")
            .arg(email)
            .arg("-s")
            .arg(&path),
        &message,
    )?;
    eprintln!("{}", report.trim_end());
    Ok(())
}

pub(super) fn verify(dir: &Path, cmd: &str, mut args: Vec<String>) -> Result<()> {
    flag(&mut args, &["-v", "--verbose"]);
    ensure!(!args.is_empty(), "usage: seri {cmd} <name>...");
    let mut failed = false;
    for name in args {
        if let Err(e) = check(dir, &name, cmd == "verify-tag") {
            eprintln!("error: {name}: {e:#}");
            failed = true;
        }
    }
    ensure!(!failed, "signature verification failed");
    Ok(())
}
