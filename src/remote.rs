//! Sending and receiving complete seri object graphs (B.7, B.9).
mod server;
mod wire;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::json;

use crate::{codec, object, repo};
use server::Advertisement;
use wire::Peer;

fn section(line: &str) -> Option<&str> {
    line.trim()
        .strip_prefix('[')?
        .strip_suffix(']')
        .map(str::trim)
}

fn config_value(dir: &Path, group: &str, key: &str) -> Result<Option<String>> {
    let cfg = fs::read_to_string(dir.join("config"))?;
    let mut in_group = false;
    for line in cfg.lines() {
        if let Some(s) = section(line) {
            in_group = s == group;
        } else if in_group
            && let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case(key)
        {
            return Ok(Some(v.trim().to_owned()));
        }
    }
    Ok(None)
}

fn remote_section(name: &str) -> Result<String> {
    ensure!(
        !name.contains(['/', '"', '[', ']'])
            && repo::valid_ref(&format!("refs/remotes/{name}/main")),
        "invalid remote name"
    );
    Ok(format!("remote \"{name}\""))
}

fn url(dir: &Path, name: &str) -> Result<String> {
    config_value(dir, &remote_section(name)?, "url")?
        .with_context(|| format!("unknown remote {name:?}"))
}

fn add_remote(dir: &Path, name: &str, address: &str) -> Result<()> {
    let file = dir.join("config");
    let mut cfg = fs::read_to_string(&file)?;
    let group = remote_section(name)?;
    ensure!(
        !cfg.lines().any(|line| section(line) == Some(&group)),
        "remote {name} already exists"
    );
    cfg.push_str(&format!(
        "\n[{group}]\n\turl = {}\n",
        wire::location(address)?
    ));
    object::atomic(&file, cfg.as_bytes())
}

fn remote(dir: &Path, args: &[String]) -> Result<()> {
    match args {
        [op, name, address] if op == "add" => add_remote(dir, name, address),
        [op, name] if op == "remove" || op == "rm" => {
            let file = dir.join("config");
            let cfg = fs::read_to_string(&file)?;
            let group = remote_section(name)?;
            let (mut skip, mut found) = (false, false);
            let mut new = String::new();
            for line in cfg.split_inclusive('\n') {
                if let Some(s) = section(line) {
                    skip = s == group;
                    found |= skip;
                }
                if !skip {
                    new.push_str(line);
                }
            }
            ensure!(found, "unknown remote {name}");
            object::atomic(&file, new.as_bytes())
        }
        [] | [_] if args.first().is_none_or(|s| s == "-v" || s == "--verbose") => {
            let cfg = fs::read_to_string(dir.join("config"))?;
            for group in cfg.lines().filter_map(section) {
                if let Some(name) = group
                    .strip_prefix("remote \"")
                    .and_then(|s| s.strip_suffix('"'))
                {
                    if args.is_empty() {
                        outln!("{name}");
                    } else {
                        let address = url(dir, name)?;
                        outln!("{name}\t{address} (fetch)\n{name}\t{address} (push)");
                    }
                }
            }
            Ok(())
        }
        _ => bail!("usage: seri remote [-v | add <name> <url> | remove <name>]"),
    }
}

pub(crate) fn lock(dir: &Path) -> Result<File> {
    // The lock belongs to the open handle. Keep the file so concurrent
    // openers cannot acquire independent locks on different inodes.
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("remote.lock"))?;
    file.try_lock()
        .context("repository busy receiving objects")?;
    Ok(file)
}

// A later delta in the same transfer may read an earlier record, so verified
// objects are visible during the transfer. Only keys created here roll back.
struct Batch<'a> {
    dir: &'a Path,
    created: HashMap<String, String>,
}

impl<'a> Batch<'a> {
    fn new(dir: &'a Path) -> Self {
        Self {
            dir,
            created: HashMap::new(),
        }
    }
    fn insert(&mut self, id: &str, kind: &str, record: &[u8]) -> Result<()> {
        ensure!(object::valid_id(id), "invalid object ID");
        let path = object::path(self.dir, id);
        ensure!(
            !self.dir.join("objects").is_symlink()
                && !path.parent().is_some_and(Path::is_symlink)
                && !path.is_symlink(),
            "symbolic link in object path"
        );
        if path.try_exists()? {
            codec::read(self.dir, id)?;
        } else {
            object::atomic(&path, record)?;
            self.created.insert(id.to_owned(), kind.to_owned());
        }
        Ok(())
    }
    fn commit(mut self) -> Result<()> {
        // Fetch sees the audio descriptor before its parts and PCM blocks.
        // Validate complete files once those links have arrived, while the
        // rollback guard still owns all objects created by this transfer.
        for (id, kind) in &self.created {
            if kind == "audio" {
                let obj = codec::read(self.dir, id)?;
                crate::audio::restore(self.dir, &object::parse(&obj.data)?)
                    .with_context(|| format!("invalid received audio {id}"))?;
            }
        }
        self.created.clear();
        Ok(())
    }
}
impl Drop for Batch<'_> {
    fn drop(&mut self) {
        for id in self.created.keys() {
            let _ = fs::remove_file(object::path(self.dir, id));
        }
    }
}

