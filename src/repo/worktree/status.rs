//! Classify changes at both boundaries: HEAD -> index and index -> files.
use super::*;

/// Pair exact renames deterministically, even for repeated objects.
pub(in crate::repo) fn renames(before: &Index, after: &Index) -> BTreeMap<String, String> {
    let mut removed = BTreeMap::<_, VecDeque<_>>::new();
    for (name, entry) in before {
        if !entry.conflict && !after.contains_key(name) {
            removed.entry(&entry.id).or_default().push_back(name);
        }
    }
    let mut pairs = BTreeMap::new();
    for (name, entry) in after {
        if !entry.conflict
            && !before.contains_key(name)
            && let Some(from) = removed.get_mut(&entry.id).and_then(VecDeque::pop_front)
        {
            pairs.insert(from.clone(), name.clone());
        }
    }
    pairs
}

fn tracking(dir: &Path, branch: &str, current: &str) -> Result<()> {
    // Clones track the corresponding origin branch; a remote-tracking
    // ref is a local snapshot, so status never contacts the remote.
    let upstream = format!("origin/{branch}");
    let Some(remote) = read_ref(dir, &format!("refs/remotes/{upstream}"))? else {
        return Ok(());
    };
    if current == remote {
        outln!("Your branch is up to date with '{upstream}'.\n");
        return Ok(());
    }
    let local: HashSet<_> = walk(dir, current)?.into_iter().collect();
    let remote: HashSet<_> = walk(dir, &remote)?.into_iter().collect();
    let ahead = local.difference(&remote).count();
    let behind = remote.difference(&local).count();
    match (ahead, behind) {
        (0, n) => outln!(
            "Your branch is behind '{upstream}' by {n} commit{}, and can be fast-forwarded.",
            if n == 1 { "" } else { "s" }
        ),
        (n, 0) => outln!(
            "Your branch is ahead of '{upstream}' by {n} commit{}.",
            if n == 1 { "" } else { "s" }
        ),
        _ => outln!(
            "Your branch and '{upstream}' have diverged,\nand have {ahead} and {behind} different commits each, respectively."
        ),
    }
    outln!();
    Ok(())
}

fn heading(dir: &Path, merging: bool, unresolved: bool) -> Result<()> {
    let current = tip(dir)?;
    if let Some(branch) = branch(dir)? {
        outln!("On branch {branch}");
        if let Some(id) = current {
            tracking(dir, &branch, &id)?;
        } else {
            outln!("\nNo commits yet\n");
        }
    } else if let Some(id) = current {
        outln!("HEAD detached at {}", &id[..10]);
    }
    if unresolved {
        outln!("You have unmerged paths.");
        outln!("  (fix conflicts and run \"seri commit\")");
        outln!("  (use \"seri merge --abort\" to abort the merge)\n");
    } else if merging {
        outln!("All conflicts fixed but you are still merging.");
        outln!("  (use \"seri commit\" to conclude merge)\n");
    }
    Ok(())
}

fn section(heading: &str, lines: &[String]) -> Result<()> {
    if !lines.is_empty() {
        outln!("{heading}:");
        for line in lines {
            outln!("\t{line}");
        }
        outln!();
    }
    Ok(())
}

fn conflict(entry: &Entry) -> (&'static str, &'static str) {
    if entry.sides.get("ours").is_some_and(Option::is_none) {
        ("DU", "deleted by us:")
    } else if entry.sides.values().any(Option::is_none) {
        ("UD", "deleted by them:")
    } else {
        ("UU", "both modified:")
    }
}

