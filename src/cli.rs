//! Shared command vocabulary and option tokenization. Values remain bound to
//! their options, even if they happen to look like another option.
use anyhow::{Result, bail, ensure};

struct Spec {
    name: &'static str,
    usage: &'static str,
    options: &'static str,
}

macro_rules! commands {
    ($($name:literal => $usage:literal, $options:literal;)*) => {
        const COMMANDS: &[Spec] = &[$(Spec { name:$name, usage:$usage, options:$options }),*];
    }
}

// '=' requires a value, '?' indicates an optional attached argument.
commands! {
    "init" => "[--bare] [path]", "--bare";
    "config" => "[--global] <section.key> [value]", "--global";
    "add" => "[options] <path>...", "-A --all --renormalize --block=seconds --carry=seconds --restart=blocks --effort=fast|max";
    "rm" => "[-rf] [--cached] <path>...", "-f --force -r --cached";
    "mv" => "<source> <destination>", "";
    "status" => "[-s]", "-s --short";
    "commit" => "[options] -m <message>", "-a --all -m=message --message=message -s=software --software=software --author=identity -S --gpg-sign --no-gpg-sign --allow-empty";
    "log" => "[options] [<rev> | A..B] [-- <path>...]", "--oneline --stat --graph -n=count --max-count=count -s --no-patch";
    "show" => "[options] [<rev>] [-- <path>...]\n   or: seri show <rev>:<path> [-o <file>]", "--oneline --stat -s --no-patch -o=file --output=file";
    "diff" => "[--stat] [--cached] [<rev> [<rev>]] [-- <path>...]", "--stat --cached --staged";
    "reflog" => "[HEAD | <branch>]", "";
    "tag" => "[options] [<name> [<commit>]]", "-l --list -n?lines -d --delete -a --annotate -m=message --message=message -f --force -s --sign --no-sign";
    "branch" => "[options] [<name> [<rev>]]", "-v --verbose -a --all -r --remotes -D -d --delete -f --force -l --list";
    "checkout" => "[options] [<rev>] [-- <path>...]", "-b=name -c=name --create=name -d --detach -f --force --ours --theirs?branch";
    "switch" => "[-c <name>] [--detach] <branch> | -", "-c=name --create=name -d --detach -f --force";
    "restore" => "[options] <path>...", "-s=rev --source=rev -S --staged -W --worktree";
    "merge" => "[options] <branch>... | --abort", "--abort --no-ff --ff-only --no-commit -m=message --message=message -s=strategy --strategy=strategy";
    "verify-commit" => "<commit>...", "-v --verbose";
    "verify-tag" => "<tag>...", "-v --verbose";
    "remote" => "[-v | add <name> <url> | remove <name>]", "-v --verbose";
    "fetch" => "[remote]", "";
    "push" => "[options] [<remote> [<branch-or-tag>]]", "-f --force --tags --delete";
    "pull" => "[<remote> [<branch>]]", "";
    "clone" => "<url> [path]", "";
    "serve" => "<repository>", "";
    "fsck" => "", "";
    "gc" => "[--prune-now]", "--prune-now";
    "count-objects" => "[-v]", "-v --verbose";
}

fn spec(cmd: &str) -> Option<&'static Spec> {
    COMMANDS.iter().find(|s| s.name == cmd)
}

pub fn usage(cmd: &str) -> Option<String> {
    let s = spec(cmd)?;
    let mut help = format!("usage: seri {cmd} {}", s.usage);
    for option in s.options.split_ascii_whitespace() {
        help.push_str("\n    ");
        if let Some((key, arg)) = option.split_once('=') {
            help.push_str(&format!("{key} <{arg}>"));
        } else if let Some((key, arg)) = option.split_once('?') {
            help.push_str(&format!("{key} [<{arg}>]"));
        } else {
            help.push_str(option);
        }
    }
    if cmd == "show" {
        help.push_str("\n\nUse -o to save a new file, especially in Windows PowerShell 5.1.\nPaths start at the repository root. Use ./ for the current directory.");
    }
    Some(help)
}

pub fn unknown(cmd: &str) -> String {
    let mut msg = format!("seri: '{cmd}' is not a seri command. See 'seri --help'.");
    let best = COMMANDS
        .iter()
        .filter_map(|s| {
            if s.name.len().abs_diff(cmd.len()) > 2 {
                return None;
            }
            let mut d: Vec<_> = (0..=s.name.len()).collect();
            for (i, x) in cmd.bytes().enumerate() {
                let mut prev = d[0];
                d[0] = i + 1;
                for (j, y) in s.name.bytes().enumerate() {
                    let v = (prev + usize::from(x != y)).min(1 + d[j].min(d[j + 1]));
                    prev = d[j + 1];
                    d[j + 1] = v;
                }
            }
            Some((d[s.name.len()], s.name))
        })
        .min();
    if let Some((0..=2, name)) = best {
        msg.push_str(&format!("\n\nThe most similar command is\n\t{name}"));
    }
    msg
}

