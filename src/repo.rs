//! Repository discovery, config, refs and revision syntax.
mod clock;
mod diff;
pub(crate) mod recovery;
use clock::local_offset;
mod bases;
use bases::check_bases;
use diff::diff;
mod history;
mod maintenance;
mod merge;
mod sign;
mod switch;
mod worktree;

use crate::object::{arr, atomic, parse, string, valid_id};
use crate::{audio, codec, object, remote};
use anyhow::{Context, Result, bail, ensure};
pub use merge::merge;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
pub use switch::checkout;
use worktree::*;

const ZERO: &str = "0000000000000000000000000000000000000000000000000000000000000000";
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
fn flag(args: &mut Vec<String>, names: &[&str]) -> bool {
    let n = args.len();
    let mut options = true;
    args.retain(|s| {
        let remove = options && names.contains(&s.as_str());
        if s == "--" {
            options = false;
        }
        !remove
    });
    n != args.len()
}
fn opt(args: &mut Vec<String>, names: &[&str]) -> Result<Option<String>> {
    for (i, s) in args.iter().enumerate() {
        if s == "--" {
            break;
        }
        if names.contains(&s.as_str()) {
            ensure!(args.len() > i + 1, "{s} needs a value");
            args.remove(i);
            return Ok(Some(args.remove(i)));
        }
        if let Some((k, v)) = s.split_once('=')
            && names.contains(&k)
        {
            let v = v.to_owned();
            args.remove(i);
            return Ok(Some(v));
        }
    }
    Ok(None)
}
pub(crate) fn files(root: &Path) -> Result<Vec<String>> {
    if !root.try_exists()? {
        return Ok(vec![]);
    }
    ensure!(!root.is_symlink(), "symlinked directory");
    let mut dirs = vec![root.to_owned()];
    let mut out = vec![];
    while let Some(dir) = dirs.pop() {
        for e in fs::read_dir(dir)? {
            let e = e?;
            let path = e.path();
            let ft = e.file_type()?;
            ensure!(!ft.is_symlink(), "symlink not allowed: {}", path.display());
            if ft.is_dir() {
                dirs.push(path)
            } else if ft.is_file() {
                out.push(
                    path.strip_prefix(root)?
                        .to_str()
                        .context("non-UTF-8 path")?
                        .replace('\\', "/"),
                )
            }
        }
    }
    out.sort();
    Ok(out)
}
pub(crate) fn all_ids(dir: &Path) -> Result<Vec<String>> {
    let mut ids = vec![];
    for name in files(&dir.join("objects"))? {
        if name.ends_with(".tmp") {
            continue;
        }
        let k = name.replace('/', "");
        ensure!(
            valid_id(&k) && name.len() == 65 && name.as_bytes()[2] == b'/',
            "invalid object path {name}"
        );
        ids.push(k)
    }
    Ok(ids)
}

// Our atomic writes use hidden .tmp files. An ordinary name ending in
// ".tmp" is a legal branch or tag and must stay visible to push and gc.
pub(crate) fn ref_files(root: &Path) -> Result<Vec<String>> {
    let mut names = files(root)?;
    names.retain(|name| {
        let leaf = name.rsplit('/').next().unwrap_or_default();
        !leaf.ends_with(".lock") && !(leaf.starts_with('.') && leaf.ends_with(".tmp"))
    });
    Ok(names)
}

pub fn init(root: &Path, bare: bool) -> Result<PathBuf> {
    let dir = if bare {
        root.to_owned()
    } else {
        root.join(".seri")
    };
    ensure!(!dir.is_symlink(), "symlinked repository");
    if dir.join("config").exists() {
        check_format(&dir)?;
        return Ok(dir);
    }
    ensure!(!dir.join("HEAD").exists(), "incomplete repository");
    for name in ["objects", "refs/heads", "refs/tags", "logs/refs/heads"] {
        fs::create_dir_all(dir.join(name))?
    }
    let config = if bare {
        "[core]\n\tformat = 1\n\tbare = true\n"
    } else {
        "[core]\n\tformat = 1\n"
    };
    let config = format!("{config}[extensions]\n\tobjectformat = sha256\n");
    atomic(&dir.join("config"), config.as_bytes())?;
    atomic(&dir.join("HEAD"), b"ref: refs/heads/main\n")?;
    Ok(dir)
}

