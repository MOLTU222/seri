//! Staging, trees and working files. Tree and index paths are untrusted.
mod status;
mod transaction;
use super::*;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
pub(super) use status::renames;
pub(super) use transaction::Changes;
use unicode_normalization::UnicodeNormalization;

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Entry {
    pub kind: String,
    pub id: String,
    pub exec: bool,
    pub size: u64,
    pub mtime_ns: i64,
    pub sha256: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub conflict: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub sides: BTreeMap<String, Option<Entry>>,
}
impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.id == other.id
            && self.exec == other.exec
            && self.conflict == other.conflict
            && self.sides == other.sides
    }
}
impl Entry {
    pub fn new(kind: &str, id: String, exec: bool) -> Self {
        Self {
            kind: kind.to_owned(),
            id,
            exec,
            ..Self::default()
        }
    }
    fn check(&self) -> Result<()> {
        if self.conflict {
            ensure!(self.sides.contains_key("ours"), "conflict missing ours");
            for side in self.sides.values().flatten() {
                ensure!(!side.conflict, "nested conflict");
                side.check()?
            }
        } else {
            ensure!(
                self.sides.is_empty()
                    && matches!(self.kind.as_str(), "blob" | "audio")
                    && valid_id(&self.id),
                "bad index entry"
            )
        }
        Ok(())
    }
    pub fn bytes(&self, dir: &Path) -> Result<Vec<u8>> {
        ensure!(!self.conflict, "unresolved conflict");
        let o = codec::read(dir, &self.id)?;
        ensure!(o.kind == self.kind, "wrong file type");
        match o.kind.as_str() {
            "audio" => audio::restore(dir, &parse(&o.data)?),
            "blob" => Ok(o.data),
            _ => bail!("invalid file entry"),
        }
    }
    pub fn write_to(&self, dir: &Path, mut out: impl std::io::Write) -> Result<String> {
        ensure!(!self.conflict, "unresolved conflict");
        let o = codec::read(dir, &self.id)?;
        ensure!(o.kind == self.kind, "wrong file type");
        match o.kind.as_str() {
            "audio" => audio::restore_to(dir, &parse(&o.data)?, out),
            "blob" => {
                out.write_all(&o.data)?;
                Ok(object::sha256(&o.data))
            }
            _ => bail!("invalid file entry"),
        }
    }
    pub fn matches_path(&self, dir: &Path, path: &Path) -> Result<bool> {
        if self.kind == "audio" {
            let meta = json_object(dir, &self.id, "audio")?;
            if meta["file"]["exact"] == "samples" {
                return audio::matches_samples(dir, &meta, path);
            }
            // A mismatch is sufficient to protect a local edit. When the
            // digest agrees, also verify the stored recording (B.10.7).
            let digest = file_hash(path)?;
            return Ok(meta["file"]["sha256"] == digest
                && audio::restore_to(dir, &meta, std::io::sink())? == digest);
        }
        Ok(self.write_to(dir, std::io::sink())? == file_hash(path)?)
    }
    fn stat(&mut self, p: &Path, sum: String) -> Result<()> {
        let m = p.metadata()?;
        self.mtime_ns = mtime(&m);
        self.size = m.len();
        self.sha256 = sum;
        Ok(())
    }
}
pub(super) fn file_hash(path: &Path) -> Result<String> {
    let mut h = Sha256::new();
    std::io::copy(&mut fs::File::open(path)?, &mut h)?;
    Ok(hex::encode(h.finalize()))
}
pub(super) fn same_content(dir: &Path, a: Option<&Entry>, b: Option<&Entry>) -> Result<bool> {
    let (Some(a), Some(b)) = (a, b) else {
        return Ok(a == b);
    };
    ensure!(!a.conflict && !b.conflict, "unresolved conflict");
    if a.kind == b.kind && a.id == b.id {
        return Ok(true);
    }
    let key = |e: &Entry| -> Result<_> {
        if e.kind == "audio" {
            let value = json_object(dir, &e.id, "audio")?;
            return audio::content(dir, &value);
        }
        let bytes = e.bytes(dir)?;
        Ok((bytes.len(), object::sha256(&bytes)))
    };
    Ok(key(a)? == key(b)?)
}
pub(super) fn equivalent(dir: &Path, a: Option<&Entry>, b: Option<&Entry>) -> Result<bool> {
    Ok(a == b || (a.map(|e| e.exec) == b.map(|e| e.exec) && same_content(dir, a, b)?))
}
pub(super) type Index = BTreeMap<String, Entry>;