fn tracking(dir: &Path, remote: &str, branch: &str) -> Result<PathBuf> {
    repo::ref_path(dir, &format!("refs/remotes/{remote}/{branch}"))
}

fn receive(batch: &mut Batch<'_>, peer: &mut Peer, tips: &Advertisement) -> Result<()> {
    let dir = batch.dir;
    let mut todo = tips
        .refs
        .values()
        .map(|id| (id.clone(), None, 0))
        .collect::<Vec<_>>();
    if let Some(id) = tips.head.as_ref().filter(|s| object::valid_id(s)) {
        todo.push((id.clone(), None, 0));
    }
    let mut done = HashMap::new();
    let mut expected = HashMap::new();
    let mut active = HashSet::new();
    while let Some((id, pending, depth)) = todo.pop() {
        if done.contains_key(&id) {
            continue;
        }
        ensure!(
            depth <= 64 && object::valid_id(&id),
            "invalid object dependency"
        );
        let obj = if object::path(dir, &id).try_exists()? {
            let obj = codec::read(dir, &id)?;
            if obj.kind == "commit" {
                done.insert(id, obj.kind);
                continue;
            }
            obj
        } else {
            let record = if let Some(record) = pending {
                active.remove(&id);
                record
            } else {
                ensure!(active.insert(id.clone()), "cyclic record dependency");
                let record = peer.get(&id)?;
                let deps = codec::dependencies(&record)?;
                if !deps.is_empty() {
                    todo.push((id, Some(record), depth));
                    todo.extend(deps.into_iter().map(|dep| (dep, None, depth + 1)));
                    continue;
                }
                active.remove(&id);
                record
            };
            let obj = codec::decode(dir, &record)?;
            ensure!(
                object::id(&obj.kind, &obj.data) == id,
                "wrong object received for {id}"
            );
            batch.insert(&id, &obj.kind, &record)?;
            obj
        };
        for (child, kind) in object::typed_links(&obj)? {
            if let Some(previous) = expected.insert(child.clone(), kind.clone()) {
                ensure!(previous == kind, "conflicting object types for {child}");
            }
            todo.push((child, None, 0));
        }
        done.insert(id, obj.kind);
    }
    for (id, kind) in expected {
        ensure!(
            done.get(&id) == Some(&kind),
            "wrong type for {id}: expected {kind}"
        );
    }
    server::verify_tips(dir, tips)
}

fn fetch(dir: &Path, name: &str) -> Result<Advertisement> {
    let (peer, tips) = advertise(&url(dir, name)?)?;
    fetch_from(dir, name, peer, tips)
}

fn advertise(address: &str) -> Result<(Peer, Advertisement)> {
    let mut peer = Peer::open(address)?;
    let tips = Advertisement::from_json(&peer.request(json!({"op":"refs"}))?)?;
    Ok((peer, tips))
}

fn fetch_from(
    dir: &Path,
    name: &str,
    mut peer: Peer,
    tips: Advertisement,
) -> Result<Advertisement> {
    let _lock = lock(dir)?;
    let mut batch = Batch::new(dir);
    receive(&mut batch, &mut peer, &tips)?;
    peer.bye()?;
    let mut updates = Vec::new();
    for (reference, id) in &tips.refs {
        if let Some(branch) = reference.strip_prefix("refs/heads/") {
            updates.push((tracking(dir, name, branch)?, id));
        } else {
            let path = repo::ref_path(dir, reference)?;
            if !path.try_exists()? {
                updates.push((path, id));
            }
        }
    }
    let n = batch.created.len();
    batch.commit()?;
    for (path, id) in updates {
        object::atomic(&path, format!("{id}\n").as_bytes())?;
    }
    outln!("Fetched {n} objects from {name}");
    Ok(tips)
}