// Only the CLI's initial non-bare init creates a user-editable example.
// An untouched copy stays out of status. Clone uses the remote tree verbatim.
const IGNORE_TEMPLATE: &[u8] = b"# seri ignores these by default. Add rules below or use ! to include a file.\n*.pk\n*.reapeaks\n*.peak\n*.asd\n*.tmp\n.DS_Store\nThumbs.db\n";

fn init_example(root: &Path) -> Result<()> {
    let path = root.join(".seriignore");
    if path.try_exists()? || path.is_symlink() {
        return Ok(());
    }
    let mut tmp = tempfile::Builder::new().suffix(".tmp").tempfile_in(root)?;
    tmp.write_all(IGNORE_TEMPLATE)?;
    match tmp.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err.error.into()),
    }
}

fn config_key(key: &str) -> Result<(&str, &str)> {
    if key.eq_ignore_ascii_case("gpg.ssh.allowedSignersFile") {
        return Ok(("gpg \"ssh\"", "allowedSignersFile"));
    }
    let (section, name) = key.split_once('.').context("use section.key")?;
    ensure!(
        [section, name]
            .iter()
            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')),
        "invalid setting"
    );
    Ok((section, name))
}

fn global_config() -> Result<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .context("home directory not found")?;
    ensure!(home.is_absolute(), "home directory must be absolute");
    Ok(home.join(".sericonfig"))
}

fn read_config(file: &Path, key: &str) -> Result<Option<String>> {
    let (sect, k) = config_key(key)?;
    let mut section = "";
    let mut result = None;
    let text = match fs::read_to_string(file) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    for line in text.lines().map(str::trim) {
        if let Some(s) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = s.trim();
        } else if section.eq_ignore_ascii_case(sect)
            && let Some((name, val)) = line.split_once('=')
            && name.trim().eq_ignore_ascii_case(k)
        {
            result = Some(val.trim().to_owned());
        }
    }
    Ok(result)
}

fn setting(dir: &Path, key: &str) -> Result<Option<String>> {
    let local = read_config(&dir.join("config"), key)?;
    if local.is_some()
        || matches!(
            key.to_ascii_lowercase().as_str(),
            "core.bare" | "core.format"
        )
        || key.to_ascii_lowercase().starts_with("extensions.")
    {
        return Ok(local);
    }
    read_config(&global_config()?, key)
}

pub(crate) fn config(dir: &Path, key: &str, default: &str) -> Result<String> {
    Ok(setting(dir, key)?.unwrap_or_else(|| default.to_owned()))
}

fn configure(dir: Option<&Path>, args: &[String]) -> Result<()> {
    ensure!(
        (1..=2).contains(&args.len()),
        "usage: seri config [--global] section.key [value]"
    );
    let key = &args[0];
    let file = match dir {
        Some(root) => root.join("config"),
        None => global_config()?,
    };
    let Some(value) = args.get(1) else {
        let result = match dir {
            Some(root) => setting(root, key)?,
            None => read_config(&file, key)?,
        };
        outln!("{}", result.context("setting not found")?);
        return Ok(());
    };
    let (sect, k) = config_key(key)?;
    ensure!(!value.contains(['\n', '\r']), "invalid setting");
    if sect.eq_ignore_ascii_case("extensions") {
        ensure!(dir.is_some(), "extensions are repository-specific");
        check_extension(k, value)?;
    }
    ensure!(
        !matches!(
            key.to_ascii_lowercase().as_str(),
            "core.format" | "core.bare"
        ),
        "cannot change repository layout"
    );
    ensure!(!file.is_symlink(), "symlinked configuration");
    let mut lines = vec![];
    let mut inside = false;
    let mut found = false;
    let existing = if file.try_exists()? {
        fs::read_to_string(&file)?
    } else {
        String::new()
    };
    for line in existing.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            if inside && !found {
                lines.push(format!("\t{k} = {value}"));
                found = true
            }
            inside = l.eq_ignore_ascii_case(&format!("[{sect}]"));
        }
        if inside
            && l.split_once('=')
                .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case(k))
        {
            if !found {
                lines.push(format!("\t{k} = {value}"));
                found = true
            }
        } else {
            lines.push(line.to_owned())
        }
    }
    if !found {
        if !inside {
            lines.push(format!("[{sect}]"))
        }
        lines.push(format!("\t{k} = {value}"))
    }
    atomic(&file, (lines.join("\n") + "\n").as_bytes())
}
pub(crate) fn check_extension(key: &str, value: &str) -> Result<()> {
    ensure!(
        key.eq_ignore_ascii_case("objectformat"),
        "unknown extension '{key}'; a newer seri is needed"
    );
    ensure!(
        value == "sha256",
        "unsupported objectformat '{value}'; a newer seri is needed"
    );
    Ok(())
}
pub fn check_format(dir: &Path) -> Result<()> {
    for part in ["", "config", "objects", "HEAD", "index", "refs", "logs"] {
        ensure!(!dir.join(part).is_symlink(), "unsafe repository path")
    }
    // Inspect every occurrence before acquiring a lock or writing any state.
    let text = fs::read_to_string(dir.join("config"))?;
    let mut section = "";
    let mut seen_format = false;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.starts_with('[') {
            section = line
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .context("invalid config section")?
                .trim();
        } else if section.eq_ignore_ascii_case("extensions") {
            let (name, val) = line
                .split_once('=')
                .context("invalid repository extension")?;
            check_extension(name.trim(), val.trim())?;
        } else if section.eq_ignore_ascii_case("core")
            && let Some((name, val)) = line.split_once('=')
            && name.trim().eq_ignore_ascii_case("format")
        {
            ensure!(
                val.trim() == "1",
                "unsupported repository format {}; a newer seri is needed",
                val.trim()
            );
            seen_format = true;
        }
    }
    ensure!(seen_format, "missing core.format");
    Ok(())
}
fn discover(cwd: &Path) -> Result<PathBuf> {
    for p in cwd.ancestors() {
        let dir = p.join(".seri");
        if dir.exists() {
            check_format(&dir)?;
            return Ok(dir);
        }
        if p.join("HEAD").is_file() && p.join("objects").is_dir() && p.join("config").is_file() {
            check_format(p)?;
            return Ok(p.to_owned());
        }
    }
    bail!("not a seri repository")
}

