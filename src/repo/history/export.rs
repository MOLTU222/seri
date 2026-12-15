//! Read a file from a commit without staging or checking it out.
use super::*;
use sha2::{Digest, Sha256};
use std::io::{self, IsTerminal, Seek};
use unicode_normalization::UnicodeNormalization;

// Follow the requested tree path only. In particular an old path need not
// exist in the current checkout, and may now point at a different file.
fn lookup_file(dir: &Path, commit: &str, name: &str) -> Result<Option<Entry>> {
    let c = json_object(dir, commit, "commit")?;
    let mut id = string(&c["tree"])?.to_owned();
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        let tree = json_object(dir, &id, "tree")?;
        let Some(item) = arr(&tree["entries"])?.iter().find(|e| e["name"] == part) else {
            return Ok(None);
        };
        id = string(&item["id"])?.to_owned();
        let kind = string(&item["kind"])?;
        if kind != "tree" {
            return Ok(parts
                .peek()
                .is_none()
                .then(|| Entry::new(kind, id, item["exec"] == true)));
        }
    }
    Ok(None)
}

fn destination(dir: &Path, file: &str, bare: bool) -> Result<PathBuf> {
    let path = std::path::absolute(file)?;
    let leaf = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid output path")?;
    ensure!(
        !leaf.eq_ignore_ascii_case(".git") && safe_part(&leaf.nfc().collect::<String>()),
        "invalid output name '{file}'"
    );
    // Resolve parent aliases before testing the repository boundary. Never
    // follow the last component, which must be a new directory entry.
    let parent = path
        .parent()
        .context("invalid output directory")?
        .canonicalize()?;
    let target = parent.join(leaf);
    let repo = dir.canonicalize()?;
    ensure!(
        !target.starts_with(&repo)
            && !parent
                .components()
                .any(|c| c.as_os_str().eq_ignore_ascii_case(".seri")
                    || c.as_os_str().eq_ignore_ascii_case(".git")),
        "cannot export into repository metadata"
    );
    ensure!(!target.try_exists()?, "output file '{file}' already exists");
    if !bare
        && let Some(root) = repo.parent()
        && let Ok(relative) = target.strip_prefix(root)
    {
        // A locally deleted file is still tracked and must stay deleted.
        let path: String = relative
            .to_str()
            .context("non-UTF-8 path")?
            .replace('\\', "/")
            .nfc()
            .collect();
        let insensitive = folds_case(dir)?;
        let tracked = |name: &String| {
            name == &path || (insensitive && name.to_lowercase() == path.to_lowercase())
        };
        ensure!(
            !index(dir)?.keys().any(tracked) && !head(dir)?.keys().any(tracked),
            "cannot export over tracked path '{file}'"
        );
    }
    Ok(target)
}

fn save_new(target: &Path, dir: &Path, entry: &Entry) -> Result<()> {
    let parent = target.parent().context("invalid output directory")?;
    let mut temp = tempfile::Builder::new()
        .suffix(".tmp")
        .tempfile_in(parent)?;
    let sum = entry.write_to(dir, &mut temp)?;
    temp.as_file().sync_all()?;
    temp.rewind()?;
    let mut hash = Sha256::new();
    io::copy(&mut temp, &mut hash)?;
    // Entry::bytes already verified the original hash or the decoded FLAC
    // samples. Check the file on disk against those verified export bytes.
    ensure!(
        hex::encode(hash.finalize()) == sum,
        "export checksum mismatch"
    );
    temp.persist_noclobber(target)
        .with_context(|| format!("cannot create '{}'", target.display()))?;
    Ok(())
}

fn is_audio(entry: &Entry, data: &[u8]) -> bool {
    // A -audio or exact-bytes rule can also store audio as a blob.
    entry.kind == "audio"
        || data.starts_with(b"fLaC")
        || matches!(
            (data.get(..4), data.get(8..12)),
            (Some(b"RIFF"), Some(b"WAVE")) | (Some(b"FORM"), Some(b"AIFF" | b"AIFC"))
        )
}

pub(super) fn run(dir: &Path, spec: &str, output: Option<&str>) -> Result<()> {
    let (rev, path) = spec
        .split_once(':')
        .filter(|(r, p)| !r.is_empty() && !p.is_empty())
        .context("usage: seri show <rev>:<path> [-o <file>]")?;
    let id = match resolve(dir, rev) {
        Err(err)
            if err.to_string().starts_with("unknown revision ")
                || matches!(err.to_string().as_str(), "unknown object" | "no commits") =>
        {
            bail!("invalid object name '{rev}'.")
        }
        result => result?,
    };
    let bare = config(dir, "core.bare", "false")?.eq_ignore_ascii_case("true");
    let name = path.replace('\\', "/");
    let name = if !bare && (name.starts_with("./") || name.starts_with("../")) {
        relative(dir, &name)?
    } else {
        name.strip_prefix("./").unwrap_or(&name).nfc().collect()
    };
    let entry = lookup_file(dir, &id, &name)?
        .with_context(|| format!("path '{path}' does not exist in '{rev}'"))?;

    if let Some(file) = output {
        save_new(&destination(dir, file, bare)?, dir, &entry)
    } else {
        let mut stdout = io::stdout().lock();
        if entry.kind == "audio" {
            ensure!(
                !stdout.is_terminal(),
                "refusing to write audio to a terminal. Use -o <file> to save it."
            );
            let mut verified = tempfile::tempfile()?;
            entry.write_to(dir, &mut verified)?;
            verified.rewind()?;
            crate::output(io::copy(&mut verified, &mut stdout).map(drop))?;
            return crate::output(stdout.flush());
        }
        let data = entry.bytes(dir)?;
        ensure!(
            !stdout.is_terminal() || !is_audio(&entry, &data),
            "refusing to write audio to a terminal. Use -o <file> to save it."
        );
        crate::output(stdout.write_all(&data))?;
        crate::output(stdout.flush())
    }
}
