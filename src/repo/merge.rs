//! Merge file snapshots against their common ancestor. Audio conflicts keep
//! whole alternatives; no audio data is ever blended by the merge operation.
use super::*;
use similar::{Algorithm, DiffTag, capture_diff_slices};

fn preview_name(name: &str, branch: &str) -> String {
    let (folder, leaf) = name.rsplit_once('/').map_or(("", name), |(prefix, leaf)| {
        (&name[..prefix.len() + 1], leaf)
    });
    let (stem, suffix) = leaf
        .rfind('.')
        .filter(|&at| at > 0)
        .map_or((leaf, ""), |at| leaf.split_at(at));
    format!("{folder}{stem}~{}{suffix}", branch.replace('/', "+"))
}

fn previews(dir: &Path, name: &str, entry: &Entry) -> Result<Vec<(String, Entry)>> {
    let mut files = Vec::new();
    if entry.conflict && !config(dir, "merge.sideFiles", "true")?.eq_ignore_ascii_case("false") {
        for (branch, side) in &entry.sides {
            if branch != "ours"
                && let Some(e) = side
            {
                let path = preview_name(name, branch);
                work_path(dir, &path)?;
                files.push((path, e.clone()));
            }
        }
    }
    Ok(files)
}

pub(super) fn side_names(dir: &Path) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for (name, entry) in index(dir)? {
        for (side, _) in previews(dir, &name, &entry)? {
            if work_path(dir, &side)?.is_file() {
                names.insert(side);
            }
        }
    }
    Ok(names)
}

