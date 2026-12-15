//! Process-crash recovery. Every undo record is published before the
//! corresponding rename. Renaming the journal is the commit point.
//! This protects against process termination, not loss of filesystem writes.
use super::*;
use serde::{Deserialize, Serialize};
use std::fs::File;

const ACTIVE: &str = "transaction-v1";
const MARKER: &[u8] = b"seri transaction v1\n";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Undo {
    work: bool,
    name: String,
    existed: bool,
    replacement: Option<String>,
}
impl Undo {
    fn key(&self) -> String {
        object::sha256(format!("{}:{}", self.work, self.name).as_bytes())
    }
    fn path(&self, dir: &Path) -> Result<PathBuf> {
        if self.work {
            ensure!(
                dir.file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case(".seri"))
                    && !config(dir, "core.bare", "false")?.eq_ignore_ascii_case("true"),
                "worktree recovery in bare repository"
            );
            return work_path(dir, &self.name);
        }
        match self.name.as_str() {
            "index" | "HEAD" | "MERGE_HEAD" | "MERGE_MSG" => Ok(dir.join(&self.name)),
            name if name.starts_with("logs/") => {
                let logs = dir.join("logs");
                ensure!(!logs.is_symlink(), "unsafe log directory");
                ref_path(&logs, &name[5..])
            }
            name if name.starts_with("objects/") => {
                let id = name[8..].replace('/', "");
                ensure!(
                    valid_id(&id) && name == format!("objects/{}/{}", &id[..2], &id[2..]),
                    "invalid recovery object"
                );
                let p = object::path(dir, &id);
                ensure!(
                    !dir.join("objects").is_symlink() && !p.parent().is_some_and(Path::is_symlink),
                    "unsafe objects directory"
                );
                Ok(p)
            }
            name => ref_path(dir, name),
        }
    }
}
pub(crate) fn scratch(dir: &Path) -> Option<PathBuf> {
    let p = dir.join(ACTIVE);
    (p.is_dir() && !p.is_symlink()).then_some(p)
}
fn remember(dir: &Path, path: &Path, undo: Undo) -> Result<()> {
    let Some(j) = scratch(dir) else { return Ok(()) };
    let key = undo.key();
    let note = j.join(format!("{key}.json"));
    if note.try_exists()? {
        return Ok(());
    }
    ensure!(
        !path.is_symlink() && undo.path(dir)? == path,
        "invalid transaction path"
    );
    if undo.existed {
        let backup = j.join(&key);
        // Originals are only renamed or atomically replaced, never mutated.
        if fs::hard_link(path, &backup).is_err() {
            fs::copy(path, &backup)?;
        }
    }
    atomic(&note, &serde_json::to_vec(&undo)?)
}
pub(crate) fn metadata(dir: &Path, path: &Path) -> Result<()> {
    if scratch(dir).is_none() {
        return Ok(());
    }
    let name = path
        .strip_prefix(dir)?
        .to_str()
        .context("invalid transaction path")?
        .replace('\\', "/");
    remember(
        dir,
        path,
        Undo {
            work: false,
            name,
            existed: path.try_exists()?,
            replacement: None,
        },
    )
}
pub(super) fn file(
    dir: &Path,
    name: &str,
    path: &Path,
    existed: bool,
    replacement: Option<String>,
) -> Result<()> {
    remember(
        dir,
        path,
        Undo {
            work: true,
            name: name.into(),
            existed,
            replacement,
        },
    )
}
fn undo(dir: &Path, j: &Path) -> Result<()> {
    for item in fs::read_dir(j)? {
        let note = item?.path();
        if note.extension().is_none_or(|s| s != "json") {
            continue;
        }
        ensure!(!note.is_symlink(), "unsafe recovery record");
        let u: Undo = serde_json::from_slice(&fs::read(&note)?)?;
        let key = u.key();
        ensure!(
            note == j.join(format!("{key}.json")),
            "invalid recovery entry"
        );
        let path = u.path(dir)?;
        let original = j.join(key);
        ensure!(
            !path.is_symlink() && !original.is_symlink(),
            "unsafe recovery path"
        );
        if u.existed && !original.try_exists()? {
            ensure!(path.is_file(), "missing recovery backup");
            continue; // already recovered before a second interruption
        }
        if path.try_exists()? {
            if u.existed && same_file::is_same_file(&original, &path)? {
                continue;
            }
            if u.work {
                let sum = worktree::file_hash(&path)?;
                // A volume may have required a copy instead of a hard link.
                if u.existed
                    && u.replacement.as_ref() != Some(&sum)
                    && worktree::file_hash(&original)? == sum
                {
                    continue;
                }
                ensure!(
                    u.replacement.as_ref() == Some(&sum),
                    "file changed after interruption: {}. Move it aside before retrying",
                    u.name
                );
            }
            if !u.existed {
                fs::remove_file(&path)?;
            }
        }
        if u.existed {
            fs::create_dir_all(path.parent().context("missing parent")?)?;
            fs::rename(original, path)?;
        }
    }
    Ok(())
}
fn finish(dir: &Path) -> Result<()> {
    // Rename into an exclusively created directory. Never recursively
    // remove a pre-existing path with a fixed name.
    let retired = tempfile::Builder::new()
        .prefix("retired-")
        .tempdir_in(dir)?;
    fs::rename(dir.join(ACTIVE), retired.path().join("complete"))?;
    retired.close()?;
    Ok(())
}
pub(crate) fn enter(dir: &Path, writing: bool) -> Result<Option<File>> {
    let active = dir.join(ACTIVE);
    if !writing && !active.try_exists()? {
        return Ok(None);
    }
    let lock = dir.join("transaction.lock");
    ensure!(!lock.is_symlink(), "invalid transaction lock");
    let f = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock)?;
    f.try_lock()
        .context("repository busy, retry after the current operation")?;
    ensure!(!active.is_symlink(), "invalid recovery directory");
    if active.try_exists()? {
        let marker = active.join("format");
        ensure!(
            !marker.is_symlink() && fs::read(marker)? == MARKER,
            "unrecognized transaction directory"
        );
        undo(dir, &active)?;
        finish(dir)?;
        eprintln!("Recovered interrupted seri operation.");
    }
    Ok(Some(f))
}
pub(crate) fn run<T>(dir: &Path, op: impl FnOnce() -> Result<T>) -> Result<T> {
    let _lock = enter(dir, true)?;
    let j = dir.join(ACTIVE);
    let starting = tempfile::Builder::new()
        .prefix("starting-")
        .tempdir_in(dir)?;
    fs::write(starting.path().join("format"), MARKER)?;
    fs::rename(starting.path(), &j)?;
    let result = op();
    // A merge conflict deliberately leaves an index and side files for resolution.
    if let Err(e) = &result
        && !e.to_string().starts_with("resolve conflicts")
        && !e.is::<crate::ClosedOutput>()
    {
        undo(dir, &j).with_context(|| format!("{e:#}; recovery pending"))?;
    }
    finish(dir)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_keeps_edits_made_after_a_crash() -> Result<()> {
        let t = tempfile::tempdir()?;
        let dir = init(t.path(), false)?;
        let path = t.path().join("song.wav");
        fs::write(&path, b"old")?;
        let j = dir.join(ACTIVE);
        fs::create_dir(&j)?;
        fs::write(j.join("format"), MARKER)?;
        file(
            &dir,
            "song.wav",
            &path,
            true,
            Some(object::sha256(b"staged")),
        )?;
        atomic(&path, b"staged")?;
        fs::write(&path, b"later")?;
        assert!(enter(&dir, false).is_err());
        assert_eq!(fs::read(&path)?, b"later");
        fs::rename(&path, t.path().join("rescued"))?;
        enter(&dir, false)?;
        assert_eq!(fs::read(path)?, b"old");
        assert!(!j.exists());
        Ok(())
    }
}
