//! Commits, local references and human-readable history.
mod tags;
use super::*;

fn identity(dir: &Path, author: Option<String>) -> Result<Value> {
    let default = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "unknown".into());
    let mut name = config(dir, "user.name", &default)?;
    let mut email = config(dir, "user.email", "")?;
    if let Some(a) = author {
        let (n, e) = a.rsplit_once('<').context("expected Name <email>")?;
        name = n.trim().to_owned();
        email = e
            .strip_suffix('>')
            .context("expected Name <email>")?
            .to_owned();
    }
    Ok(json!({"name":name,"email":email,"time":now(),"tz":"+0000"}))
}
pub(super) fn commit(dir: &Path, mut args: Vec<String>) -> Result<()> {
    let all = flag(&mut args, &["-a", "--all"]);
    let empty = flag(&mut args, &["--allow-empty"]);
    let mut message = opt(&mut args, &["-m", "--message"])?;
    let software = opt(&mut args, &["-s", "--software"])?.unwrap_or_default();
    let author = opt(&mut args, &["--author"])?;
    let mut signing = None;
    for arg in args {
        signing = Some(match arg.as_str() {
            "-S" | "--gpg-sign" => true,
            "--no-gpg-sign" => false,
            _ => bail!("usage: seri commit [-a] [-s software] [-S | --no-gpg-sign] -m message"),
        });
    }
    let mut parents: Vec<_> = tip(dir)?.into_iter().collect();
    let merging = dir.join("MERGE_HEAD").try_exists()?;
    if merging {
        for id in fs::read_to_string(dir.join("MERGE_HEAD"))?.lines() {
            json_object(dir, id, "commit")?;
            if !parents.iter().any(|p| p == id) {
                parents.push(id.to_owned())
            }
        }
        if message.is_none() {
            message = Some(fs::read_to_string(dir.join("MERGE_MSG"))?.trim().to_owned())
        }
    }
    let message = message
        .filter(|s| !s.trim().is_empty())
        .context("commit message required (-m)")?;
    let committer = identity(dir, None)?;
    let author = if author.is_none() {
        committer.clone()
    } else {
        identity(dir, author)?
    };
    if all {
        stage(dir, vec![], true)?
    }
    let idx = index(dir)?;
    ensure!(empty || merging || idx != head(dir)?, "nothing to commit");
    let tree = write_tree(dir, &idx)?;
    let mut value = json!({"tree":tree,"parents":parents,"author":author,"committer":committer,"message":message,"software":software});
    sign::attach(dir, &mut value, "commit.gpgSign", signing)?;
    let key = object::put(dir, "commit", &serde_json::to_vec(&value)?)?;
    let title = message.lines().next().unwrap_or("");
    advance(dir, &key, &format!("commit: {title}"))?;
    if merging {
        for name in ["MERGE_HEAD", "MERGE_MSG"] {
            let p = dir.join(name);
            if p.exists() {
                fs::remove_file(p)?
            }
        }
    }
    println!(
        "[{} {}] {title}",
        branch(dir)?.as_deref().unwrap_or("HEAD"),
        &key[..10]
    );
    Ok(())
}