fn mtime(m: &fs::Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|s| s.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |s| s.as_nanos() as i64)
}
#[cfg(unix)]
fn executable(m: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    m.permissions().mode() & 0o111 != 0
}
#[cfg(not(unix))]
fn executable(_m: &fs::Metadata) -> bool {
    false
}
fn root(dir: &Path) -> Result<&Path> {
    dir.parent().context("missing work tree")
}
fn check_name(name: &str) -> Result<()> {
    ensure!(name.split('/').all(safe_part), "unsafe path: {name}");
    Ok(())
}
pub(super) fn work_path(dir: &Path, name: &str) -> Result<PathBuf> {
    check_name(name)?;
    // Keep historical Git metadata readable via show and removable from
    // the index via rm --cached, without ever writing into a Git repository.
    ensure!(
        !name
            .split('/')
            .any(|part| part.eq_ignore_ascii_case(".git")),
        "refusing to access Git metadata in the work tree: {name}"
    );
    let mut p = root(dir)?.to_owned();
    for part in name.split('/') {
        let mut child = p.join(part);
        // Preserve the on-disk spelling of a decomposed Unicode filename,
        // but use NFC consistently in tree objects and in the index.
        if !child.try_exists()? && !part.is_ascii() && p.is_dir() {
            let mut matching = None;
            for item in fs::read_dir(&p)? {
                let item = item?;
                if item
                    .file_name()
                    .to_str()
                    .is_some_and(|s| s.nfc().eq(part.chars()))
                {
                    ensure!(matching.is_none(), "ambiguous normalized filename {name}");
                    matching = Some(item.path());
                }
            }
            if let Some(path) = matching {
                child = path
            }
        }
        p = child;
        ensure!(!p.is_symlink(), "symlink in path {name}")
    }
    Ok(p)
}
pub(super) fn relative(dir: &Path, s: &str) -> Result<String> {
    let path = std::path::absolute(s)?;
    let mut parts = vec![];
    for part in path.strip_prefix(root(dir)?)?.components() {
        match part {
            std::path::Component::Normal(p) => parts.push(p.to_str().context("non-UTF-8 path")?),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop().context("outside working tree")?;
            }
            _ => bail!("unsafe path"),
        }
    }
    let name: String = parts.join("/").nfc().collect();
    if !name.is_empty() {
        check_name(&name)?
    }
    Ok(name)
}
pub(super) fn selected(name: &str, paths: &[String]) -> bool {
    paths.iter().any(|prefix| {
        prefix.is_empty()
            || name == prefix
            || name
                .strip_prefix(prefix)
                .is_some_and(|s| s.starts_with('/'))
    })
}
pub(super) fn index(dir: &Path) -> Result<Index> {
    let file = dir.join("index");
    if !file.try_exists()? {
        return Ok(Index::new());
    }
    let mut v = object::parse_file(&fs::read(file)?)?;
    ensure!(v["version"] == 1, "unsupported index version");
    let entries: Index = serde_json::from_value(v["entries"].take())?;
    for (p, e) in &entries {
        check_name(p)?;
        e.check()?
    }
    validate_names(dir, &entries)?;
    Ok(entries)
}
fn validate_names(dir: &Path, idx: &Index) -> Result<()> {
    if !folds_case(dir)? {
        return Ok(());
    }
    let mut spelling = std::collections::HashMap::new();
    for name in idx.keys() {
        for prefix in name
            .match_indices('/')
            .map(|(i, _)| &name[..i])
            .chain(std::iter::once(name.as_str()))
        {
            if let Some(first) = spelling.insert(prefix.to_lowercase(), prefix) {
                ensure!(first == prefix, "case collision: {first} and {prefix}");
            }
        }
    }
    Ok(())
}
pub(super) fn save(dir: &Path, idx: &Index) -> Result<()> {
    recovery::metadata(dir, &dir.join("index"))?;
    validate_names(dir, idx)?;
    let mut entries = serde_json::to_value(idx)?;
    for (name, e) in idx {
        if e.conflict {
            entries[name] = json!({"conflict":true,"sides":e.sides})
        }
    }
    atomic(
        &dir.join("index"),
        &serde_json::to_vec(&json!({"version":1,"entries":entries}))?,
    )
}

