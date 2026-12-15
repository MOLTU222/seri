//! Commit and tag presentation. Revision ranges exclude the entire ancestry
//! of the left side. Path-limited walks follow a matching parent at merges.
use super::*;

struct Display {
    oneline: bool,
    stat: bool,
    patch: bool,
    paths: Vec<String>,
}

fn person(label: &str, who: &Value) -> Result<()> {
    outln!(
        "{label}: {} <{}>\nDate:   {}",
        string(&who["name"])?,
        string(&who["email"])?,
        date::display(who)?
    );
    Ok(())
}

fn annotation(dir: &Path, name: &str) -> Result<()> {
    if name.contains(['^', '~']) {
        return Ok(());
    }
    let obj = codec::read(dir, &lookup(dir, name)?)?;
    if obj.kind == "tag" {
        let tag = parse(&obj.data)?;
        outln!("tag {}", string(&tag["tag"])?);
        person("Tagger", &tag["tagger"])?;
        outln!("\n{}\n", string(&tag["message"])?.trim_end());
    }
    Ok(())
}

impl Display {
    fn files(&self, dir: &Path, id: Option<&str>) -> Result<Index> {
        let mut tree = snapshot(dir, id)?;
        if !self.paths.is_empty() {
            tree.retain(|name, _| selected(name, &self.paths));
        }
        Ok(tree)
    }