fn safe_part(s: &str) -> bool {
    if !object::valid_name(s)
        || s.contains(['\\', ':'])
        || s.eq_ignore_ascii_case(".seri")
        || s.ends_with(['.', ' '])
    {
        return false;
    }
    !device_name(s)
}
fn device_name(s: &str) -> bool {
    let base = s.split('.').next().unwrap_or_default().to_ascii_uppercase();
    matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (base.len() == 4
            && (base.starts_with("COM") || base.starts_with("LPT"))
            && base.as_bytes()[3].is_ascii_digit())
}

// B.7 applies to the short name, independently of its namespace. Tree
// names have separate normalization rules, which do not apply to refs.
fn valid_ref_name(name: &str) -> bool {
    !name.is_empty()
        && name != "@"
        && !name.starts_with('-')
        && !name.ends_with('.')
        && !name.contains([' ', '~', '^', ':', '?', '*', '[', '\\'])
        && !name.contains("..")
        && !name.contains("@{")
        && !name.bytes().any(|b| b.is_ascii_control())
        && name
            .split('/')
            .all(|s| !s.is_empty() && !s.starts_with('.') && !s.ends_with(".lock"))
}
pub fn valid_ref(name: &str) -> bool {
    if let Some(short) = name
        .strip_prefix("refs/heads/")
        .or_else(|| name.strip_prefix("refs/tags/"))
    {
        return valid_ref_name(short);
    }
    name.strip_prefix("refs/remotes/")
        .and_then(|s| s.split_once('/'))
        .is_some_and(|(remote, branch)| valid_ref_name(remote) && valid_ref_name(branch))
}
pub(crate) fn ref_path(dir: &Path, name: &str) -> Result<PathBuf> {
    ensure!(name == "HEAD" || valid_ref(name), "invalid ref {name}");
    let mut p = dir.to_owned();
    for part in name.split('/') {
        // Win32 can alias device names and trim a dot at the end of a
        // directory component. Refuse such paths before touching the disk.
        #[cfg(windows)]
        ensure!(
            !device_name(part) && !part.ends_with('.'),
            "unsupported Windows ref path: {name:?}"
        );
        p.push(part);
        ensure!(!p.is_symlink(), "symlink in ref")
    }
    Ok(p)
}
pub fn branch(dir: &Path) -> Result<Option<String>> {
    let head = fs::read_to_string(dir.join("HEAD"))?;
    if let Some(name) = head.trim_end().strip_prefix("ref: ") {
        ensure!(valid_ref(name), "bad HEAD");
        Ok(Some(
            name.strip_prefix("refs/heads/")
                .context("invalid branch")?
                .to_owned(),
        ))
    } else {
        ensure!(valid_id(head.trim_end()), "bad HEAD");
        Ok(None)
    }
}
pub(crate) fn checked_out(dir: &Path, candidate: &str) -> Result<bool> {
    let Some(current) = branch(dir)? else {
        return Ok(false);
    };
    if current == candidate {
        return Ok(true);
    }
    // A different spelling on a case-insensitive volume may still refer
    // to the branch selected by HEAD. Protect it even on a forced update.
    let selected = ref_path(dir, &format!("refs/heads/{current}"))?;
    let target = ref_path(dir, &format!("refs/heads/{candidate}"))?;
    if selected.try_exists()? && target.try_exists()? {
        return Ok(same_file::is_same_file(selected, target)?);
    }
    Ok(current.eq_ignore_ascii_case(candidate))
}

