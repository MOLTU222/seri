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

pub(super) fn clean_previews(
    dir: &Path,
    name: &str,
    entry: &Entry,
    changes: &mut Changes,
) -> Result<()> {
    for (side, e) in previews(dir, name, entry)? {
        let path = work_path(dir, &side)?;
        if path.is_file() && e.matches_path(dir, &path)? {
            changes.remove(&side)?;
        }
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
            resolved.push((name.clone(), value.clone()));
        }
    }
    ensure!(!resolved.is_empty(), "no matching conflicts");
    let mut changes = Changes::default();
    for (name, value) in resolved {
        let old = idx.remove(&name).context("missing conflict")?;
        if let Some(e) = value {
            changes.write(&name, &e)?;
            idx.insert(name.clone(), e);
        } else {
            changes.remove(&name)?;
        }
        clean_previews(dir, &name, &old, &mut changes)?;
    }
    changes.commit(dir, &mut idx)
}

// Only local bookkeeping. A path absent from this map was never changed by
// the merge. A path with None was deleted. Conflict entries retain the list
// of sides that can later be selected by checkout --ours/--theirs.
type Applied = BTreeMap<String, Option<Entry>>;

#[derive(serde::Serialize, serde::Deserialize)]
struct MergeState {
    head: String,
    parents: Vec<String>,
    applied: Applied,
}

fn changed_paths(original: &Index, result: &Index) -> Applied {
    let mut changes = BTreeMap::new();
    for (name, e) in result {
        if original.get(name) != Some(e) {
            changes.insert(name.clone(), Some(e.clone()));
        }
    }
    for name in original.keys() {
        if !result.contains_key(name) {
            changes.insert(name.clone(), None);
        }
    }
    changes
}

fn applied_paths(dir: &Path, current: &str, original: &Index) -> Result<Applied> {
    let heads: Vec<_> = fs::read_to_string(dir.join("MERGE_HEAD"))?
        .lines()
        .map(str::to_owned)
        .collect();
    ensure!(
        !heads.is_empty() && heads.iter().all(|id| valid_id(id)),
        "invalid MERGE_HEAD"
    );
    let state_file = dir.join("MERGE_STATE");
    ensure!(!state_file.is_symlink(), "invalid merge state");
    if state_file.try_exists()? {
        let state: MergeState =
            serde_json::from_value(object::parse_file(&fs::read(state_file)?)?)?;
        if state.head == current && state.parents == heads {
            return Ok(state.applied);
        }
    }
    // Older clients keep only MERGE_HEAD and MERGE_MSG. Reconstruct the
    // default merge from its parents instead of trusting a later user add.
    let base = snapshot(dir, Some(&common(dir, current, &heads)?))?;
    let mut sides = BTreeMap::from([("ours".to_owned(), original.clone())]);
    for id in heads {
        sides.insert(id.clone(), snapshot(dir, Some(&id))?);
    }
    Ok(changed_paths(original, &combine(dir, &base, &sides)?))
}

