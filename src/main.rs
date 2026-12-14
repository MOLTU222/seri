#![forbid(unsafe_code)]

use anyhow::{Context, Result};
use std::{env, process::ExitCode};

const HELP: &str = "seri — version control for exported audio

Usage: seri <command> [options]

Start       init [--bare] [path] | clone <url> [path] | config key [value]
Stage       add [--block seconds] [--carry seconds] [--restart n] [--effort fast|max] <paths...>
            rm [-r] [--cached] <paths...> | mv <old> <new> | status
History     commit [-a] [-s software] [-S | --no-gpg-sign] [--author 'Name <email>'] [--allow-empty] -m message
            log [--oneline] [-n count] [rev] | show [rev] | diff [--stat] <rev> <rev>
            branch [-d|-D] [name] [rev] | reflog
Tags        tag [-n [lines]] [-l [pattern...]] | tag [-f] [-a | -s] [-m message] <name> [commit]
            tag -d <name>...
Signatures  verify-commit <commit>... | verify-tag <tag>...
Work tree   switch [-c] <branch> | checkout <rev> | restore [-s rev] [--staged] <paths...>
            merge [-s ours] <branches...> | merge --abort
            checkout --ours|--theirs=<branch> <path>
Remote      remote [add name url | remove name] | fetch [remote] | pull [remote] [branch]
            push [remote] [branch-or-tag] [--tags] [--force]
            push --delete <remote> <branch-or-tag> | serve <repository>
Maintenance fsck | count-objects | gc [--prune-now]";

fn main() -> ExitCode {
    let result = run();
    if let Err(err) = result {
        eprintln!("seri: {err:#}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
fn run() -> Result<()> {
    let mut args = env::args_os()
        .skip(1)
        .map(|s| s.into_string().ok().context("invalid UTF-8 argument"))
        .collect::<Result<Vec<_>>>()?
        .into_iter();
    let cmd = args.next().unwrap_or_else(|| "--help".into());
    let args: Vec<_> = args.collect();
    if matches!(cmd.as_str(), "--help" | "-h" | "help")
        || args.first().is_some_and(|s| s == "--help" || s == "-h")
    {
        println!("{HELP}")
    } else if matches!(cmd.as_str(), "--version" | "-V") {
        println!("seri {}", env!("CARGO_PKG_VERSION"))
    } else {
        return seri::repo::run(&cmd, args);
    }
    Ok(())
}