// Probe the repository volume, including case-sensitive APFS and Windows
// directories. No probe file needs to be created.
pub(crate) fn folds_case(dir: &Path) -> Result<bool> {
    let a = dir.join("HEAD");
    let b = dir.join("head");
    Ok(a.try_exists()? && b.try_exists()? && same_file::is_same_file(a, b)?)
}
pub(crate) fn check_spelling(dir: &Path, path: &Path) -> Result<()> {
    use unicode_normalization::UnicodeNormalization;
    if !folds_case(dir)? {
        return Ok(());
    }
    let mut p = dir.to_owned();
    for part in path.strip_prefix(dir)?.iter() {
        let child = p.join(part);
        if !child.try_exists()? {
            break;
        }
        let expected = part.to_str().context("invalid path")?;
        let mut found = false;
        for item in fs::read_dir(&p)? {
            let item = item?;
            if item
                .file_name()
                .to_str()
                .is_some_and(|n| n.nfc().eq(expected.nfc()))
                && same_file::is_same_file(item.path(), &child)?
            {
                found = true;
                break;
            }
        }
        ensure!(found, "case collision: {}", path.display());
        p = child;
    }
    Ok(())
}
pub(crate) fn read_ref(dir: &Path, name: &str) -> Result<Option<String>> {
    let path = ref_path(dir, name)?;
    if !path.try_exists()? || path.is_dir() {
        return Ok(None);
    }
    let id = fs::read_to_string(path)?.trim_end().to_owned();
    ensure!(valid_id(&id), "invalid ref: {name}");
    Ok(Some(id))
}
fn head_name(dir: &Path) -> Result<String> {
    Ok(branch(dir)?.map_or_else(|| "HEAD".into(), |b| format!("refs/heads/{b}")))
}
fn tip(dir: &Path) -> Result<Option<String>> {
    read_ref(dir, &head_name(dir)?)
}
// A deleted branch's log still protects its history. If "mix" and
// "mix/v2" have been used successively, a file and directory cannot
// share the same path. Keep the older log intact and use a reserved
// leaf (never a valid branch) for the conflicting log only.
fn log_path(dir: &Path, name: &str) -> Result<PathBuf> {
    let logs = dir.join("logs");
    let normal = ref_path(&logs, name)?;
    let Some(short) = name.strip_prefix("refs/heads/") else {
        return Ok(normal);
    };
    let mut current = logs.join("refs/heads");
    // Prefer an existing alternate even if GC has since removed the
    // original blocking log. Never split one branch's history in two.
    let alternate = log_file(
        dir,
        &format!("refs/heads/.log-{}", object::sha256(name.as_bytes())),
    )?;
    if alternate.try_exists()? {
        return Ok(alternate);
    }
    for part in short.split('/') {
        current.push(part);
        if current == normal {
            break;
        }
        if current.is_file() {
            return Ok(alternate);
        }
    }
    if normal.is_dir() {
        Ok(alternate)
    } else {
        Ok(normal)
    }
}

// The journal contains the actual relative path, not the logical ref.
fn log_file(dir: &Path, name: &str) -> Result<PathBuf> {
    let logs = dir.join("logs");
    ensure!(!logs.is_symlink(), "unsafe log directory");
    if let Some(hash) = name.strip_prefix("refs/heads/.log-") {
        ensure!(valid_id(hash), "invalid alternate log name");
        let path = logs.join(name);
        ensure!(
            !logs.join("refs").is_symlink()
                && !logs.join("refs/heads").is_symlink()
                && !path.is_symlink(),
            "symlink in reflog"
        );
        return Ok(path);
    }
    ref_path(&logs, name)
}