fn kind(s: &Spec, key: &str) -> Result<char> {
    if key == "-h" || key == "--help" {
        bail!("help requested");
    }
    for option in s.options.split_ascii_whitespace() {
        if let Some(tail) = option.strip_prefix(key) {
            match tail.chars().next() {
                None => return Ok(' '),
                Some(c @ ('=' | '?')) => return Ok(c),
                _ => {}
            }
        }
    }
    bail!("unknown option '{key}'")
}

pub fn parse(cmd: &str, args: Vec<String>) -> Result<Vec<String>> {
    let Some(s) = spec(cmd) else {
        bail!("{}", unknown(cmd))
    };
    let mut it = args.into_iter();
    let mut out = Vec::new();
    while let Some(arg) = it.next() {
        if arg == "--" {
            if matches!(
                cmd,
                "log" | "show" | "diff" | "checkout" | "tag" | "branch" | "config"
            ) {
                out.push(arg);
            }
            for literal in it {
                // A ref cannot start with '-'. Never feed such a literal
                // back to a command as a flag (e.g. push -- --delete).
                if literal.starts_with('-')
                    && literal != "-"
                    && matches!(
                        cmd,
                        "push"
                            | "pull"
                            | "merge"
                            | "switch"
                            | "commit"
                            | "gc"
                            | "init"
                            | "status"
                            | "count-objects"
                            | "remote"
                            | "verify-commit"
                            | "verify-tag"
                    )
                {
                    bail!("invalid argument '{literal}' after '--'");
                }
                if literal.starts_with('-')
                    && matches!(cmd, "add" | "mv" | "rm" | "restore" | "checkout")
                {
                    out.push(format!("./{literal}"));
                } else {
                    out.push(literal);
                }
            }
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            out.push(arg);
            continue;
        }
        if cmd == "log" && arg[1..].bytes().all(|b| b.is_ascii_digit()) {
            out.push(format!("-n={}", &arg[1..]));
            continue;
        }
        let long = arg.starts_with("--");
        let mut rest = &arg[1..];
        while !rest.is_empty() {
            let (key, attached, mode) = if long {
                let (key, v) = arg
                    .split_once('=')
                    .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
                rest = "";
                (key.to_owned(), v, kind(s, key)?)
            } else {
                let Some(ch) = rest.chars().next() else {
                    break;
                };
                rest = &rest[ch.len_utf8()..];
                let key = format!("-{ch}");
                let mode = kind(s, &key)?;
                let v = if mode != ' ' && !rest.is_empty() {
                    let value = rest.strip_prefix('=').unwrap_or(rest);
                    rest = "";
                    Some(value)
                } else {
                    None
                };
                (key, v, mode)
            };
            match mode {
                ' ' => {
                    ensure!(attached.is_none(), "option '{key}' takes no value");
                    out.push(key);
                }
                '?' if key == "-n" => {
                    out.push(key);
                    if let Some(n) = attached {
                        out.push(n.to_owned());
                    }
                }
                '?' => out.push(attached.map_or_else(|| key.clone(), |v| format!("{key}={v}"))),
                _ => {
                    let value = attached
                        .map(str::to_owned)
                        .or_else(|| it.next())
                        .ok_or_else(|| anyhow::anyhow!("option '{key}' requires a value"))?;
                    if matches!(key.as_str(), "-n" | "--max-count") {
                        ensure!(value.parse::<usize>().is_ok(), "invalid count '{value}'");
                    }
                    if cmd == "tag" {
                        out.extend([key, value]);
                    } else {
                        out.push(format!("{key}={value}"));
                    }
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tokens(cmd: &str, args: &[&str]) -> Result<Vec<String>> {
        parse(cmd, args.iter().map(|s| s.to_string()).collect())
    }
    #[test]
    fn bundled_and_literal_options() -> Result<()> {
        assert_eq!(tokens("commit", &["-am", "-S"])?, ["-a", "-m=-S"]);
        assert_eq!(
            tokens("commit", &["--message=--help"])?,
            ["--message=--help"]
        );
        assert_eq!(tokens("branch", &["-av"])?, ["-a", "-v"]);
        for args in [vec!["-1"], vec!["-n1"], vec!["-n", "1"]] {
            assert_eq!(tokens("log", &args)?, ["-n=1"]);
        }
        assert_eq!(tokens("add", &["--", "--all"])?, ["./--all"]);
        assert_eq!(tokens("log", &["--", "-n"])?, ["--", "-n"]);
        assert_eq!(tokens("config", &["--", "--global"])?, ["--", "--global"]);
        assert!(tokens("tag", &["--missing"]).is_err());
        assert!(tokens("status", &["-s=bad"]).is_err());
        Ok(())
    }
}
