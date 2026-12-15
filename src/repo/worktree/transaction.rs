//! Work-tree replacements. Probe every existing destination before staging
//! any output. Keep the originals until the new index is safely in place.
use super::*;
use std::io;
use tempfile::{TempDir, TempPath};

fn failure(name: &str, err: &io::Error) -> anyhow::Error {
    // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION, ERROR_USER_MAPPED_FILE
    if cfg!(windows) && matches!(err.raw_os_error(), Some(32 | 33 | 1224)) {
        anyhow::anyhow!(
            "error: cannot overwrite '{name}': the file is in use by another program. Close it (for example in your DAW) and try again."
        )
    } else {
        anyhow::anyhow!("error: cannot overwrite '{name}': {err}")
    }
}

/// Request the right to rename a file, without deleting or truncating it.
/// While held, a second opener on Windows must also share DELETE access.
#[cfg(windows)]
fn reserve(path: &Path) -> io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const DELETE: u32 = 0x0001_0000;
    fs::OpenOptions::new().access_mode(DELETE).open(path)
}

#[derive(Default)]
pub(in crate::repo) struct Changes(BTreeMap<String, Option<Entry>>);

impl Changes {
    pub(in crate::repo) fn write(&mut self, name: &str, entry: &Entry) -> Result<()> {
        self.schedule(name, Some(entry.clone()))
    }

    pub(in crate::repo) fn remove(&mut self, name: &str) -> Result<()> {
        self.schedule(name, None)
    }

    fn schedule(&mut self, name: &str, entry: Option<Entry>) -> Result<()> {
        ensure!(
            self.0.insert(name.to_owned(), entry).is_none(),
            "conflicting work-tree operations for {name}"
        );
        Ok(())
    }

    pub(in crate::repo) fn commit(self, dir: &Path, index: &mut Index) -> Result<()> {
        let mut parents = Parents::default();
        let mut targets = Vec::new();
        let mut errors = Vec::new();
        // Declare after the targets so handles close before temporary files
        // and backup directories are cleaned up.
        #[cfg(windows)]
        let mut reservations = Vec::new();
        for (name, entry) in self.0 {
            let path = work_path(dir, &name)?;
            let exists = path.try_exists().map_err(|e| failure(&name, &e))?;
            if exists {
                if !path.is_file() {
                    errors.push(format!("error: cannot overwrite '{name}': not a file"));
                }
                #[cfg(windows)]
                match reserve(&path) {
                    Ok(handle) => reservations.push(handle),
                    Err(e) => errors.push(failure(&name, &e).to_string()),
                }
            } else if entry.is_none() {
                continue;
            }
            targets.push(Target {
                name,
                path,
                exists,
                entry,
                staged: None,
                scratch: recovery::scratch(dir),
                backup: None,
                installed: false,
            });
        }
        ensure!(errors.is_empty(), "{}", errors.join("\n"));
        for target in &mut targets {
            if let Some(entry) = target.entry.take() {
                parents.create(&target.path)?;
                let temp = target.prepare(dir, entry, index)?;
                #[cfg(windows)]
                reservations.push(reserve(&temp).map_err(|e| failure(&target.name, &e))?);
                target.staged = Some(temp);
            } else {
                recovery::file(dir, &target.name, &target.path, target.exists, None)?;
            }
        }
        install(&mut targets, || save(dir, index))?;
        parents.0.clear();
        Ok(())
    }
}

/// Remove newly made directories on failure, only if they are still empty.
#[derive(Default)]
struct Parents(Vec<PathBuf>);

impl Parents {
    fn create(&mut self, path: &Path) -> Result<()> {
        let parent = path.parent().context("missing work-tree parent")?;
        let mut missing = Vec::new();
        for p in parent.ancestors() {
            if p.try_exists()? {
                break;
            }
            missing.push(p);
        }
        for p in missing.into_iter().rev() {
            fs::create_dir(p)?;
            self.0.push(p.to_owned());
        }
        Ok(())
    }
}

impl Drop for Parents {
    fn drop(&mut self) {
        for p in self.0.iter().rev() {
            let _ = fs::remove_dir(p);
        }
    }
}

struct Target {
    name: String,
    path: PathBuf,
    exists: bool,
    entry: Option<Entry>,
    staged: Option<TempPath>,
    scratch: Option<PathBuf>,
    backup: Option<TempDir>,
    installed: bool,
}

impl Target {
    fn prepare(&self, dir: &Path, mut entry: Entry, index: &mut Index) -> Result<TempPath> {
        let parent = self.path.parent().context("missing file parent")?;

        let scratch = recovery::scratch(dir);
        let parent = scratch.as_deref().unwrap_or(parent);
        let mut temp = tempfile::Builder::new()
            .suffix(".tmp")
            .tempfile_in(parent)?;
        let sum = entry.write_to(dir, &mut temp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if entry.exec { 0o755 } else { 0o644 };
            temp.as_file()
                .set_permissions(fs::Permissions::from_mode(mode))?;
        }
        temp.as_file().sync_all()?;
        let path = temp.into_temp_path();
        recovery::file(dir, &self.name, &self.path, self.exists, Some(sum.clone()))?;
        // A worktree-only restore can differ from the staged version.
        if let Some(staged) = index.get_mut(&self.name)
            && *staged == entry
        {
            entry.stat(&path, sum)?;
            *staged = entry;
        }
        Ok(path)
    }

