#![forbid(unsafe_code)]

mod cli;
use anyhow::{Context, Result};
use std::io::{self, Write};
use std::{env, process::ExitCode};

const HELP: &str = "seri — version control for exported audio

Usage: seri <command> [options]

Start       init [--bare] [path] | clone <url> [path] | config [--global] key [value]
Stage       add [--renormalize] [--block seconds] [--carry seconds] [--restart n] [--effort fast|max] <paths...>
            rm [-r] [--cached] <paths...> | mv <old> <new> | status [-s]
History     commit [-a] [-s software] [-S | --no-gpg-sign] [--author 'Name <email>'] [--allow-empty] -m message
            log [--oneline] [--graph] [-n count] [rev] [-- paths...] | show [rev]
            show <rev>:<path> [-o <file>] | diff [--stat] [--cached] [rev [rev]]
            branch [-d|-D] [name] [rev] | reflog
Tags        tag [-n [lines]] [-l [pattern...]] | tag [-f] [-a | -s] [-m message] <name> [commit]
            tag -d <name>...
Signatures  verify-commit <commit>... | verify-tag <tag>...
Work tree   switch [-c | --detach] <branch> | checkout <rev> | restore [-s rev] [--staged] <paths...>
            merge [-s ours] <branches...> | merge --abort
            checkout --ours|--theirs=<branch> <path>
Remote      remote [add name url | remove name] | fetch [remote] | pull [remote] [branch]
            push [remote] [branch-or-tag] [--tags] [--force]
            push --delete <remote> <branch-or-tag> | serve <repository>
Maintenance fsck | count-objects | gc [--prune-now]";

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(err) if err.is::<seri::ClosedOutput>() => ExitCode::SUCCESS,
        Err(err) => {
            let text = if err.chain().any(|e| {
                e.downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::StorageFull)
            }) {
                format!("error: disk full. Free space and try again. {err:#}")
            } else {
                format!("{err:#}")
            };
            let (prefix, code) = if text == "setting not found" {
                return ExitCode::FAILURE;
            } else if text.starts_with("usage:") || text.starts_with("invalid arguments for seri") {
                ("", 129)
            } else if text.starts_with("error:") {
                ("", 1)
            } else if [
                "rejected:",
                "nothing to commit",
                "remote: \"cannot push to checked out branch",
                "resolve conflicts",
                "signature verification failed",
                "no matching",
                "unknown tag",
                "local changes",
                "branch is not merged",
                "unknown branch",
                "cannot delete checked out branch",
            ]
            .iter()
            .any(|p| text.starts_with(p))
            {
                ("error: ", 1)
            } else {
                ("fatal: ", 128)
            };
            let _ = writeln!(io::stderr().lock(), "{prefix}{text}");
            ExitCode::from(code)
        }
    }
}

fn run() -> Result<u8> {
    let mut args = env::args_os()
        .skip(1)
        .map(|s| s.into_string().ok().context("invalid UTF-8 argument"))
        .collect::<Result<Vec<_>>>()?
        .into_iter();
    let cmd = args.next().unwrap_or_else(|| "--help".into());
    let mut stdout = io::stdout().lock();
    if matches!(cmd.as_str(), "--help" | "-h" | "help") {
        if let Some(name) = args.next() {
            if let Some(usage) = cli::usage(&name) {
                seri::output(writeln!(stdout, "{usage}"))?;
            } else {
                eprintln!("{}", cli::unknown(&name));
                return Ok(1);
            }
        } else {
            seri::output(writeln!(stdout, "{HELP}"))?;
        }
    } else if matches!(cmd.as_str(), "--version" | "-V" | "version") {
        seri::output(writeln!(stdout, "seri {}", env!("CARGO_PKG_VERSION")))?;
    } else {
        drop(stdout);
        let Some(usage) = cli::usage(&cmd) else {
            if cmd.starts_with('-') {
                eprintln!("error: unknown option '{cmd}'\n{HELP}");
                return Ok(129);
            }
            eprintln!("{}", cli::unknown(&cmd));
            return Ok(1);
        };
        let args = match cli::parse(&cmd, args.collect()) {
            Ok(v) => v,
            Err(err) => {
                if err.to_string() != "help requested" {
                    eprintln!("error: {err}");
                }
                eprintln!("{usage}");
                return Ok(129);
            }
        };
        seri::repo::run(&cmd, args)?;
    }
    Ok(0)
}