fn query(peer: &mut Peer, known: &mut HashMap<String, bool>, ids: &[String]) -> Result<()> {
    for group in ids.chunks(2048) {
        let ask: Vec<_> = group.iter().filter(|id| !known.contains_key(*id)).collect();
        if ask.is_empty() {
            continue;
        }
        let reply = peer.request(json!({"op":"has","ids":ask}))?;
        let has = reply["has"].as_array().context("expected has array")?;
        ensure!(has.len() == ask.len(), "wrong length of has array");
        for (id, value) in ask.into_iter().zip(has) {
            known.insert(id.clone(), value.as_bool().context("invalid has value")?);
        }
    }
    Ok(())
}

// Iterative postorder traversal keeps the call stack independent of history
// length. Query siblings together to avoid one round trip per audio block.
fn outgoing(dir: &Path, peer: &mut Peer, roots: &[String]) -> Result<Vec<String>> {
    let mut known = HashMap::new();
    let mut seen = HashSet::new();
    let mut pending: Vec<_> = roots.iter().map(|id| (id.clone(), false)).collect();
    let mut order = Vec::new();
    query(peer, &mut known, roots)?;
    while let Some((id, done)) = pending.pop() {
        if done {
            order.push(id);
            continue;
        }
        if !seen.insert(id.clone()) || known.get(&id) == Some(&true) {
            continue;
        }
        let obj = codec::read(dir, &id)?;
        let links = object::links(&obj)?;
        query(peer, &mut known, &links)?;
        pending.push((id, true));
        pending.extend(links.into_iter().map(|id| (id, false)));
    }
    Ok(order)
}

fn push(dir: &Path, name: &str, requested: Option<&str>, tags: bool, force: bool) -> Result<()> {
    let current = repo::branch(dir)?;
    let mut local = server::refs(dir)?;
    let mut send = BTreeMap::new();
    let mut branch = None;
    // A named branch takes precedence over a tag with the same short name.
    // Only an explicit argument may select a tag instead of the current branch.
    if let Some(target) = requested.or(current.as_deref()) {
        let head = format!("refs/heads/{target}");
        ensure!(repo::valid_ref(&head), "invalid branch or tag name");
        if let Some(tip) = local.remove(&head) {
            branch = Some((target, head, tip));
        } else if requested.is_some() {
            let tag = format!("refs/tags/{target}");
            let tip = local
                .remove(&tag)
                .with_context(|| format!("unknown local branch or tag: {target}"))?;
            send.insert(tag, tip);
        } else {
            ensure!(tags, "unknown local branch: {target}");
        }
    } else {
        ensure!(tags, "specify a branch or tag for detached HEAD");
    }
    if tags {
        send.extend(
            local
                .into_iter()
                .filter(|(r, _)| r.starts_with("refs/tags/")),
        );
    }
    let (mut peer, tips) = advertise(&url(dir, name)?)?;
    // Exclude conflicting refs from the transfer itself. Other refs still
    // advance, and the caller gets a failure after their updates complete.
    let mut rejected = Vec::new();
    let mut track = None;
    if let Some((target, head, tip)) = branch {
        if !force
            && let Some(old) = tips.refs.get(&head)
            && old != &tip
            && (!object::path(dir, old).is_file() || !repo::is_ancestor(dir, old, &tip)?)
        {
            rejected.push(format!("{head}: non-fast-forward: pull first"));
        } else {
            track = Some((tracking(dir, name, target)?, tip.clone()));
            send.insert(head, tip);
        }
    }
    send.retain(|r, id| match tips.refs.get(r) {
        Some(old) if old == id => false,
        Some(_) if !force && r.starts_with("refs/tags/") => {
            rejected.push(format!(
                "{r}: tag already exists on the remote; push --force to replace"
            ));
            false
        }
        _ => true,
    });
    let ids = outgoing(dir, &mut peer, &send.values().cloned().collect::<Vec<_>>())?;
    peer.put(dir, &ids)?;
    for (r, id) in &send {
        peer.confirm(json!({"op":"update","ref":r,"old":tips.refs.get(r),"new":id,"force":force}))?;
    }
    peer.bye()?;
    if let Some((path, tip)) = track {
        object::atomic(&path, format!("{tip}\n").as_bytes())?;
    }
    outln!("Pushed {} objects to {name}", ids.len());
    ensure!(rejected.is_empty(), "rejected: {}", rejected.join("\n"));
    Ok(())
}

fn deletion<'a>(
    refs: &'a BTreeMap<String, String>,
    target: &str,
) -> Result<(&'a String, &'a String)> {
    if target.starts_with("refs/") {
        return refs
            .get_key_value(target)
            .with_context(|| format!("unknown remote ref: {target}"));
    }
    let branch = refs.get_key_value(&format!("refs/heads/{target}"));
    let tag = refs.get_key_value(&format!("refs/tags/{target}"));
    match (branch, tag) {
        (Some(_), Some(_)) => {
            bail!("ambiguous name: specify refs/heads/{target} or refs/tags/{target}")
        }
        (Some(found), None) | (None, Some(found)) => Ok(found),
        (None, None) => bail!("unknown remote branch or tag: {target}"),
    }
}