pub(super) fn snapshot(dir: &Path, id: Option<&str>) -> Result<Index> {
    let mut out = Index::new();
    let Some(id) = id else { return Ok(out) };
    let commit = json_object(dir, id, "commit")?;
    let mut pending = vec![(String::new(), string(&commit["tree"])?.to_owned())];
    while let Some((prefix, tree)) = pending.pop() {
        let v = json_object(dir, &tree, "tree")?;
        for e in arr(&v["entries"])? {
            let name = format!("{}{}", prefix, string(&e["name"])?);
            check_name(&name)?;
            ensure!(name.len() <= 32767, "path too long");
            let id = string(&e["id"])?.to_owned();
            let kind = string(&e["kind"])?;
            if kind == "tree" {
                pending.push((name + "/", id))
            } else {
                out.insert(name, Entry::new(kind, id, e["exec"] == true));
            }
        }
    }
    Ok(out)
}
pub(super) fn head(dir: &Path) -> Result<Index> {
    snapshot(dir, tip(dir)?.as_deref())
}
pub(super) fn write_tree(dir: &Path, idx: &Index) -> Result<String> {
    let mut folders: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    folders.entry(String::new()).or_default();
    for (name, e) in idx {
        ensure!(!e.conflict, "unresolved: {name}");
        let o = codec::read(dir, &e.id)?;
        ensure!(o.kind == e.kind, "invalid object type {name}");
        let (parent, leaf) = name.rsplit_once('/').unwrap_or(("", name));
        folders.entry(parent.to_owned()).or_default().insert(
            leaf.into(),
            json!({"name":leaf,"kind":e.kind,"id":e.id,"exec":e.exec}),
        );
    }
    while let Some((name, entries)) = folders.pop_last() {
        let tree = json!({"entries":entries.into_values().collect::<Vec<_>>()});
        let id = object::put(dir, "tree", &serde_json::to_vec(&tree)?)?;
        if name.is_empty() {
            return Ok(id);
        }
        let (parent, leaf) = name.rsplit_once('/').unwrap_or(("", &name));
        ensure!(
            folders
                .entry(parent.to_owned())
                .or_default()
                .insert(
                    leaf.into(),
                    json!({"name":leaf,"id":id,"kind":"tree","exec":false})
                )
                .is_none(),
            "file/directory collision"
        );
    }
    bail!("missing root tree")
}

