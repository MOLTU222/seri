//! Mark before sweep. Verification completes before any deletion is attempted.
use super::*;

type Roots = Vec<(String, String)>;

fn ref_kind(reference: &str) -> &'static str {
    if reference.starts_with("refs/tags/") {
        "tag-or-commit"
    } else {
        "commit"
    }
}

fn days(dir: &Path, key: &str, default: &str) -> Result<i64> {
    let value = config(dir, key, default)?.parse::<i64>()?;
    ensure!(value >= 0, "{key} cannot be negative");
    value
        .checked_mul(86_400)
        .context("expiration interval is too large")
}

fn index_entry(roots: &mut Roots, entry: &Value) -> Result<()> {
    let kind = string(&entry["kind"])?;
    ensure!(
        matches!(kind, "blob" | "audio"),
        "unexpected object type in index"
    );
    roots.push((string(&entry["id"])?.to_owned(), kind.to_owned()));
    Ok(())
}

fn roots(dir: &Path, mut expired: Option<&mut Vec<(PathBuf, String)>>) -> Result<Roots> {
    let mut roots = Vec::new();
    if let Some(id) = tip(dir)? {
        roots.push((id, "commit".to_owned()));
    }
    for name in ref_files(&dir.join("refs"))? {
        let reference = format!("refs/{name}");
        let id = read_ref(dir, &reference)?.context("missing reference")?;
        roots.push((id, ref_kind(&reference).to_owned()));
    }
    let merge = dir.join("MERGE_HEAD");
    if merge.try_exists()? {
        for id in fs::read_to_string(merge)?.lines() {
            roots.push((id.to_owned(), "commit".to_owned()));
        }
    }
    let index = dir.join("index");
    if index.try_exists()? {
        let data = object::parse_file(&fs::read(index)?)?;
        ensure!(data["version"] == 1, "invalid index version");
        let entries = data["entries"]
            .as_object()
            .context("invalid index entries")?;
        for e in entries.values() {
            if e["conflict"] == true {
                for side in e["sides"]
                    .as_object()
                    .context("invalid merge sides")?
                    .values()
                {
                    if !side.is_null() {
                        index_entry(&mut roots, side)?;
                    }
                }
            } else {
                index_entry(&mut roots, e)?;
            }
        }
    }
    let retention = days(dir, "gc.reflogExpireDays", "90")?;
    let logs = dir.join("logs");
    let cutoff = now().saturating_sub(retention);
    for name in ref_files(&logs)? {
        let path = logs.join(&name);
        let data = fs::read_to_string(&path)?;
        let mut kept = String::new();
        let mut changed = false;
        for line in data.lines() {
            let (data, _) = line.split_once('\t').context("missing reflog message")?;
            let mut fields = data.split_whitespace();
            let old = fields.next().context("missing reflog old ID")?;
            let new = fields.next().context("missing reflog new ID")?;
            let time = fields
                .next()
                .context("missing reflog timestamp")?
                .parse::<i64>()?;
            ensure!(
                valid_id(old)
                    && valid_id(new)
                    && fields.next().is_some()
                    && fields.next().is_none(),
                "invalid reflog entry in {name}"
            );
            if retention > 0 && time >= cutoff {
                if expired.is_some() {
                    kept.push_str(line);
                    kept.push('\n');
                }
                for id in [old, new] {
                    if id != ZERO {
                        roots.push((id.to_owned(), ref_kind(&name).to_owned()));
                    }
                }
            } else {
                changed = true;
            }
        }
        if changed && let Some(entries) = expired.as_mut() {
            entries.push((path, kept));
        }
    }
    Ok(roots)
}

fn verify(dir: &Path, mut pending: Roots) -> Result<BTreeMap<String, String>> {
    let mut seen = BTreeMap::new();
    while let Some((id, expected)) = pending.pop() {
        ensure!(valid_id(&id), "invalid object ID {id}");
        if !seen.contains_key(&id) {
            let obj = codec::read(dir, &id).with_context(|| format!("failed to verify {id}"))?;
            pending.extend(object::typed_links(&obj)?);
            if obj.kind == "audio" {
                audio::restore_to(dir, &object::parse(&obj.data)?, std::io::sink())
                    .with_context(|| format!("failed to verify audio {id}"))?;
            }
            seen.insert(id.clone(), obj.kind);
        }
        let kind = seen.get(&id).context("missing object")?;
        ensure!(
            expected.is_empty()
                || *kind == expected
                || (expected == "tag-or-commit" && matches!(kind.as_str(), "commit" | "tag")),
            "expected {expected}, found {kind} for {id}"
        );
    }
    Ok(seen)
}