pub fn log_ref(
    dir: &Path,
    name: &str,
    old: Option<&str>,
    new: Option<&str>,
    msg: &str,
) -> Result<()> {
    let p = log_path(dir, name)?;
    fs::create_dir_all(p.parent().context("log path")?)?;
    let timestamp = now();
    let offset = local_offset(timestamp)?;
    recovery::metadata(dir, &p)?;
    let mut f = if p.try_exists()? {
        fs::read(&p)?
    } else {
        Vec::new()
    };
    writeln!(
        f,
        "{} {} {timestamp} {offset}\t{}",
        old.unwrap_or(ZERO),
        new.unwrap_or(ZERO),
        msg.replace(['\n', '\r', '\t'], " ")
    )?;
    atomic(&p, &f)
}
pub(crate) fn write_ref(dir: &Path, name: &str, new: Option<&str>, msg: &str) -> Result<()> {
    let old = read_ref(dir, name)?;
    let path = ref_path(dir, name)?;
    check_spelling(dir, &path)?;
    recovery::metadata(dir, &path)?;
    if let Some(k) = new {
        ensure!(valid_id(k), "invalid ref ID");
        atomic(&path, format!("{k}\n").as_bytes())?
    } else {
        fs::remove_file(&path)?;
        // Allow reuse of the parent name after deleting its last child.
        // Never remove a namespace or a non-empty directory.
        if let Some(relative) = name
            .strip_prefix("refs/tags/")
            .or_else(|| name.strip_prefix("refs/heads/"))
        {
            let mut parent = path.as_path();
            for _ in relative.matches('/') {
                let Some(next) = parent.parent() else { break };
                if fs::remove_dir(next).is_err() {
                    break;
                }
                parent = next;
            }
        }
    }
    if !name.starts_with("refs/tags/") {
        log_ref(dir, name, old.as_deref(), new, msg)?
    }
    Ok(())
}
fn advance(dir: &Path, new: &str, msg: &str) -> Result<()> {
    let name = head_name(dir)?;
    let old = tip(dir)?;
    write_ref(dir, &name, Some(new), msg)?;
    if name != "HEAD" {
        log_ref(dir, "HEAD", old.as_deref(), Some(new), msg)?
    }
    Ok(())
}
fn json_object(dir: &Path, id: &str, kind: &str) -> Result<Value> {
    let obj = codec::read(dir, id)?;
    ensure!(obj.kind == kind, "{id} is not {kind}");
    parse(&obj.data)
}
fn parents(c: &Value) -> Result<Vec<String>> {
    arr(&c["parents"])?
        .iter()
        .map(|p| Ok(string(p)?.to_owned()))
        .collect()
}
fn walk(dir: &Path, start: &str) -> Result<Vec<String>> {
    let mut q = VecDeque::from([start.to_owned()]);
    let mut seen = HashSet::new();
    let mut out = vec![];
    while let Some(k) = q.pop_front() {
        if seen.insert(k.clone()) {
            q.extend(parents(&json_object(dir, &k, "commit")?)?);
            out.push(k);
        }
    }
    Ok(out)
}
pub fn is_ancestor(dir: &Path, ancestor: &str, tip: &str) -> Result<bool> {
    Ok(walk(dir, tip)?.iter().any(|id| id == ancestor))
}
fn lookup(dir: &Path, name: &str) -> Result<String> {
    if name == "HEAD" {
        return tip(dir)?.context("no commits");
    }
    for prefix in ["", "refs/heads/", "refs/tags/", "refs/remotes/"] {
        let r = format!("{prefix}{name}");
        if valid_ref(&r)
            && let Some(id) = read_ref(dir, &r)?
        {
            return Ok(id);
        }
    }
    if valid_id(name) {
        return Ok(name.to_owned());
    }
    if !name.is_empty() && name.bytes().all(|c| c.is_ascii_hexdigit()) {
        let mut ids = all_ids(dir)?.into_iter().filter(|id| id.starts_with(name));
        let id = ids.next().context("unknown object")?;
        ensure!(ids.next().is_none(), "ambiguous ID: {name}");
        return Ok(id);
    }
    bail!("unknown revision {name}")
}
pub fn resolve(dir: &Path, name: &str) -> Result<String> {
    let (base, mut suffix) = name.split_at(name.find(['^', '~']).unwrap_or(name.len()));
    let mut key = lookup(dir, base)?;
    loop {
        let o = codec::read(dir, &key)?;
        if o.kind == "commit" {
            break;
        }
        ensure!(o.kind == "tag", "not a commit: {base}");
        key = string(&parse(&o.data)?["object"])?.to_owned()
    }
    while !suffix.is_empty() {
        let op = suffix.as_bytes()[0];
        suffix = &suffix[1..];
        let (n, rest) = suffix.split_at(suffix.find(['^', '~']).unwrap_or(suffix.len()));
        let n = if n.is_empty() { 1 } else { n.parse::<usize>()? };
        if n > 0 {
            for _ in 0..if op == b'~' { n } else { 1 } {
                let c = json_object(dir, &key, "commit")?;
                let ix = if op == b'~' { 0 } else { n - 1 };
                key = string(&c["parents"][ix])?.to_owned()
            }
        }
        suffix = rest;
    }
    json_object(dir, &key, "commit")?;
    Ok(key)
}