pub fn checkout(dir: &Path, target: &str, force: bool) -> Result<()> {
    let id = resolve(dir, target)?;
    let old = tip(dir)?;
    let idx = index(dir)?;
    ensure!(
        !dir.join("MERGE_HEAD").exists(),
        "finish the merge or use merge --abort"
    );
    if !force {
        require_clean(dir, &idx)?
    }
    let mut new = snapshot(dir, Some(&id))?;
    let name = format!("refs/heads/{target}");
    let head = if valid_ref(&name) && read_ref(dir, &name)?.is_some() {
        format!("ref: {name}")
    } else {
        id.clone()
    };
    replace(dir, &idx, &mut new, force)?;
    atomic(&dir.join("HEAD"), format!("{head}\n").as_bytes())?;
    log_ref(
        dir,
        "HEAD",
        old.as_deref(),
        Some(&id),
        &format!("checkout: {target}"),
    )?;
    println!("Switched to {target}");
    Ok(())
}
pub(super) fn switch(dir: &Path, cmd: &str, mut args: Vec<String>) -> Result<()> {
    if cmd == "checkout"
        && args
            .iter()
            .any(|p| p == "--ours" || p == "--theirs" || p.starts_with("--theirs="))
    {
        return merge::choose(dir, &args);
    }
    let force = flag(&mut args, &["--force", "-f"]);
    if let Some(name) = opt(&mut args, &["-b", "-c", "--create"])? {
        ensure!(args.len() <= 1, "expected at most one starting point");
        let reference = format!("refs/heads/{name}");
        ensure!(
            valid_ref(&reference) && read_ref(dir, &reference)?.is_none(),
            "invalid or existing branch"
        );
        let start = args.first().map_or("HEAD", String::as_str);
        let id = resolve(dir, start)?;
        if !force {
            require_clean(dir, &index(dir)?)?
        }
        write_ref(dir, &reference, Some(&id), "branch: created")?;
        return checkout(dir, &name, force);
    }
    if cmd == "checkout"
        && let Some(split) = args.iter().position(|s| s == "--")
    {
        ensure!(split <= 1, "usage: seri checkout [REV] -- paths");
        let mut paths = args[split + 1..].to_vec();
        if split == 1 {
            paths.extend([
                "--source".to_owned(),
                args[0].clone(),
                "--staged".into(),
                "--worktree".into(),
            ])
        }
        return restore(dir, paths);
    }
    if cmd == "checkout" && args.len() >= 2 {
        let rev = args.remove(0);
        args.extend([
            "--source".to_owned(),
            rev,
            "--staged".into(),
            "--worktree".into(),
        ]);
        return restore(dir, args);
    }
    ensure!(args.len() == 1, "specify a branch or revision");
    if cmd == "checkout" && lookup(dir, &args[0]).is_err() {
        return restore(dir, args);
    }
    checkout(dir, &args[0], force)
}
fn branches(dir: &Path, mut args: Vec<String>) -> Result<()> {
    let force_delete = flag(&mut args, &["-D"]);
    let force = flag(&mut args, &["-f", "--force"]) || force_delete;
    let delete = flag(&mut args, &["-d", "--delete"]) || force_delete;
    let list = flag(&mut args, &["--list", "-l"]);
    ensure!(
        !(list && (delete || force)),
        "cannot modify branches while listing"
    );
    ensure!(
        !args.is_empty() || !(delete || force),
        "branch name required"
    );
    if list || args.is_empty() {
        let current = branch(dir)?;
        for name in ref_files(&dir.join("refs/heads"))? {
            if !tags::matches_any(&name, &args) {
                continue;
            }
            let mark = if current.as_ref() == Some(&name) {
                "* "
            } else {
                ""
            };
            println!("{mark}{name}");
        }
        return Ok(());
    }
    let name = &args[0];
    let reference = format!("refs/heads/{name}");
    let old = read_ref(dir, &reference)?;
    if delete {
        ensure!(
            args.len() == 1 && !checked_out(dir, name)?,
            "cannot delete checked out branch"
        );
        let id = old.context("unknown branch")?;
        ensure!(
            force || is_ancestor(dir, &id, &resolve(dir, "HEAD")?)?,
            "branch is not merged"
        );
        return write_ref(dir, &reference, None, "branch: deleted");
    }
    ensure!(
        args.len() <= 2 && (old.is_none() || force),
        "existing reference or invalid arguments"
    );
    ensure!(!checked_out(dir, name)?, "cannot reset checked out branch");
    let id = resolve(dir, args.get(1).map_or("HEAD", String::as_str))?;
    write_ref(dir, &reference, Some(&id), "created")
}
fn diff(dir: &Path, a: &Index, b: &Index, stat: bool) -> Result<()> {
    for name in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
        let (old, new) = (a.get(name), b.get(name));
        if old == new {
            continue;
        }
        let code = if old.is_none() {
            "A"
        } else if new.is_none() {
            "D"
        } else {
            "M"
        };
        println!("{code}\t{name}");
        if !stat
            && let (Some(x), Some(y)) = (old, new)
            && x.kind == "audio"
            && y.kind == "audio"
        {
            let detail = audio::describe(
                dir,
                &json_object(dir, &x.id, "audio")?,
                &json_object(dir, &y.id, "audio")?,
            )?;
            println!("  {detail}");
        }
    }
    Ok(())
}
fn log(dir: &Path, show: bool, mut args: Vec<String>) -> Result<()> {
    let oneline = flag(&mut args, &["--oneline"]);
    let stat = flag(&mut args, &["--stat"]);
    let count = opt(&mut args, &["-n", "--max-count"])?
        .map(|s| s.parse::<usize>())
        .transpose()?
        .unwrap_or(usize::MAX);
    ensure!(args.len() <= 1, "expected at most one revision");
    let id = resolve(dir, args.first().map_or("HEAD", String::as_str))?;
    let keys = if show { vec![id] } else { walk(dir, &id)? };
    for key in keys.into_iter().take(count) {
        let c = json_object(dir, &key, "commit")?;
        let msg = string(&c["message"])?;
        if oneline {
            println!("{} {}", &key[..10], msg.lines().next().unwrap_or(""))
        }
        let snap = if !oneline || show || stat {
            snapshot(dir, Some(&key))?
        } else {
            Index::new()
        };
        if !oneline {
            let author = &c["author"];
            println!(
                "commit {key}\nAuthor: {} <{}>\nDate: {} {}\nSoftware: {}",
                string(&author["name"])?,
                string(&author["email"])?,
                author["time"],
                string(&author["tz"])?,
                string(&c["software"])?
            );
            for (name, e) in &snap {
                if e.kind == "audio" {
                    let a = json_object(dir, &e.id, "audio")?;
                    let secs = a["frames"].as_u64().context("frames")? as f64
                        / a["format"]["rate"].as_u64().context("rate")? as f64;
                    println!("  {name}  {secs:.3}s")
                }
            }
            println!("\n    {}\n", msg.replace('\n', "\n    "));
        }
        if show || stat {
            diff(dir, &snapshot(dir, c["parents"][0].as_str())?, &snap, stat)?
        }
    }
    Ok(())
}
pub(super) fn run(dir: &Path, cmd: &str, mut args: Vec<String>) -> Result<()> {
    match cmd {
        "branch" => branches(dir, args),
        "tag" => tags::run(dir, args),
        "reflog" => {
            let name = args
                .first()
                .filter(|s| *s != "HEAD")
                .map_or_else(|| "HEAD".to_owned(), |s| format!("refs/heads/{s}"));
            let path = ref_path(&dir.join("logs"), &name)?;
            if path.exists() {
                for line in fs::read_to_string(path)?.lines().rev() {
                    println!("{line}")
                }
            }
            Ok(())
        }
        "log" | "show" => log(dir, cmd == "show", args),
        "diff" => {
            let stat = flag(&mut args, &["--stat"]);
            flag(&mut args, &["--cached", "--staged"]);
            ensure!(args.len() <= 2, "usage: seri diff [--stat] REV REV");
            let get = |s: &String| snapshot(dir, Some(&resolve(dir, s)?));
            let a = if let Some(s) = args.first() {
                get(s)?
            } else {
                head(dir)?
            };
            let b = if let Some(s) = args.get(1) {
                get(s)?
            } else {
                index(dir)?
            };
            diff(dir, &a, &b, stat)
        }
        _ => bail!("unknown command"),
    }
}