fn gc(dir: &Path, now: bool) -> Result<()> {
    let _lock = remote::lock(dir)?;
    let ids = all_ids(dir)?;
    let mut expired = Vec::new();
    let mut pending = roots(dir, Some(&mut expired))?;
    let age = if now {
        0
    } else {
        days(dir, "gc.pruneExpireDays", "14")? as u64
    };
    if age > 0 {
        // Keep dependencies of recent records as well. A recent delta can
        // refer to a much older block that has just dropped out of history.
        for id in &ids {
            let modified = fs::metadata(object::path(dir, id))?.modified()?;
            if modified.elapsed().unwrap_or_default().as_secs() < age {
                pending.push((id.clone(), String::new()));
            }
        }
    }
    let live = verify(dir, pending)?;
    // An unrecognized local extension must never be silently discarded.
    // Check the whole sweep set before removing even its first dependency.
    verify(
        dir,
        ids.iter()
            .filter(|id| !live.contains_key(*id))
            .map(|id| (id.clone(), String::new()))
            .collect(),
    )?;
    // Expire log entries and objects in the same transaction. Otherwise
    // raising the retention period can resurrect references to deleted IDs.
    for (path, kept) in expired {
        recovery::metadata(dir, &path)?;
        if kept.is_empty() {
            fs::remove_file(path)?;
        } else {
            atomic(&path, kept.as_bytes())?;
        }
    }
    let mut pruned = 0;
    for id in ids {
        if !live.contains_key(&id) {
            recovery::metadata(dir, &object::path(dir, &id))?;
            fs::remove_file(object::path(dir, &id))?;
            pruned += 1;
        }
    }
    outln!("Kept {} objects, pruned {pruned}", live.len());
    Ok(())
}

pub(super) fn run(dir: &Path, cmd: &str, args: &[String]) -> Result<()> {
    match cmd {
        "gc" => {
            ensure!(
                args.is_empty() || args == ["--prune-now"],
                "usage: seri gc [--prune-now]"
            );
            gc(dir, !args.is_empty())
        }
        "fsck" => {
            ensure!(args.is_empty(), "usage: seri fsck");
            let mut pending = roots(dir, None)?;
            pending.extend(all_ids(dir)?.into_iter().map(|id| (id, String::new())));
            let seen = verify(dir, pending)?;
            outln!("Verified {} objects", seen.len());
            Ok(())
        }
        "count-objects" => {
            ensure!(
                args.is_empty() || args == ["-v"] || args == ["--verbose"],
                "usage: seri count-objects [-v]"
            );
            let ids = all_ids(dir)?;
            let mut total = 0u64;
            for id in &ids {
                total = total
                    .checked_add(fs::metadata(object::path(dir, id))?.len())
                    .context("repository size overflow")?;
            }
            outln!("{} objects, {total} bytes", ids.len());
            Ok(())
        }
        _ => bail!("unknown maintenance command"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_sweep_when_index_points_to_a_bad_object() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = init(root.path(), false)?;
        let keep = object::put(&dir, "blob", b"staged")?;
        let drop_id = object::put(&dir, "blob", b"orphan")?;
        let index = json!({"version":1,"entries":{"song":{"kind":"blob","id":keep}}});
        atomic(&dir.join("index"), &serde_json::to_vec(&index)?)?;
        let path = object::path(&dir, &keep);
        let backup = fs::read(&path)?;
        atomic(&path, b"bad")?;
        assert!(gc(&dir, true).is_err());
        assert!(object::path(&dir, &drop_id).is_file());
        atomic(&path, &backup)?;
        gc(&dir, true)?;
        assert!(path.is_file());
        assert!(!object::path(&dir, &drop_id).exists());
        Ok(())
    }

    #[test]
    fn graph_checks_types_even_when_already_visited() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = init(root.path(), true)?;
        let id = object::put(&dir, "blob", b"x")?;
        let pending = vec![(id.clone(), "tree".to_owned()), (id, "blob".to_owned())];
        assert!(verify(&dir, pending).is_err());
        Ok(())
    }
}
