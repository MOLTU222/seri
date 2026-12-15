//! Branch changes and detached checkouts, including the two-tree check
//! that protects both staged and unstaged changes.
use super::*;

fn previous(dir: &Path) -> Result<String> {
    let path = ref_path(&dir.join("logs"), "HEAD")?;
    if path.is_file() {
        for line in fs::read_to_string(path)?.lines().rev() {
            if let Some((_, text)) = line.split_once("\tcheckout: moving from ")
                && let Some((from, to)) = text.split_once(" to ")
                && from != to
                && valid_ref_name(from)
            {
                return Ok(from.to_owned());
            }
        }
    }
    bail!("no previous checkout")
}

fn protect_changes(dir: &Path, current: &Index, staged: &Index, next: &mut Index) -> Result<()> {
    let mut overwritten = vec![];
    for name in current.keys().chain(staged.keys()).collect::<BTreeSet<_>>() {
        let local = staged.get(name);
        let before = current.get(name);
        if equivalent(dir, before, next.get(name))? {
            if local == before {
                continue;
            }
            // The switch has no work to do for this path. Preserve staged
            // edits, additions and deletions. replace() leaves it untouched.
            if let Some(entry) = local {
                next.insert(name.clone(), entry.clone());
            } else {
                next.remove(name);
            }
        } else if !equivalent(dir, local, next.get(name))? {
            let dirty = match local {
                Some(entry) => local != before || !clean(dir, name, entry)?,
                None => true,
            };
            if dirty {
                overwritten.push(name.as_str());
            }
        }
    }
    ensure!(
        overwritten.is_empty(),
        "error: Your local changes to the following files would be overwritten by checkout:\n\t{}\nPlease commit your changes before you switch branches.\nAborting",
        overwritten.join("\n\t")
    );
    Ok(())
}

#[derive(Default)]
struct Options {
    force: bool,
    detach: bool,
    create: Option<String>,
    quiet: bool,
}

pub fn checkout(dir: &Path, target: &str, force: bool) -> Result<()> {
    // clone() has already initialized refs/heads and reports its own progress.
    change(
        dir,
        target,
        Options {
            force,
            quiet: true,
            ..Options::default()
        },
    )
}

fn change(dir: &Path, target: &str, options: Options) -> Result<()> {
    ensure!(
        !dir.join("MERGE_HEAD").exists(),
        "finish the merge or use merge --abort"
    );
    let old = tip(dir)?;
    let current = branch(dir)?;
    let id = match resolve(dir, target) {
        Err(err) if err.to_string().starts_with("unknown revision ") => {
            bail!("invalid reference: {target}")
        }
        other => other?,
    };
    let mut selected = None;
    if let Some(name) = &options.create {
        let reference = format!("refs/heads/{name}");
        ensure!(
            valid_ref(&reference) && !ref_path(dir, &reference)?.try_exists()?,
            "invalid or existing branch '{name}'"
        );
        selected = Some(name.clone());
    } else if !options.detach {
        let reference = format!("refs/heads/{target}");
        if target == "HEAD" {
            selected = current.clone();
        } else if valid_ref(&reference) && read_ref(dir, &reference)?.as_ref() == Some(&id) {
            check_spelling(dir, &ref_path(dir, &reference)?)?;
            selected = Some(target.to_owned());
        }
    }

    let idx = index(dir)?;
    let mut new = snapshot(dir, Some(&id))?;
    if !options.force {
        let before = snapshot(dir, old.as_deref())?;
        protect_changes(dir, &before, &idx, &mut new)?;
    }
    replace(dir, &idx, &mut new, options.force)?;
    if let Some(name) = &options.create {
        write_ref(
            dir,
            &format!("refs/heads/{name}"),
            Some(&id),
            "branch: created",
        )?;
    }
    let head = selected
        .as_ref()
        .map_or_else(|| id.clone(), |name| format!("ref: refs/heads/{name}"));
    recovery::metadata(dir, &dir.join("HEAD"))?;
    atomic(&dir.join("HEAD"), format!("{head}\n").as_bytes())?;
    let from = current.as_deref().or(old.as_deref()).unwrap_or("HEAD");
    let to = selected.as_deref().unwrap_or(&id);
    if from != to {
        log_ref(
            dir,
            "HEAD",
            old.as_deref(),
            Some(&id),
            &format!("checkout: moving from {from} to {to}"),
        )?;
    }
    if !options.quiet {
        match selected {
            Some(name) if options.create.is_some() => {
                eprintln!("Switched to a new branch '{name}'")
            }
            Some(name) if name == from => eprintln!("Already on '{name}'"),
            Some(name) => eprintln!("Switched to branch '{name}'"),
            None => {
                let commit = json_object(dir, &id, "commit")?;
                let subject = string(&commit["message"])?
                    .lines()
                    .next()
                    .unwrap_or_default();
                eprintln!("HEAD is now at {} {subject}", &id[..10]);
            }
        }
    }
    Ok(())
}