fn clean_previews(dir: &Path, name: &str, entry: &Entry) -> Result<()> {
    for (side, e) in previews(dir, name, entry)? {
        let path = work_path(dir, &side)?;
        if path.is_file() && fs::read(&path)? == e.bytes(dir)? {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

pub(super) fn remove_sides(dir: &Path, name: &str) -> Result<()> {
    if let Some(entry) = index(dir)?.get(name) {
        clean_previews(dir, name, entry)?;
    }
    Ok(())
}

pub(super) fn choose(dir: &Path, args: &[String]) -> Result<()> {
    let mut choice = None;
    let mut paths = Vec::new();
    let mut options = true;
    for arg in args {
        if options && arg == "--" {
            options = false;
        } else if options && arg == "--ours" {
            ensure!(choice.replace("ours").is_none(), "choose one side");
        } else if options && (arg == "--theirs" || arg.starts_with("--theirs=")) {
            ensure!(
                choice
                    .replace(arg.strip_prefix("--theirs=").unwrap_or(""))
                    .is_none(),
                "choose one side"
            );
        } else {
            paths.push(relative(dir, arg)?);
        }
    }
    let choice = choice.context("choose --ours or --theirs=<branch>")?;
    let mut idx = index(dir)?;
    let mut resolved = Vec::new();
    for (name, e) in &idx {
        if e.conflict && selected(name, &paths) {
            let which = if choice.is_empty() {
                ensure!(e.sides.len() == 2, "specify --theirs=<branch>");
                e.sides
                    .keys()
                    .find(|s| *s != "ours")
                    .context("missing other side")?
            } else {
                choice
            };
            let value = e
                .sides
                .get(which)
                .with_context(|| format!("unknown side {which} for {name}"))?;
            if let Some(v) = value {
                v.bytes(dir)?;
            }
            resolved.push((name.clone(), value.clone()));
        }
    }
    ensure!(!resolved.is_empty(), "no matching conflicts");
    for (name, value) in resolved {
        let old = idx.remove(&name).context("missing conflict")?;
        if let Some(mut e) = value {
            materialize(dir, &name, &mut e)?;
            idx.insert(name.clone(), e);
        } else {
            delete(dir, &name)?;
        }
        clean_previews(dir, &name, &old)?;
    }
    save(dir, &idx)
}

fn abort(dir: &Path) -> Result<()> {
    ensure!(dir.join("MERGE_HEAD").is_file(), "no merge in progress");
    let idx = index(dir)?;
    let mut original = head(dir)?;
    for (name, e) in &idx {
        clean_previews(dir, name, e)?;
    }
    replace(dir, &idx, &mut original, true)?;
    fs::remove_file(dir.join("MERGE_HEAD"))?;
    if dir.join("MERGE_MSG").try_exists()? {
        fs::remove_file(dir.join("MERGE_MSG"))?;
    }
    Ok(())
}

// Hunks use base-line coordinates. Touching changes conflict, including
// insertions on the same boundary. Identical changes need only be applied once.
fn merge_lines(base: &str, variants: &[String]) -> Option<String> {
    let lines: Vec<_> = base.split_inclusive('\n').collect();
    let mut hunks = Vec::new();
    for text in variants {
        let other: Vec<_> = text.split_inclusive('\n').collect();
        for op in capture_diff_slices(Algorithm::Myers, &lines, &other) {
            if op.tag() != DiffTag::Equal {
                let range = op.old_range();
                hunks.push((range.start, range.end, other[op.new_range()].concat()));
            }
        }
    }
    hunks.sort();
    hunks.dedup();
    let mut merged = String::new();
    let mut at = 0;
    for (i, (start, end, replacement)) in hunks.into_iter().enumerate() {
        if i > 0 && start <= at {
            return None;
        }
        merged.push_str(&lines[at..start].concat());
        merged.push_str(&replacement);
        at = end;
    }
    merged.push_str(&lines[at..].concat());
    Some(merged)
}

fn text(dir: &Path, entry: &Entry) -> Result<Option<String>> {
    if entry.kind != "blob" {
        return Ok(None);
    }
    Ok(String::from_utf8(entry.bytes(dir)?)
        .ok()
        .filter(|s| !s.contains('\0')))
}

fn text_merge(
    dir: &Path,
    base: Option<&Entry>,
    changed: &[Option<&Entry>],
) -> Result<Option<Entry>> {
    let Some(base) = base else { return Ok(None) };
    let Some(before) = text(dir, base)? else {
        return Ok(None);
    };
    let mut variants = Vec::new();
    let mut exec = base.exec;
    for e in changed {
        let Some(e) = e else { return Ok(None) };
        let Some(data) = text(dir, e)? else {
            return Ok(None);
        };
        variants.push(data);
        if e.exec != base.exec {
            exec = e.exec
        }
    }
    let Some(after) = merge_lines(&before, &variants) else {
        return Ok(None);
    };
    let id = object::put(dir, "blob", after.as_bytes())?;
    Ok(Some(Entry::new("blob", id, exec)))
}

fn combine(dir: &Path, base: &Index, sides: &BTreeMap<String, Index>) -> Result<Index> {
    let paths: BTreeSet<_> = base
        .keys()
        .chain(sides.values().flat_map(|idx| idx.keys()))
        .collect();
    let mut result = Index::new();
    for path in paths {
        let before = base.get(path);
        let mut changed = Vec::new();
        for idx in sides.values() {
            let candidate = idx.get(path);
            if candidate != before && !changed.contains(&candidate) {
                changed.push(candidate);
            }
        }
        let chosen = match changed.as_slice() {
            [] => before.cloned(),
            [only] => (*only).cloned(),
            _ => text_merge(dir, before, &changed)?.or_else(|| {
                Some(Entry {
                    conflict: true,
                    sides: sides
                        .iter()
                        .map(|(name, idx)| (name.clone(), idx.get(path).cloned()))
                        .collect(),
                    ..Entry::default()
                })
            }),
        };
        if let Some(entry) = chosen {
            result.insert(path.clone(), entry);
        }
    }
    Ok(result)
}

fn common(dir: &Path, current: &str, others: &[String]) -> Result<String> {
    let mut candidates = walk(dir, current)?;
    for other in others {
        let history: HashSet<_> = walk(dir, other)?.into_iter().collect();
        candidates.retain(|id| history.contains(id));
    }
    candidates
        .into_iter()
        .next()
        .context("cannot merge unrelated histories")
}

pub fn merge(dir: &Path, args: &[String]) -> Result<()> {
    if args == ["--abort"] {
        return abort(dir);
    }
    ensure!(
        !dir.join("MERGE_HEAD").try_exists()?,
        "merge already in progress"
    );
    let mut args = args.to_vec();
    let strategy = opt(&mut args, &["-s", "--strategy"])?;
    ensure!(
        strategy.as_deref().is_none_or(|s| s == "ours"),
        "unknown merge strategy"
    );
    let ours = strategy.is_some();
    let no_ff = flag(&mut args, &["--no-ff"]) || ours;
    let ff_only = flag(&mut args, &["--ff-only"]);
    let pause = flag(&mut args, &["--no-commit"]);
    let message = opt(&mut args, &["-m", "--message"])?;
    flag(&mut args, &["--"]);
    ensure!(
        !args.is_empty() && !args.iter().any(|s| s.starts_with('-')),
        "specify branches to merge"
    );
    let message = message.unwrap_or_else(|| format!("Merge {}", args.join(", ")));
    let idx = index(dir)?;
    require_clean(dir, &idx)?;
    let current = tip(dir)?;
    let mut heads = Vec::new();
    let mut names = Vec::new();
    for name in args {
        ensure!(
            name != "ours",
            "use refs/heads/ours to select the branch named ours"
        );
        let id = resolve(dir, &name)?;
        if heads.contains(&id) {
            continue;
        }
        if let Some(current) = &current
            && is_ancestor(dir, &id, current)?
        {
            continue;
        }
        heads.push(id);
        names.push(name);
    }
    if heads.is_empty() {
        println!("Already up to date");
        return Ok(());
    }
    if let [id] = heads.as_slice()
        && (!no_ff || current.is_none())
        && (current.is_none() || is_ancestor(dir, current.as_deref().context("missing HEAD")?, id)?)
    {
        let mut next = snapshot(dir, Some(id))?;
        replace(dir, &idx, &mut next, false)?;
        advance(dir, id, "merge: fast-forward")?;
        println!("Fast-forward");
        return Ok(());
    }
    ensure!(!ff_only, "cannot fast-forward");
    let current = current.context("missing HEAD")?;
    let mut result = if ours {
        idx.clone()
    } else {
        let base = snapshot(dir, Some(&common(dir, &current, &heads)?))?;
        let mut sides = BTreeMap::from([("ours".to_owned(), idx.clone())]);
        for (name, id) in names.into_iter().zip(&heads) {
            sides.insert(name, snapshot(dir, Some(id))?);
        }
        combine(dir, &base, &sides)?
    };

    let mut side_files = BTreeMap::new();
    let mut conflicts = Vec::new();
    for (name, e) in &result {
        if e.conflict {
            ensure!(
                idx.contains_key(name) || !work_path(dir, name)?.try_exists()?,
                "would overwrite untracked {name}"
            );
            conflicts.push(name.clone());
            for (side, entry) in previews(dir, name, e)? {
                ensure!(
                    !result.contains_key(&side)
                        && !work_path(dir, &side)?.try_exists()?
                        && !side_files.contains_key(&side),
                    "merge side file already exists: {side}"
                );
                entry.bytes(dir)?;
                side_files.insert(side, entry);
            }
        }
    }
    replace(dir, &idx, &mut result, false)?;
    atomic(
        &dir.join("MERGE_HEAD"),
        (heads.join("\n") + "\n").as_bytes(),
    )?;
    atomic(&dir.join("MERGE_MSG"), message.as_bytes())?;
    for (path, mut e) in side_files {
        materialize(dir, &path, &mut e)?;
    }
    if !conflicts.is_empty() {
        for name in conflicts {
            println!("CONFLICT: {name}")
        }
        bail!("resolve conflicts and commit, or use merge --abort");
    }
    if pause {
        return Ok(());
    }
    history::commit(dir, vec!["-m".to_owned(), message])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_lines_respects_boundaries() {
        let merge = |a: &str, b: &str| merge_lines("a\nb\nc", &[a.to_owned(), b.to_owned()]);
        assert_eq!(merge("A\nb\nc", "a\nb\nC"), Some("A\nb\nC".to_owned()));
        assert_eq!(merge("A\nb\nc", "a\nB\nc"), None);
        assert_eq!(merge("A\nb\nc", "A\nb\nc"), Some("A\nb\nc".to_owned()));
        assert_eq!(merge("a\nX\nb\nc", "a\nY\nb\nc"), None);
    }

    #[test]
    fn preview_stays_in_folder() {
        assert_eq!(
            preview_name("abc/声.wav", "edit/warm"),
            "abc/声~edit+warm.wav"
        );
        assert_eq!(preview_name(".notes", "bright"), ".notes~bright");
    }
}