fn ignores(dir: &Path) -> Result<Gitignore> {
    let mut b = GitignoreBuilder::new(root(dir)?);
    b.case_insensitive(folds_case(dir)?)?;
    // Read user patterns last so an explicit !pattern can undo defaults.
    for pattern in [
        "*.pk",
        "*.reapeaks",
        "*.peak",
        "*.asd",
        "*.tmp",
        ".DS_Store",
        "Thumbs.db",
    ] {
        b.add_line(None, pattern)?;
    }
    let file = root(dir)?.join(".seriignore");
    if file.is_file()
        && !file.is_symlink()
        && let Some(err) = b.add(file)
    {
        return Err(err.into());
    }
    Ok(b.build()?)
}
pub(super) fn attributes(dir: &Path, name: &str) -> Result<(bool, bool)> {
    let file = root(dir)?.join(".seriattributes");
    let (mut audio, mut exact) = (true, true);
    if file.is_file() && !file.is_symlink() {
        for line in fs::read_to_string(file)?.lines() {
            let mut fields = line.split_whitespace();
            let Some(pattern) = fields.next() else {
                continue;
            };
            if pattern.starts_with('#') {
                continue;
            }
            let mut b = GitignoreBuilder::new(root(dir)?);
            b.case_insensitive(folds_case(dir)?)?;
            b.add_line(None, pattern)?;
            if b.build()?.matched(name, false).is_ignore() {
                for attr in fields {
                    match attr {
                        "-audio" => audio = false,
                        "audio" => audio = true,
                        "exact-bytes" => exact = true,
                        "samples" => exact = false,
                        "-samples" | "-exact-bytes" => exact = true,
                        _ => {}
                    }
                }
            }
        }
    }
    Ok((audio, exact))
}
// An unedited init example may be replaced by a tracked rules file on
// the first pull. Any change makes it an ordinary protected local file.
fn init_rules(name: &str, path: &Path) -> Result<bool> {
    Ok(name == ".seriignore"
        && path.is_file()
        && !path.is_symlink()
        && path.metadata()?.len() == IGNORE_TEMPLATE.len() as u64
        && fs::read(path)? == IGNORE_TEMPLATE)
}