    fn changed(&self, dir: &Path, key: &str, next: &mut Vec<String>) -> Result<bool> {
        if self.paths.is_empty() {
            return Ok(true);
        }
        let files = self.files(dir, Some(key))?;
        if next.is_empty() {
            return Ok(!files.is_empty());
        }
        for id in next.iter() {
            let parent = self.files(dir, Some(id))?;
            let mut same = parent.len() == files.len();
            for (p, e) in &files {
                if !same || !equivalent(dir, Some(e), parent.get(p))? {
                    same = false;
                    break;
                }
            }
            if same {
                // This merge took exactly this parent's version of the path.
                *next = vec![id.clone()];
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn commit(&self, dir: &Path, key: &str, c: &Value) -> Result<()> {
        let msg = string(&c["message"])?;
        if self.oneline {
            outln!("{} {}", &key[..10], msg.lines().next().unwrap_or_default());
        } else {
            outln!("commit {key}");
            let ids = parents(c)?;
            if ids.len() > 1 {
                let short = ids.iter().map(|p| &p[..10]).collect::<Vec<_>>();
                outln!("Merge: {}", short.join(" "));
            }
            person("Author", &c["author"])?;
            let software = string(&c["software"])?;
            if !software.is_empty() {
                outln!("Software: {software}");
            }
            outln!("\n    {}\n", msg.trim_end().replace('\n', "\n    "));
        }
        if self.patch {
            let old = self.files(dir, c["parents"][0].as_str())?;
            let snap = self.files(dir, Some(key))?;
            diff(dir, &old, &snap, self.stat)?;
            if self.stat {
                for (name, e) in &snap {
                    if e.kind == "audio" && old.get(name) != Some(e) {
                        let a = json_object(dir, &e.id, "audio")?;
                        let secs = a["frames"].as_u64().context("frames")? as f64
                            / a["format"]["rate"].as_u64().context("rate")? as f64;
                        outln!("  {name}  {secs:.3}s");
                    }
                }
            }
        }
        Ok(())
    }
}

// Iterative reverse postorder puts every child before all of its parents.
// The rightmost branch is rendered first, as in a two-parent Git graph.
fn graph_order(dir: &Path, start: &str, excluded: &HashSet<String>) -> Result<Vec<String>> {
    let mut stack = vec![(start.to_owned(), false)];
    let mut seen = HashSet::new();
    let mut output = Vec::new();
    while let Some((key, visited)) = stack.pop() {
        if visited {
            output.push(key);
        } else if !excluded.contains(&key) && seen.insert(key.clone()) {
            let next = parents(&json_object(dir, &key, "commit")?)?;
            stack.push((key, true));
            stack.extend(next.into_iter().rev().map(|p| (p, false)));
        }
    }
    output.reverse();
    Ok(output)
}

fn graph_lines(lanes: &mut Vec<String>, pos: usize, next: &[String]) -> (String, String) {
    let mut marker = "| ".repeat(lanes.len());
    marker.replace_range(pos * 2..pos * 2 + 1, "*");
    lanes.remove(pos);
    let mut inserted = 0;
    for parent in next {
        if !lanes.contains(parent) {
            lanes.insert(pos + inserted, parent.clone());
            inserted += 1;
        }
    }
    let connector = match inserted {
        0 if !lanes.is_empty() => format!("{}|/", "| ".repeat(pos.saturating_sub(1))),
        2.. => {
            marker.push_str(&"  ".repeat(inserted - 1));
            format!("{}|{}", "| ".repeat(pos), "\\".repeat(inserted - 1))
        }
        _ => String::new(),
    };
    (marker, connector)
}

pub(super) fn run(dir: &Path, show: bool, mut args: Vec<String>) -> Result<()> {
    if show {
        let output = opt(&mut args, &["-o", "--output"])?;
        if output.is_some()
            || args
                .iter()
                .take_while(|s| *s != "--")
                .any(|s| s.contains(':'))
        {
            ensure!(args.len() == 1, "usage: seri show <rev>:<path> [-o <file>]");
            return export::run(dir, &args[0], output.as_deref());
        }
    }
    let paths = if let Some(pos) = args.iter().position(|s| s == "--") {
        args.drain(pos..)
            .skip(1)
            .map(|s| relative(dir, &s))
            .collect::<Result<_>>()?
    } else {
        Vec::new()
    };
    let oneline = flag(&mut args, &["--oneline"]);
    let stat = flag(&mut args, &["--stat"]);
    let graph = flag(&mut args, &["--graph"]);
    let suppress = flag(&mut args, &["-s", "--no-patch"]);
    let view = Display {
        oneline,
        stat,
        patch: (show || stat) && !suppress,
        paths,
    };
    let mut count = opt(&mut args, &["-n", "--max-count"])?
        .map(|s| s.parse::<usize>())
        .transpose()
        .context("invalid commit count")?
        .unwrap_or(usize::MAX);
    ensure!(
        args.len() <= 1,
        "usage: seri {} [options] [rev] [-- paths...]",
        if show { "show" } else { "log" }
    );
    let rev = args.first().map_or("HEAD", String::as_str);
    let mut excluded = HashSet::new();
    let start = if !show && let Some((left, right)) = rev.split_once("..") {
        let left = if left.is_empty() { "HEAD" } else { left };
        excluded.extend(walk(dir, &resolve(dir, left)?)?);
        if right.is_empty() { "HEAD" } else { right }
    } else {
        rev
    };
    let id = match resolve(dir, start) {
        Err(err) if err.to_string().starts_with("unknown revision ") => {
            bail!(
                "ambiguous argument '{start}': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'seri <command> [<revision>...] -- [<file>...]'"
            )
        }
        result => result?,
    };
    if count == 0 {
        return Ok(());
    }
    if show {
        annotation(dir, start)?;
        return view.commit(dir, &id, &json_object(dir, &id, "commit")?);
    }

    // A normal limited log should not load older commits unnecessarily.
    let mut pending = if graph {
        VecDeque::from(graph_order(dir, &id, &excluded)?)
    } else {
        VecDeque::from([id.clone()])
    };
    let mut lanes = vec![id];
    while let Some(key) = pending.pop_front() {
        if !excluded.insert(key.clone()) {
            continue;
        }
        let c = json_object(dir, &key, "commit")?;
        let mut next = parents(&c)?;
        let display = view.changed(dir, &key, &mut next)?;
        let mut connector = String::new();
        if graph {
            // A path filter may have removed an entire side of a merge.
            let Some(pos) = lanes.iter().position(|lane| lane == &key) else {
                continue;
            };
            next.retain(|id| !excluded.contains(id));
            let (marker, link) = graph_lines(&mut lanes, pos, &next);
            if display {
                crate::output(std::io::Write::write_fmt(
                    &mut std::io::stdout().lock(),
                    format_args!("{marker}"),
                ))?;
                connector = link;
            }
        } else {
            pending.extend(next);
        }
        if display {
            view.commit(dir, &key, &c)?;
            count -= 1;
            if count == 0 {
                break;
            }
            if !connector.is_empty() {
                outln!("{connector}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_walk_and_graph_at_merge() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = init(root.path(), true)?;
        let commit = |content: &[u8], parents: &[&str]| -> Result<String> {
            let blob = object::put(&dir, "blob", content)?;
            let files = Index::from([("mix".to_owned(), Entry::new("blob", blob, false))]);
            let tree = write_tree(&dir, &files)?;
            let who = json!({"name":"Test","email":"","time":0,"tz":"+0000"});
            let c = json!({"tree":tree,"parents":parents,"author":who,"committer":who,
                "message":"message","software":""});
            object::put(&dir, "commit", &serde_json::to_vec(&c)?)
        };
        let root = commit(b"initial", &[])?;
        let left = commit(b"left", &[&root])?;
        let right = commit(b"right", &[&root])?;
        let merge = commit(b"left", &[&left, &right])?;
        let view = Display {
            oneline: true,
            stat: false,
            patch: false,
            paths: vec!["mix".into()],
        };
        let mut next = vec![left.clone(), right.clone()];
        assert!(!view.changed(&dir, &merge, &mut next)?);
        assert_eq!(next, [left.as_str()]);
        assert!(view.changed(&dir, &left, &mut vec![root.clone()])?);

        let mut lanes = vec![merge.clone()];
        let split = graph_lines(&mut lanes, 0, &[left.clone(), right.clone()]);
        assert_eq!(split, ("*   ".to_owned(), "|\\".to_owned()));
        assert_eq!(
            graph_lines(&mut lanes, 1, std::slice::from_ref(&root)).0,
            "| * "
        );
        assert_eq!(
            graph_lines(&mut lanes, 0, std::slice::from_ref(&root)).1,
            "|/"
        );
        assert_eq!(lanes, [root.as_str()]);
        let all = graph_order(&dir, &merge, &HashSet::new())?;
        assert_eq!(
            all,
            [merge.as_str(), right.as_str(), left.as_str(), root.as_str()]
        );
        let excluded = walk(&dir, &left)?.into_iter().collect();
        assert_eq!(graph_order(&dir, &merge, &excluded)?, [merge, right]);
        Ok(())
    }
}