fn abort(dir: &Path) -> Result<()> {
    ensure!(dir.join("MERGE_HEAD").is_file(), "no merge in progress");
    let current = tip(dir)?.context("missing HEAD")?;
    let original = snapshot(dir, Some(&current))?;
    let mut idx = index(dir)?;
    let applied = applied_paths(dir, &current, &original)?;
    let mut changes = Changes::default();
    for (name, expected) in applied {
        let before = original.get(&name);
        let staged = idx.get(&name);
        if before == staged {
            continue;
        }
        // Conflicted paths initially keep the original working file. A
        // chosen side is reproducible, a custom staged resolution is not.
        let work = if let Some(conflict) = staged.filter(|e| e.conflict) {
            ensure!(
                expected.is_some_and(|e| e.conflict)
                    && conflict.sides.get("ours").and_then(Option::as_ref) == before,
                "inconsistent conflict for {name}"
            );
            clean_previews(dir, &name, conflict, &mut changes)?;
            before
        } else {
            ensure!(
                expected.as_ref() == staged
                    || expected.is_some_and(|e| {
                        e.conflict && e.sides.values().any(|side| side.as_ref() == staged)
                    }),
                "staged changes in {name} since merge; save them before aborting"
            );
            staged
        };
        let exists = work_path(dir, &name)?.try_exists()?;
        if exists {
            ensure!(
                match work {
                    Some(e) => clean(dir, &name, e)?,
                    None => false,
                },
                "local changes in {name} since merge; move the file aside before aborting"
            );
        }
        if let Some(entry) = before {
            if work != before || !exists {
                changes.write(&name, entry)?;
            }
            idx.insert(name, entry.clone());
        } else {
            if exists {
                changes.remove(&name)?;
            }
            idx.remove(&name);
        }
    }
    ensure!(!idx.values().any(|e| e.conflict), "incomplete merge state");
    changes.commit(dir, &mut idx)?;
    for name in ["MERGE_HEAD", "MERGE_MSG", "MERGE_STATE"] {
        let path = dir.join(name);
        if path.try_exists()? {
            recovery::metadata(dir, &path)?;
            fs::remove_file(path)?;
        }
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
        let ours = sides.get("ours").and_then(|s| s.get(path));
        let mut exec = before.is_some_and(|e| e.exec);
        for idx in sides.values() {
            let candidate = idx.get(path);
            if let Some(e) = candidate
                && before.is_none_or(|b| b.exec != e.exec)
            {
                exec = e.exec
            }
            if same_content(dir, candidate, before)? {
                continue;
            }
            let mut duplicate = false;
            for &prior in &changed {
                if same_content(dir, candidate, prior)? {
                    duplicate = true;
                    break;
                }
            }
            if !duplicate {
                changed.push(candidate)
            }
        }
        let chosen = match changed.as_slice() {
            [] => ours.cloned(),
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
        if let Some(mut entry) = chosen {
            if !entry.conflict {
                if same_content(dir, ours, Some(&entry))?
                    && let Some(ours) = ours
                {
                    entry = ours.clone()
                }
                entry.exec = exec;
            }
            result.insert(path.clone(), entry);
        }
    }
    Ok(result)
}

fn common(dir: &Path, current: &str, others: &[String]) -> Result<String> {
    let mut candidates: HashSet<_> = walk(dir, current)?.into_iter().collect();
    for other in others {
        let history: HashSet<_> = walk(dir, other)?.into_iter().collect();
        candidates.retain(|id| history.contains(id));
    }
    // Common ancestors include all their parents. Removing each direct
    // parent therefore removes every ancestor of a better common ancestor,
    // even when an older commit is nearer via a previous merge.
    let mut best = candidates.clone();
    for id in candidates {
        for parent in parents(&json_object(dir, &id, "commit")?)? {
            best.remove(&parent);
        }
    }
    ensure!(
        best.len() <= 1,
        "multiple merge bases; refusing an ambiguous merge"
    );
    best.into_iter()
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
    let single = args.len() == 1;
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
        // Keep the user-facing side name for pull while resolving its full ref.
        names.push(if single && valid_ref(&name) {
            name.strip_prefix("refs/remotes/")
                .unwrap_or(&name)
                .to_owned()
        } else {
            name
        });
    }
    if heads.is_empty() {
        outln!("Already up to date.");
        return Ok(());
    }
    if let [id] = heads.as_slice()
        && (!no_ff || current.is_none())
        && (current.is_none() || is_ancestor(dir, current.as_deref().context("missing HEAD")?, id)?)
    {
        let mut next = snapshot(dir, Some(id))?;
        replace(dir, &idx, &mut next, false)?;
        advance(dir, id, "merge: fast-forward")?;
        outln!("Fast-forward");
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

    let mut changes = Changes::default();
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
                    !result.contains_key(&side) && !work_path(dir, &side)?.try_exists()?,
                    "merge side file already exists: {side}"
                );
                changes.write(&side, &entry)?;
            }
        }
    }
    for name in ["MERGE_HEAD", "MERGE_MSG"] {
        recovery::metadata(dir, &dir.join(name))?;
    }
    if pause || !conflicts.is_empty() {
        let state = MergeState {
            head: current,
            parents: heads.clone(),
            applied: changed_paths(&idx, &result),
        };
        let path = dir.join("MERGE_STATE");
        recovery::metadata(dir, &path)?;
        atomic(&path, &serde_json::to_vec(&state)?)?;
    }
    replace_with(dir, &idx, &mut result, false, changes)?;
    atomic(
        &dir.join("MERGE_HEAD"),
        (heads.join("\n") + "\n").as_bytes(),
    )?;
    atomic(&dir.join("MERGE_MSG"), message.as_bytes())?;
    if !conflicts.is_empty() {
        for name in conflicts {
            outln!("CONFLICT: {name}")
        }
        bail!("resolve conflicts and commit, or use merge --abort");
    }
    if pause {
        return Ok(());
    }
    history::commit(dir, vec![format!("-m={message}")])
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