fn untracked(dir: &Path, idx: &Index) -> Result<BTreeSet<String>> {
    let mut pending = vec![String::new()];
    let mut paths = BTreeSet::new();
    let folded = if folds_case(dir)? {
        idx.keys().map(|n| n.to_lowercase()).collect::<HashSet<_>>()
    } else {
        HashSet::new()
    };
    let ignore = ignores(dir)?;
    let sides = merge::side_names(dir)?;
    while let Some(prefix) = pending.pop() {
        let folder = if prefix.is_empty() {
            root(dir)?.to_owned()
        } else {
            work_path(dir, prefix.trim_end_matches('/'))?
        };
        let mut seen = BTreeSet::new();
        for item in fs::read_dir(folder)? {
            let item = item?;
            let kind = item.file_type()?;
            let leaf = item
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid filename"))?;
            if leaf.eq_ignore_ascii_case(".seri")
                || leaf.eq_ignore_ascii_case(".git")
                || kind.is_symlink()
            {
                continue;
            }
            let name: String = format!("{prefix}{leaf}").nfc().collect();
            ensure!(
                seen.insert(name.clone()),
                "ambiguous normalized filename {name}"
            );
            if ignore.matched(&name, kind.is_dir()).is_ignore() || sides.contains(&name) {
                continue;
            }
            if kind.is_dir() {
                pending.push(name + "/")
            } else if kind.is_file()
                && !idx.contains_key(&name)
                && !folded.contains(&name.to_lowercase())
            {
                if init_rules(&name, &item.path())? {
                    continue;
                }
                paths.insert(name);
            }
        }
    }
    Ok(paths)
}
pub(super) fn clean(dir: &Path, name: &str, e: &Entry) -> Result<bool> {
    let p = work_path(dir, name)?;
    if e.conflict || !p.is_file() {
        return Ok(false);
    }
    let meta = p.metadata()?;
    if cfg!(unix) && executable(&meta) != e.exec {
        return Ok(false);
    }
    // Copies and sync tools can preserve the original timestamp even when
    // every sample changes. A stat match alone must never permit replacement.
    if !e.matches_path(dir, &p)? {
        return Ok(false);
    }
    let after = p.metadata()?;
    Ok(meta.len() == after.len() && meta.modified()? == after.modified()?)
}
pub(super) fn require_clean(dir: &Path, idx: &Index) -> Result<()> {
    ensure!(head(dir)? == *idx, "staged changes would be overwritten");
    for (p, e) in idx {
        ensure!(clean(dir, p, e)?, "local changes in {p}")
    }
    Ok(())
}
pub(super) fn stage(dir: &Path, mut args: Vec<String>, tracked: bool) -> Result<()> {
    let mut idx = index(dir)?;
    let committed = head(dir)?;
    let renormalize = flag(&mut args, &["--renormalize"]);
    let settings = [
        (["--block"], "block.seconds", "30"),
        (["--carry"], "block.carry", "1"),
        (["--restart"], "block.restart", "4"),
        (["--effort"], "core.effort", "fast"),
    ];
    let mut values = vec![];
    for (flags, key, default) in settings {
        values.push(opt(&mut args, &flags)?.unwrap_or(config(dir, key, default)?))
    }
    ensure!(
        matches!(values[3].as_str(), "fast" | "max"),
        "invalid effort"
    );
    let policy = object::Policy {
        max_depth: config(dir, "core.keyframeInterval", "8")?
            .parse::<u64>()?
            .min(64) as u8,
        try_gain: values[3] == "max",
    };
    let settings = audio::Settings {
        budget: config(dir, "core.budgetFactor", "3")?.parse()?,
        seconds: values[0].parse()?,
        carry: values[1].parse()?,
        restart: values[2].parse()?,
        policy,
    };
    let all = flag(&mut args, &["-A", "--all"]);
    flag(&mut args, &["--"]);
    let paths = if tracked || (all && args.is_empty()) {
        vec![String::new()]
    } else {
        args.iter()
            .map(|s| relative(dir, s))
            .collect::<Result<Vec<_>>>()?
    };
    let mut names: BTreeSet<_> = idx.keys().cloned().collect();
    if !tracked {
        names.extend(untracked(dir, &idx)?)
    }
    ensure!(!paths.is_empty(), "specify paths to add");
    for p in &paths {
        ensure!(
            p.is_empty() || names.iter().any(|s| selected(s, std::slice::from_ref(p))),
            "path not found or ignored: {p}"
        )
    }
    let mut changes = Changes::default();
    for name in names {
        if !selected(&name, &paths) {
            continue;
        }
        let path = work_path(dir, &name)?;
        let old = idx.get(&name);
        if let Some(e) = old.filter(|e| e.conflict) {
            merge::clean_previews(dir, &name, e, &mut changes)?;
        }
        if path.is_file() {
            let (use_audio, exact) = attributes(dir, &name)?;
            let before = path.metadata()?;
            let unchanged = || -> Result<()> {
                let after = path.metadata()?;
                ensure!(
                    before.len() == after.len() && before.modified()? == after.modified()?,
                    "{name} changed while it was being read (file is being written)"
                );
                Ok(())
            };
            if !renormalize
                && let Some(e) = old
                && clean(dir, &name, e)?
            {
                unchanged()?;
                continue;
            }
            let parent = committed
                .get(&name)
                .filter(|e| e.kind == "audio")
                .map(|e| json_object(dir, &e.id, "audio"))
                .transpose()?;
            let audio = if use_audio {
                audio::import_path(dir, &path, exact, settings, parent.as_ref())?
            } else {
                None
            };
            let exec = if cfg!(unix) {
                executable(&path.metadata()?)
            } else {
                old.is_some_and(|e| e.exec)
            };
            let mut e = if let Some(k) = audio {
                Entry::new("audio", k, exec)
            } else {
                ensure!(before.len() <= 1 << 32, "blob exceeds format limit");
                let data = fs::read(&path)?;
                let base = committed
                    .get(&name)
                    .filter(|e| e.kind == "blob")
                    .map(|e| e.id.as_str());
                Entry::new(
                    "blob",
                    object::store(dir, "blob", &data, base, policy)?,
                    exec,
                )
            };
            let sum = if e.kind == "audio" {
                string(&json_object(dir, &e.id, "audio")?["file"]["sha256"])?.to_owned()
            } else {
                file_hash(&path)?
            };
            if !renormalize
                && let Some(prev) = old.filter(|e| !e.conflict)
                && same_content(dir, Some(prev), Some(&e))?
            {
                e = prev.clone();
                e.exec = exec;
            }
            e.stat(&path, sum)?;
            unchanged()?;
            if !tracked {
                outln!("  {name}: {} ({} bytes)", e.kind, e.size);
            }
            idx.insert(name.clone(), e);
        } else {
            idx.remove(&name);
        }
    }
    changes.commit(dir, &mut idx)
}

