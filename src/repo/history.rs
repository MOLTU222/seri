//! Commits, local references and human-readable history.
mod date;
mod export;
mod log;
mod tags;
use super::*;

fn identity(dir: &Path, author: Option<String>) -> Result<Value> {
    let mut name = config(dir, "user.name", "")?;
    let mut email = config(dir, "user.email", "")?;
    if let Some(a) = author {
        let (n, e) = a.rsplit_once('<').context("expected Name <email>")?;
        name = n.trim().to_owned();
        ensure!(!name.is_empty(), "expected Name <email>");
        email = e
            .strip_suffix('>')
            .context("expected Name <email>")?
            .to_owned();
    }
    let time = now();
    Ok(json!({"name":name,"email":email,"time":time,"tz":local_offset(time)?}))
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
    let mut committer = identity(dir, None)?;
    let author = if let Some(explicit) = author {
        let specified = identity(dir, Some(explicit))?;
        if string(&committer["name"])?.trim().is_empty() {
            committer = specified.clone();
        }
        specified
    } else {
        committer.clone()
    };
    ensure!(
        !string(&committer["name"])?.trim().is_empty(),
        "Author identity unknown\n\nPlease tell me who you are.\n\nRun\n\n  seri config --global user.name \"Your Name\"\n  seri config --global user.email \"you@example.com\"\n\nOmit --global to set the identity only in this repository."
    );
    if all {
        stage(dir, vec![], true)?
    }
    let idx = index(dir)?;
    let previous = head(dir)?;
    ensure!(empty || merging || idx != previous, "nothing to commit");
    let tree = write_tree(dir, &idx)?;
    let mut value = json!({"tree":tree,"parents":parents,"author":author,"committer":committer,"message":message,"software":software});
    sign::attach(dir, &mut value, "commit.gpgSign", signing)?;
    super::check_bases(dir, &idx, &parents)?;
    let key = object::put(dir, "commit", &serde_json::to_vec(&value)?)?;
    let title = message.lines().next().unwrap_or("");
    advance(dir, &key, &format!("commit: {title}"))?;
    if merging {
        for name in ["MERGE_HEAD", "MERGE_MSG", "MERGE_STATE"] {
            let p = dir.join(name);
            if p.exists() {
                recovery::metadata(dir, &p)?;
                fs::remove_file(p)?
            }
        }
    }
    outln!(
        "[{}{} {}] {title}",
        branch(dir)?.as_deref().unwrap_or("detached HEAD"),
        if parents.is_empty() {
            " (root-commit)"
        } else {
            ""
        },
        &key[..10]
    );
    summary(&previous, &idx)
}

fn summary(before: &Index, after: &Index) -> Result<()> {
    let moved = renames(before, after);
    let destinations: HashSet<_> = moved.values().collect();
    let mode = |e: &Entry| if e.exec { "100755" } else { "100644" };
    let mut changed = 0;
    let mut lines = Vec::new();
    for (name, old) in before {
        match after.get(name) {
            Some(new) if old == new => continue,
            Some(new) if new.exec != old.exec => {
                lines.push(format!(
                    " mode change {} => {} {name}",
                    mode(old),
                    mode(new)
                ));
            }
            Some(_) => (),
            None => {
                if let Some(to) = moved.get(name) {
                    lines.push(format!(" rename {name} => {to} (100%)"));
                } else {
                    lines.push(format!(" delete mode {} {name}", mode(old)));
                }
            }
        }
        changed += 1;
    }
    for (name, entry) in after {
        if !before.contains_key(name) && !destinations.contains(name) {
            lines.push(format!(" create mode {} {name}", mode(entry)));
            changed += 1;
        }
    }
    if changed > 0 {
        let noun = if changed == 1 { "file" } else { "files" };
        outln!(" {changed} {noun} changed");
        for line in lines {
            outln!("{line}");
        }
    }
    Ok(())
}

fn list_branches(
    dir: &Path,
    patterns: &[String],
    all: bool,
    remote_only: bool,
    verbose: bool,
) -> Result<()> {
    let current = branch(dir)?;
    let mut rows = Vec::new();
    if !remote_only || all {
        if current.is_none() && patterns.is_empty() {
            let id = tip(dir)?.context("missing HEAD")?;
            rows.push((true, format!("(HEAD detached at {})", &id[..10]), id));
        }
        for name in ref_files(&dir.join("refs/heads"))? {
            if tags::matches_any(&name, patterns) {
                let id = read_ref(dir, &format!("refs/heads/{name}"))?.context("missing branch")?;
                rows.push((current.as_ref() == Some(&name), name, id));
            }
        }
    }
    if remote_only || all {
        for name in ref_files(&dir.join("refs/remotes"))? {
            if tags::matches_any(&name, patterns) {
                let id = read_ref(dir, &format!("refs/remotes/{name}"))?
                    .context("missing remote branch")?;
                let label = if all { format!("remotes/{name}") } else { name };
                rows.push((false, label, id));
            }
        }
    }
    let width = rows
        .iter()
        .map(|(_, name, _)| name.chars().count())
        .max()
        .unwrap_or(0);
    for (active, name, id) in rows {
        let mark = if active { "* " } else { "  " };
        if verbose {
            let c = json_object(dir, &id, "commit")?;
            let subject = string(&c["message"])?.lines().next().unwrap_or_default();
            outln!("{mark}{name:width$} {} {subject}", &id[..10]);
        } else {
            outln!("{mark}{name}");
        }
    }
    Ok(())
}

fn branches(dir: &Path, mut args: Vec<String>) -> Result<()> {
    let force_delete = flag(&mut args, &["-D"]);
    let force = flag(&mut args, &["-f", "--force"]) || force_delete;
    let delete = flag(&mut args, &["-d", "--delete"]) || force_delete;
    let verbose = flag(&mut args, &["-v", "--verbose"]);
    let all = flag(&mut args, &["-a", "--all"]);
    let remote_only = flag(&mut args, &["-r", "--remotes"]);
    let list = flag(&mut args, &["--list", "-l"]) || verbose || all || remote_only;
    if let Some(pos) = args.iter().position(|s| s == "--") {
        args.remove(pos);
    }
    if list || args.is_empty() {
        ensure!(
            !delete && !force,
            "usage: seri branch [-d | -D | -f] <name>"
        );
        return list_branches(dir, &args, all, remote_only, verbose);
    }
    recovery::run(dir, || change_branch(dir, &args, delete, force))
}

fn change_branch(dir: &Path, args: &[String], delete: bool, force: bool) -> Result<()> {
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
        write_ref(dir, &reference, None, "branch: deleted")?;
        outln!("Deleted branch {name} (was {}).", &id[..10]);
        return Ok(());
    }
    ensure!(
        args.len() <= 2 && (old.is_none() || force),
        "existing reference or invalid arguments"
    );
    ensure!(!checked_out(dir, name)?, "cannot reset checked out branch");
    let id = resolve(dir, args.get(1).map_or("HEAD", String::as_str))?;
    write_ref(dir, &reference, Some(&id), "created")
}

pub(super) fn run(dir: &Path, cmd: &str, args: Vec<String>) -> Result<()> {
    match cmd {
        "branch" => branches(dir, args),
        "tag" => tags::run(dir, args),
        "log" | "show" => log::run(dir, cmd == "show", args),
        _ => bail!("unknown command"),
    }
}