pub(super) fn switch(dir: &Path, cmd: &str, mut args: Vec<String>) -> Result<()> {
    if cmd == "checkout"
        && args
            .iter()
            .take_while(|p| *p != "--")
            .any(|p| p == "--ours" || p == "--theirs" || p.starts_with("--theirs="))
    {
        return merge::choose(dir, &args);
    }
    let options = Options {
        force: flag(&mut args, &["--force", "-f"]),
        detach: flag(&mut args, &["--detach", "-d"]),
        create: opt(&mut args, &["-b", "-c", "--create"])?,
        quiet: false,
    };
    ensure!(
        !options.detach || options.create.is_none(),
        "cannot create a branch and detach HEAD"
    );
    if options.create.is_some() || options.detach {
        ensure!(args.len() <= 1, "expected at most one starting point");
        if args.is_empty() {
            args.push("HEAD".into());
        }
    }
    if cmd == "checkout"
        && let Some(split) = args.iter().position(|s| s == "--")
    {
        ensure!(
            split <= 1 && !options.detach && options.create.is_none(),
            "usage: seri checkout [REV] -- paths"
        );
        let mut paths = args.split_off(split + 1);
        if split == 1 {
            paths.extend([
                "--source".to_owned(),
                args[0].clone(),
                "--staged".into(),
                "--worktree".into(),
            ])
        }
        return restore(dir, paths, true);
    }
    ensure!(!args.is_empty(), "specify a branch or revision");
    if args[0] == "-" {
        args[0] = previous(dir)?;
    }
    // Only fall back to path checkout if the revision's base is missing.
    // HEAD~1, branch^2 and tag~3 must all reach resolve() intact.
    if cmd == "checkout" && options.create.is_none() && !options.detach {
        let base = args[0].split(['~', '^']).next().unwrap_or_default();
        if lookup(dir, base).is_err() {
            return restore(dir, args, true);
        }
        if args.len() >= 2 {
            let rev = args.remove(0);
            args.extend([
                "--source".to_owned(),
                rev,
                "--staged".into(),
                "--worktree".into(),
            ]);
            return restore(dir, args, true);
        }
    }
    ensure!(args.len() == 1, "specify a branch or revision");
    change(dir, &args[0], options)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(dir: &Path, message: &str) -> Result<()> {
        stage(dir, vec!["-A".into()], false)?;
        history::commit(
            dir,
            vec!["-m".into(), message.into(), "--no-gpg-sign".into()],
        )
    }

    #[test]
    fn carry_changes_unless_checkout_would_overwrite_them() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = &init(root.path(), false)?;
        configure(Some(dir), &["user.name".into(), "test".into()])?;
        let file = root.path().join("notes");
        fs::write(&file, b"one")?;
        record(dir, "first")?;
        fs::write(&file, b"version two")?;
        record(dir, "second")?;
        let current = tip(dir)?;
        switch(dir, "checkout", vec!["HEAD~1".into()])?;
        assert_eq!(branch(dir)?, None);
        assert_eq!(fs::read(&file)?, b"one");
        switch(dir, "switch", vec!["-".into()])?;
        assert_eq!(branch(dir)?.as_deref(), Some("main"));
        assert_eq!(tip(dir)?, current);

        fs::write(&file, b"unstaged edit")?;
        let err = switch(dir, "switch", vec!["--detach".into(), "main^".into()]).unwrap_err();
        assert!(
            err.to_string()
                .contains("overwritten by checkout:\n\tnotes")
        );
        assert_eq!(branch(dir)?.as_deref(), Some("main"));
        assert_eq!(fs::read(&file)?, b"unstaged edit");
        stage(dir, vec!["-A".into()], false)?;
        let before = index(dir)?;
        fs::write(&file, b"more changes")?;
        assert!(
            switch(
                dir,
                "switch",
                vec!["-c".into(), "unsafe".into(), "HEAD^".into()]
            )
            .is_err()
        );
        assert!(read_ref(dir, "refs/heads/unsafe")?.is_none());
        switch(dir, "switch", vec!["-c".into(), "edit".into()])?;
        switch(dir, "switch", vec!["--detach".into(), "main".into()])?;
        assert_eq!(branch(dir)?, None);
        switch(dir, "switch", vec!["-".into()])?;
        assert_eq!(branch(dir)?.as_deref(), Some("edit"));
        assert_eq!(index(dir)?, before);
        assert_eq!(fs::read(&file)?, b"more changes");
        Ok(())
    }
}