pub(super) fn replace(dir: &Path, old: &Index, next: &mut Index, force: bool) -> Result<()> {
    replace_with(dir, old, next, force, Changes::default())
}

/// Include the conflict previews in the same transaction as the tracked files.
pub(super) fn replace_with(
    dir: &Path,
    old: &Index,
    next: &mut Index,
    force: bool,
    mut changes: Changes,
) -> Result<()> {
    validate_names(dir, next)?;
    for (name, e) in next.iter_mut() {
        let p = work_path(dir, name)?;

        if e.conflict {
            continue;
        }
        if !force
            && let Some(prev) = old.get(name)
            && !prev.conflict
            && equivalent(dir, Some(e), Some(prev))?
        {
            e.size = prev.size;
            e.mtime_ns = prev.mtime_ns;
            e.sha256.clone_from(&prev.sha256);
            continue;
        }
        ensure!(
            old.contains_key(name) || !p.try_exists()? || init_rules(name, &p)?,
            "error: The following untracked working tree files would be overwritten by checkout:\n\t{name}\nPlease move or remove them before you switch branches.\nAborting"
        );
        changes.write(name, e)?;
    }
    for name in old.keys() {
        if !next.contains_key(name) {
            changes.remove(name)?;
        }
    }
    changes.commit(dir, next)
}
pub(super) fn restore(dir: &Path, mut args: Vec<String>, overlay: bool) -> Result<()> {
    let source = opt(&mut args, &["--source", "-s"])?;
    let staged = flag(&mut args, &["--staged", "-S"]);
    let work = flag(&mut args, &["--worktree", "-W"]) || !staged;
    flag(&mut args, &["--"]);
    let mut idx = index(dir)?;
    let snap = if let Some(rev) = source {
        snapshot(dir, Some(&resolve(dir, &rev)?))?
    } else if staged {
        head(dir)?
    } else {
        idx.clone()
    };
    let paths = args
        .iter()
        .map(|p| relative(dir, p))
        .collect::<Result<Vec<_>>>()?;
    // Path checkout overlays the source on the index and work tree.
    // Restore also removes tracked paths that disappeared in the source.
    let names: BTreeSet<_> = snap
        .keys()
        .chain(idx.keys().filter(|_| !overlay))
        .filter(|s| selected(s, &paths))
        .cloned()
        .collect();
    ensure!(!names.is_empty(), "no matching paths");
    for path in &paths {
        ensure!(
            names
                .iter()
                .any(|s| selected(s, std::slice::from_ref(path))),
            "path not found: {path}"
        );
    }
    let mut changes = Changes::default();
    for name in names {
        if let Some(e) = snap.get(&name).cloned() {
            ensure!(!e.conflict, "unresolved conflict: {name}");
            if work {
                changes.write(&name, &e)?;
            }
            if staged || idx.get(&name) == Some(&e) {
                idx.insert(name, e);
            }
        } else {
            if work {
                changes.remove(&name)?;
            }
            if staged {
                idx.remove(&name);
            }
        }
    }
    changes.commit(dir, &mut idx)
}
pub(super) fn run(dir: &Path, cmd: &str, mut args: Vec<String>) -> Result<()> {
    match cmd {
        "status" => {
            let short = flag(&mut args, &["--short", "-s"]);
            ensure!(args.is_empty(), "usage: seri status [-s | --short]");
            status::show(dir, short)
        }
        "add" => stage(dir, args, false),
        "restore" => restore(dir, args, false),
        "rm" => {
            let cached = flag(&mut args, &["--cached"]);
            let force = flag(&mut args, &["-f", "--force"]);
            let recursive = flag(&mut args, &["-r"]);
            flag(&mut args, &["--"]);
            let mut idx = index(dir)?;
            let paths = args
                .iter()
                .map(|p| relative(dir, p))
                .collect::<Result<Vec<_>>>()?;
            let names: Vec<_> = idx
                .keys()
                .filter(|s| paths.contains(*s) || (recursive && selected(s, &paths)))
                .cloned()
                .collect();
            ensure!(!names.is_empty(), "nothing to remove");
            let base = head(dir)?;
            for name in &names {
                ensure!(
                    cached
                        || force
                        || (base.get(name) == idx.get(name) && clean(dir, name, &idx[name])?),
                    "local changes in {name}"
                )
            }
            let mut changes = Changes::default();
            for name in &names {
                if !cached {
                    changes.remove(name)?;
                }
                if let Some(old) = idx.remove(name)
                    && !cached
                {
                    merge::clean_previews(dir, name, &old, &mut changes)?;
                }
            }
            changes.commit(dir, &mut idx)?;
            for name in names {
                outln!("rm '{name}'");
            }
            Ok(())
        }
        "mv" => {
            ensure!(args.len() == 2, "usage: seri mv old new");
            let a = relative(dir, &args[0])?;
            let b = relative(dir, &args[1])?;
            let mut idx = index(dir)?;
            let e = idx.remove(&a).context("untracked source")?;
            let dest = work_path(dir, &b)?;
            ensure!(
                !dest.try_exists()? && !idx.contains_key(&b),
                "destination exists"
            );
            idx.insert(b.clone(), e);
            transaction::rename(dir, &a, &b, &idx)
        }
        _ => bail!("unknown command"),
    }
}

