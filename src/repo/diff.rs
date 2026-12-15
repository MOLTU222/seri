use super::*;

pub(super) fn run(dir: &Path, mut args: Vec<String>) -> Result<()> {
    let paths = if let Some(split) = args.iter().position(|s| s == "--") {
        args.drain(split..)
            .skip(1)
            .map(|s| relative(dir, &s))
            .collect::<Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    let stat = flag(&mut args, &["--stat"]);
    let cached = flag(&mut args, &["--cached", "--staged"]);
    ensure!(
        args.len() <= if cached { 1 } else { 2 },
        "usage: seri diff [--stat] [--cached] [rev [rev]] [-- paths...]"
    );
    let get = |rev: &str| snapshot(dir, Some(&resolve(dir, rev)?));
    let mut left = match args.first() {
        Some(rev) => get(rev)?,
        None if cached => head(dir)?,
        None => index(dir)?,
    };
    let mut right = match args.get(1) {
        Some(rev) => get(rev)?,
        None => index(dir)?,
    };
    left.retain(|p, _| paths.is_empty() || selected(p, &paths));
    right.retain(|p, _| paths.is_empty() || selected(p, &paths));
    if cached || args.len() == 2 {
        return diff(dir, &left, &right, stat);
    }
    for name in left.keys().chain(right.keys()).collect::<BTreeSet<_>>() {
        let path = work_path(dir, name)?;
        let old = left.get(name);
        if right.get(name).is_some_and(|e| e.conflict) {
            outln!("U\t{name}");
        } else if !right.contains_key(name) || !path.is_file() {
            if old.is_some() {
                outln!("D\t{name}");
            }
        } else if let Some(e) = old {
            if let Some(staged) = right.get(name)
                && staged != e
                && clean(dir, name, staged)?
            {
                if equivalent(dir, Some(e), Some(staged))? {
                    outln!("renormalized\t{name}");
                } else {
                    outln!("M\t{name}");
                }
            } else if !clean(dir, name, e)? {
                outln!("M\t{name}");
                if !stat
                    && e.kind == "audio"
                    && let Some(detail) =
                        audio::describe_work(dir, &json_object(dir, &e.id, "audio")?, &path)?
                {
                    outln!("  {detail}");
                }
            }
        } else {
            outln!("A\t{name}");
        }
    }
    Ok(())
}
pub(super) fn diff(dir: &Path, a: &Index, b: &Index, stat: bool) -> Result<()> {
    for name in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
        let (old, new) = (a.get(name), b.get(name));
        if new.is_some_and(|e| e.conflict) {
            outln!("U\t{name}");
            continue;
        }
        if old == new {
            continue;
        }
        if equivalent(dir, old, new)? {
            outln!("renormalized\t{name}");
            continue;
        }
        let code = if old.is_none() {
            "A"
        } else if new.is_none() {
            "D"
        } else {
            "M"
        };
        outln!("{code}\t{name}");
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
            outln!("  {detail}");
        }
    }
    Ok(())
}
