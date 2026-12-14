//! B.6/B.7: annotated tags store a separate object. Lightweight tags point
//! directly at the commit, so their listing uses the commit's message.
use super::*;

pub(super) fn run(dir: &Path, args: Vec<String>) -> Result<()> {
    let mut args = args.into_iter().peekable();
    let (mut list, mut delete, mut force, mut annotate) = (false, false, false, false);
    let mut lines = 0;
    let mut signing = None;
    let mut message = None;
    let mut names = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => {
                names.extend(args);
                break;
            }
            "-d" | "--delete" => delete = true,
            "-f" | "--force" => force = true,
            "-l" | "--list" => list = true,
            "-a" | "--annotate" => annotate = true,
            "-s" | "--sign" => signing = Some(true),
            "--no-sign" => signing = Some(false),
            "-m" | "--message" => message = Some(args.next().context("tag message required")?),
            _ if arg.starts_with("-n") => {
                list = true;
                let count = if arg == "-n" {
                    args.next_if(|s| !s.starts_with('-'))
                } else {
                    Some(arg.strip_prefix("-n=").unwrap_or(&arg[2..]).to_owned())
                };
                lines = count
                    .as_deref()
                    .unwrap_or("1")
                    .parse::<usize>()
                    .context("invalid tag line count")?;
            }
            _ if arg.starts_with("--message=") => {
                message = Some(arg["--message=".len()..].to_owned())
            }
            _ if arg.starts_with("-m") => {
                message = Some(arg[2..].trim_start_matches('=').to_owned())
            }
            _ if arg.starts_with('-') => bail!("unknown tag option: {arg}"),
            _ => names.push(arg),
        }
    }
    let creating = force || annotate || message.is_some() || signing.is_some();
    if delete {
        ensure!(
            !names.is_empty() && !creating && !list,
            "usage: seri tag -d <name>..."
        );
        let _lock = remote::lock(dir)?;
        let mut errors = Vec::new();
        for name in names {
            if let Err(error) = remove(dir, &name) {
                errors.push(format!("{name}: {error:#}"));
            }
        }
        ensure!(errors.is_empty(), "{}", errors.join("\n"));
        return Ok(());
    }
    if list || names.is_empty() {
        ensure!(!creating, "usage: seri tag [-n [lines]] [-l <pattern>...]");
        return show(dir, &names, lines);
    }
    ensure!(names.len() <= 2, "usage: seri tag <name> [<commit>]");
    ensure!(
        !(annotate || signing == Some(true)) || message.is_some(),
        "an annotated or signed tag needs a message (-m)"
    );
    let name = &names[0];
    let reference = format!("refs/tags/{name}");
    let _lock = remote::lock(dir)?;
    let old = read_ref(dir, &reference)?;
    ensure!(force || old.is_none(), "tag '{name}' already exists");
    let mut id = resolve(dir, names.get(1).map_or("HEAD", String::as_str))?;
    if let Some(message) = message {
        let mut data = json!({"object":id,"type":"commit","tag":name,"tagger":identity(dir,None)?,"message":message});
        sign::attach(dir, &mut data, "tag.gpgSign", signing)?;
        id = object::put(dir, "tag", &serde_json::to_vec(&data)?)?;
    }
    write_ref(dir, &reference, Some(&id), "tag")
}

fn remove(dir: &Path, name: &str) -> Result<()> {
    let reference = format!("refs/tags/{name}");
    let id = read_ref(dir, &reference)?.context("tag not found")?;
    write_ref(dir, &reference, None, "tag: deleted")?;
    println!("Deleted tag '{name}' (was {})", &id[..10]);
    Ok(())
}

fn show(dir: &Path, patterns: &[String], limit: usize) -> Result<()> {
    for name in ref_files(&dir.join("refs/tags"))? {
        if !matches_any(&name, patterns) {
            continue;
        }
        if limit > 0 {
            let id = read_ref(dir, &format!("refs/tags/{name}"))?.context("missing tag")?;
            let obj = codec::read(dir, &id)?;
            ensure!(
                matches!(obj.kind.as_str(), "tag" | "commit"),
                "invalid tag target"
            );
            let data = parse(&obj.data)?;
            let mut lines = string(&data["message"])?.trim().lines().take(limit);
            println!("{name:15} {}", lines.next().unwrap_or_default());
            for line in lines {
                println!("{:20}{line}", "");
            }
        } else {
            println!("{name}");
        }
    }
    Ok(())
}

pub(super) fn matches_any(name: &str, patterns: &[String]) -> bool {
    patterns.is_empty() || patterns.iter().any(|p| fnmatch(name, p))
}

// Case-sensitive fnmatch over Unicode characters, including '/'. Keep the
// reachable prefix lengths instead of recursively trying every '*' expansion.
fn fnmatch(name: &str, pattern: &str) -> bool {
    let chars: Vec<_> = name.chars().collect();
    let mut matched = vec![false; chars.len() + 1];
    matched[0] = true;
    let pattern: Vec<_> = pattern.chars().collect();
    let mut rest = pattern.as_slice();
    while let Some((&token, tail)) = rest.split_first() {
        rest = tail;
        if token == '*' {
            for i in 1..matched.len() {
                matched[i] |= matched[i - 1];
            }
            continue;
        }
        let mut class = None;
        if token == '[' {
            let negated = rest.starts_with(&['!']);
            let body = &rest[usize::from(negated)..];
            // A leading ']' is a class member, not the terminator.
            if let Some(end) = body
                .iter()
                .enumerate()
                .skip(1)
                .find_map(|(i, &c)| (c == ']').then_some(i))
            {
                class = Some((&body[..end], negated));
                rest = &body[end + 1..];
            }
        }
        for (i, &c) in chars.iter().enumerate().rev() {
            matched[i + 1] = matched[i]
                && match class {
                    Some((set, negated)) => in_class(c, set) != negated,
                    None => token == '?' || token == c,
                };
        }
        matched[0] = false;
    }
    matched[chars.len()]
}

fn in_class(c: char, mut set: &[char]) -> bool {
    while let Some((&start, tail)) = set.split_first() {
        if let ['-', end, rest @ ..] = tail {
            if (start..=*end).contains(&c) {
                return true;
            }
            set = rest;
        } else {
            if c == start {
                return true;
            }
            set = tail;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_tag_patterns() {
        for (name, p, expected) in [
            ("声/第1版", "声/?[0-9]版", true),
            ("声/第1版", "声*版", true),
            ("v1.0", "v[!2-9].?", true),
            ("v2.0", "v[!2-9].?", false),
            ("v2.0", "V*", false),
            ("abc", "a**c", true),
            ("abc", "*b", false),
            ("abc", "a[b", false),
            ("]", "[]-]", true),
            ("-", "[]-]", true),
        ] {
            assert_eq!(fnmatch(name, p), expected, "{name} {p}");
        }
        assert!(matches_any("final/v1", &["v*".into(), "final/*".into()]));
    }
}