#[cfg(test)]
mod volume_tests {
    use super::*;

    #[test]
    fn aliases_and_unborn_branch() -> Result<()> {
        let t = tempfile::tempdir()?;
        let d = init(t.path(), false)?;
        assert!(checked_out(&d, "MAIN")?);
        let main = d.join("refs/heads/main");
        fs::create_dir_all(main.parent().unwrap())?;
        fs::write(&main, "a".repeat(64))?;
        if !folds_case(&d)? {
            fs::write(d.join("refs/heads/MAIN"), "a".repeat(64))?;
            assert!(!checked_out(&d, "MAIN")?);
        } else {
            assert!(checked_out(&d, "MAIN")?);
            assert!(check_spelling(&d, &d.join("refs/heads/MAIN")).is_err());
        }
        // Sandboxed Windows and some volumes disallow creating hard links.
        match fs::hard_link(main, d.join("refs/heads/alias")) {
            Ok(()) => assert!(checked_out(&d, "alias")?),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                assert!(!checked_out(&d, "alias")?);
            }
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    #[test]
    fn patterns_and_directory_prefixes_use_volume_case() -> Result<()> {
        let t = tempfile::tempdir()?;
        let d = init(t.path(), false)?;
        let folded = folds_case(&d)?;
        fs::write(t.path().join(".seriignore"), "*.mix")?;
        fs::write(t.path().join(".seriattributes"), "*.flac samples")?;
        assert_eq!(ignores(&d)?.matched("a.MIX", false).is_ignore(), folded);
        assert_eq!(attributes(&d, "a.FLAC")?, (true, !folded));
        let mut idx = Index::new();
        idx.insert("A/1".into(), Entry::default());
        idx.insert("a/2".into(), Entry::default());
        assert_eq!(validate_names(&d, &idx).is_err(), folded);
        Ok(())
    }
}