fn reflog(dir: &Path, args: &[String]) -> Result<()> {
    ensure!(args.len() <= 1, "usage: seri reflog [HEAD|branch]");
    let name = args.first().map_or("HEAD", String::as_str);
    let reference = if name == "HEAD" || name.starts_with("refs/") {
        name.to_owned()
    } else {
        format!("refs/heads/{name}")
    };
    let path = log_path(dir, &reference)?;
    let data = fs::read_to_string(path).context("unknown reflog")?;
    for (i, line) in data.lines().rev().enumerate() {
        let (record, msg) = line.split_once('\t').context("invalid reflog")?;
        let id = record
            .split_whitespace()
            .nth(1)
            .filter(|s| valid_id(s))
            .context("invalid reflog ID")?;
        outln!("{} {name}@{{{i}}}: {msg}", &id[..10]);
    }
    Ok(())
}

pub fn run(cmd: &str, mut args: Vec<String>) -> Result<()> {
    let cwd = std::env::current_dir()?;
    if cmd == "config" {
        let global = flag(&mut args, &["--global"]);
        if let Some(split) = args.iter().position(|arg| arg == "--") {
            args.remove(split);
        }
        if global {
            return configure(None, &args);
        }
    }
    if cmd == "init" {
        let bare = flag(&mut args, &["--bare"]);
        ensure!(args.len() <= 1, "usage: seri init [--bare] [path]");
        let root = args.first().map_or(cwd.clone(), |s| cwd.join(s));
        let fresh = !bare && !root.join(".seri").try_exists()?;
        let dir = init(&root, bare)?;
        if fresh {
            init_example(&root)?;
        }
        outln!("Initialized seri repository in {}", dir.display());
        return Ok(());
    }
    if matches!(cmd, "serve" | "clone") {
        return remote::run(&cwd, cmd, &args);
    }
    let dir = discover(&cwd)?;
    let command = || match cmd {
        "remote" | "fetch" | "push" | "pull" => remote::run(&dir, cmd, &args),
        "config" => configure(Some(&dir), &args),
        "verify-commit" | "verify-tag" => sign::verify(&dir, cmd, args),
        "gc" | "fsck" | "count-objects" => maintenance::run(&dir, cmd, &args),
        "reflog" => reflog(&dir, &args),
        "diff" => diff::run(&dir, args),
        "branch" | "tag" | "log" | "show" => history::run(&dir, cmd, args),
        _ => {
            ensure!(
                !config(&dir, "core.bare", "false")?.eq_ignore_ascii_case("true"),
                "requires a work tree"
            );
            match cmd {
                "commit" => history::commit(&dir, args),
                "switch" | "checkout" => switch::switch(&dir, cmd, args),
                "merge" => merge(&dir, &args),
                "status" | "add" | "rm" | "mv" | "restore" => worktree::run(&dir, cmd, args),
                _ => bail!("unknown command {cmd}"),
            }
        }
    };
    match cmd {
        "add" | "commit" | "switch" | "checkout" | "restore" | "merge" | "rm" | "gc" | "fetch"
        | "pull" => recovery::run(&dir, command),
        _ => {
            let _guard = recovery::enter(&dir, matches!(cmd, "tag" | "mv" | "push"))?;
            command()
        }
    }
}