pub(super) fn show(dir: &Path, short: bool) -> Result<()> {
    let idx = index(dir)?;
    let base = head(dir)?;
    let merging = dir.join("MERGE_HEAD").try_exists()?;
    if !short {
        heading(dir, merging, idx.values().any(|e| e.conflict))?;
    }
    let renames = renames(&base, &idx);
    let sources: BTreeMap<_, _> = renames.iter().map(|(from, to)| (to, from)).collect();
    let mut staged = vec![];
    let mut unstaged = vec![];
    let mut conflicts = vec![];
    for name in idx.keys().chain(base.keys()).collect::<BTreeSet<_>>() {
        if renames.contains_key(name) {
            continue;
        }
        let entry = idx.get(name);
        if let Some(e) = entry.filter(|e| e.conflict) {
            let (code, label) = conflict(e);
            if short {
                outln!("{code} {name}");
            } else {
                conflicts.push(format!("{label:17}{name}"));
            }
            continue;
        }
        let display = sources
            .get(name)
            .map_or_else(|| name.clone(), |from| format!("{from} -> {name}"));
        let (x, label) = match (base.get(name), entry) {
            (old, new) if old == new => (' ', ""),
            (_, None) => ('D', "deleted:"),
            (None, _) if sources.contains_key(name) => ('R', "renamed:"),
            (None, _) => ('A', "new file:"),
            (Some(a), Some(b)) if equivalent(dir, Some(a), Some(b))? => ('N', "renormalized:"),
            _ => ('M', "modified:"),
        };
        let (y, work_label) = if let Some(e) = entry
            && !clean(dir, name, e)?
        {
            if work_path(dir, name)?.is_file() {
                ('M', "modified:")
            } else {
                ('D', "deleted:")
            }
        } else {
            (' ', "")
        };
        if short {
            if x != ' ' || y != ' ' {
                outln!("{x}{y} {display}");
            }
        } else {
            if x != ' ' {
                staged.push(format!("{label:12}{display}"));
            }
            if y != ' ' {
                unstaged.push(format!("{work_label:12}{name}"));
            }
        }
    }
    let unknown: Vec<_> = untracked(dir, &idx)?.into_iter().collect();
    if short {
        for name in unknown {
            outln!("?? {name}");
        }
        return Ok(());
    }
    section("Changes to be committed", &staged)?;
    section("Unmerged paths", &conflicts)?;
    section("Changes not staged for commit", &unstaged)?;
    section("Untracked files", &unknown)?;
    let previews: Vec<_> = merge::side_names(dir)?.into_iter().collect();
    section("Merge previews", &previews)?;
    if staged.is_empty() && (!merging || !conflicts.is_empty()) {
        if !unstaged.is_empty() || !conflicts.is_empty() {
            outln!("no changes added to commit (use \"seri add\" and/or \"seri commit -a\")");
        } else if !unknown.is_empty() {
            outln!(
                "nothing added to commit but untracked files present (use \"seri add\" to track)"
            );
        } else if tip(dir)?.is_none() {
            outln!("nothing to commit (create/copy files and use \"seri add\" to track)");
        } else {
            outln!("nothing to commit, working tree clean");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_renames_are_one_to_one() {
        let same = Entry::new("blob", "a".repeat(64), false);
        let before = Index::from([("a".into(), same.clone()), ("b".into(), same.clone())]);
        let mut after = before.clone();
        after.insert("c".into(), same);
        assert!(renames(&before, &after).is_empty());
        after.remove("a");
        assert_eq!(
            renames(&before, &after),
            BTreeMap::from([("a".into(), "c".into())])
        );
    }

    #[test]
    fn built_in_ignores_can_be_overridden_and_the_user_file_is_tracked() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = &init(root.path(), false)?;
        let ignores = root.path().join(".seriignore");
        assert!(!ignores.exists());
        fs::write(root.path().join("take.reapeaks"), b"peak")?;
        fs::write(root.path().join("peak.pk"), b"temp")?;
        assert!(untracked(dir, &Index::new())?.is_empty());
        fs::write(ignores, b"!take.reapeaks\n")?;
        stage(dir, vec!["-A".into()], false)?;
        let files = index(dir)?;
        assert!(files.contains_key(".seriignore"));
        assert!(files.contains_key("take.reapeaks"));
        assert!(!files.contains_key("peak.pk"));
        Ok(())
    }
}