fn push_delete(dir: &Path, name: &str, target: &str) -> Result<()> {
    let (mut peer, tips) = advertise(&url(dir, name)?)?;
    let (reference, old) = deletion(&tips.refs, target)?;
    let tracked = reference
        .strip_prefix("refs/heads/")
        .map(|branch| tracking(dir, name, branch))
        .transpose()?;
    peer.confirm(json!({"op":"update","ref":reference,"old":old,"new":null,"force":false}))?;
    peer.bye()?;
    if let Some(path) = tracked
        && path.is_file()
    {
        fs::remove_file(path)?;
    }
    outln!("Deleted {reference} from {name}");
    Ok(())
}

fn clone_repo(cwd: &Path, address: &str, target: Option<&str>) -> Result<()> {
    let leaf = address
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\', ':'])
        .next()
        .context("missing folder")?;
    let name = target.unwrap_or_else(|| leaf.strip_suffix(".seri").unwrap_or(leaf));
    ensure!(
        !name.is_empty() && (target.is_some() || !matches!(name, "." | "..")),
        "missing folder"
    );
    let root = cwd.join(name);
    ensure!(
        !root.try_exists()? || fs::read_dir(&root)?.next().is_none(),
        "destination is not empty"
    );
    // Validate compatibility before creating even an empty destination.
    let (peer, tips) = advertise(&wire::location(address)?)?;
    fs::create_dir_all(&root)?;
    let dir = repo::init(&root, false)?;
    add_remote(&dir, "origin", address)?;
    let remote = fetch_from(&dir, "origin", peer, tips)?;
    match remote.head {
        Some(head) if head.starts_with("refs/heads/") => {
            if let Some(tip) = remote.refs.get(&head) {
                let branch = head.strip_prefix("refs/heads/").context("invalid HEAD")?;
                object::atomic(&repo::ref_path(&dir, &head)?, format!("{tip}\n").as_bytes())?;
                repo::checkout(&dir, branch, true)?;
            } else {
                object::atomic(&dir.join("HEAD"), format!("ref: {head}\n").as_bytes())?;
            }
        }
        Some(id) => repo::checkout(&dir, &id, true)?,
        None => {}
    }
    Ok(())
}

pub fn run(dir: &Path, cmd: &str, args: &[String]) -> Result<()> {
    match cmd {
        "serve" if args.len() == 1 => server::serve(&dir.join(&args[0])),
        "clone" if (1..=2).contains(&args.len()) => {
            clone_repo(dir, &args[0], args.get(1).map(String::as_str))
        }
        "remote" => remote(dir, args),
        "fetch" if args.len() <= 1 => {
            fetch(dir, args.first().map_or("origin", String::as_str))?;
            Ok(())
        }
        "push" | "pull" => {
            let (mut force, mut tags, mut delete) = (false, false, false);
            let mut params = Vec::new();
            for arg in args {
                match arg.as_str() {
                    "--force" | "-f" if cmd == "push" => force = true,
                    "--tags" if cmd == "push" => tags = true,
                    "--delete" if cmd == "push" => delete = true,
                    s if s.starts_with('-') => bail!("unknown option: {s}"),
                    s => params.push(s),
                }
            }
            if delete {
                ensure!(
                    !tags && params.len() == 2,
                    "usage: seri push --delete <remote> <branch-or-tag>"
                );
                return push_delete(dir, params[0], params[1]);
            }
            ensure!(params.len() <= 2, "expected [remote] [branch or tag]");
            let name = params.first().copied().unwrap_or("origin");
            if cmd == "push" {
                return push(dir, name, params.get(1).copied(), tags, force);
            }
            let current = repo::branch(dir)?;
            let branch = params
                .get(1)
                .copied()
                .or(current.as_deref())
                .context("specify a branch for detached HEAD")?;
            ensure!(
                repo::valid_ref(&format!("refs/heads/{branch}")),
                "invalid branch name"
            );
            let tips = fetch(dir, name)?;
            ensure!(
                tips.refs.contains_key(&format!("refs/heads/{branch}")),
                "unknown remote branch"
            );
            repo::merge(dir, &[format!("{name}/{branch}")])
        }
        _ => bail!("invalid arguments for seri {cmd}"),
    }
}