    fn install(&mut self) -> io::Result<()> {
        if self.exists {
            // Keep the original inode and attributes, on the same filesystem.
            let parent = self.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
            let backup = tempfile::Builder::new()
                .prefix(".seri-")
                .tempdir_in(self.scratch.as_deref().unwrap_or(parent))?;
            fs::rename(&self.path, backup.path().join("original"))?;
            self.backup = Some(backup);
        }
        if let Some(temp) = self.staged.take() {
            // A file created by someone else during staging must not be lost.
            temp.persist_noclobber(&self.path).map_err(|e| e.error)?;
            self.installed = true;
        }
        Ok(())
    }

    fn undo(&mut self) -> io::Result<()> {
        if self.installed {
            if let Some(backup) = &self.backup {
                // On Windows deletion may be pending until every open handle
                // closes. A rename frees the original name immediately.
                fs::rename(&self.path, backup.path().join("discard"))?;
            } else {
                fs::remove_file(&self.path)?;
            }
        }
        if let Some(backup) = &self.backup {
            if self.path.try_exists()? {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            fs::rename(backup.path().join("original"), &self.path)?;
        }
        Ok(())
    }
}

fn install(targets: &mut [Target], finish: impl FnOnce() -> Result<()>) -> Result<()> {
    let result = targets
        .iter_mut()
        .try_for_each(|t| t.install().map_err(|e| failure(&t.name, &e)))
        .and_then(|()| finish());
    if let Err(error) = result {
        let mut errors = vec![format!("{error:#}")];
        for target in targets.iter_mut().rev() {
            if let Err(e) = target.undo() {
                errors.push(format!("error: cannot restore '{}': {e}", target.name));
                if let Some(backup) = target.backup.take() {
                    let saved = backup.keep().join("original");
                    errors.push(format!("original preserved at {}", saved.display()));
                }
            }
        }
        bail!("{}", errors.join("\n"));
    }
    Ok(())
}

pub(super) fn rename(dir: &Path, from: &str, to: &str, index: &Index) -> Result<()> {
    let src = work_path(dir, from)?;
    let dst = work_path(dir, to)?;
    ensure!(src.is_file(), "missing source file {from}");
    #[cfg(windows)]
    let _reservation = reserve(&src).map_err(|e| failure(from, &e))?;
    let mut parents = Parents::default();
    parents.create(&dst)?;
    fs::rename(&src, &dst).map_err(|e| failure(from, &e))?;
    if let Err(error) = save(dir, index) {
        fs::rename(&dst, &src)
            .with_context(|| format!("could not restore '{from}' from '{to}'"))?;
        return Err(error);
    }
    parents.0.clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_appearing_after_preflight_rolls_back_the_batch() -> Result<()> {
        let root = tempfile::tempdir()?;
        let target = |name: &str, exists: bool, write: bool| -> Result<Target> {
            let path = root.path().join(name);
            if exists {
                fs::write(&path, b"old")?;
            }
            let staged = if write {
                let file = tempfile::NamedTempFile::new_in(root.path())?;
                fs::write(file.path(), b"replacement")?;
                Some(file.into_temp_path())
            } else {
                None
            };
            Ok(Target {
                name: name.to_owned(),
                path,
                exists,
                entry: None,
                staged,
                scratch: None,
                backup: None,
                installed: false,
            })
        };
        let mut batch = [
            target("replaced.wav", true, true)?,
            target("deleted.wav", true, false)?,
            target("created.wav", false, true)?,
            target("appeared.wav", false, true)?,
        ];
        fs::write(&batch[3].path, b"other writer")?;
        let err = install(&mut batch, || panic!("must not save the index")).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("error: cannot overwrite 'appeared.wav'")
        );
        assert_eq!(fs::read(&batch[0].path)?, b"old");
        assert_eq!(fs::read(&batch[1].path)?, b"old");
        assert!(!batch[2].path.exists());
        assert_eq!(fs::read(&batch[3].path)?, b"other writer");
        Ok(())
    }

    #[test]
    fn failed_index_write_restores_files_and_removes_new_directories() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = init(root.path(), false)?;
        let original = root.path().join("a.wav");
        fs::write(&original, b"old")?;
        let entry = Entry::new("blob", object::put(&dir, "blob", b"new")?, false);
        let mut plan = Changes::default();
        plan.write("a.wav", &entry)?;
        plan.write("new/child/b.wav", &entry)?;
        fs::create_dir(dir.join("index"))?;
        assert!(plan.commit(&dir, &mut Index::new()).is_err());
        assert_eq!(fs::read(original)?, b"old");
        assert!(!root.path().join("new").exists());
        assert_eq!(fs::read_dir(root.path())?.count(), 2);
        Ok(())
    }
}
