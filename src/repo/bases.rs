//! A record is addressed by decoded content, so even a new import can reuse
//! a delta first stored on an unrelated branch. Check its bases at commit time.
use super::*;

fn blocks(dir: &Path, files: &Index) -> Result<HashSet<String>> {
    let mut ids = HashSet::new();
    for file in files.values().filter(|f| f.kind == "audio") {
        let audio = json_object(dir, &file.id, "audio")?;
        for row in arr(&audio["blocks"])? {
            for id in arr(row)? {
                ids.insert(string(id)?.to_owned());
            }
        }
    }
    Ok(ids)
}

pub(super) fn check_bases(dir: &Path, idx: &Index, tips: &[String]) -> Result<()> {
    let mut allowed = HashSet::new();
    let mut seen = HashSet::new();
    let mut older = VecDeque::new();
    for id in tips {
        allowed.extend(blocks(dir, &snapshot(dir, Some(id))?)?);
        seen.insert(id.clone());
        older.extend(parents(&json_object(dir, id, "commit")?)?);
    }
    for id in blocks(dir, idx)? {
        if allowed.contains(&id) {
            continue;
        }
        let path = object::path(dir, &id);
        ensure!(
            !path.is_symlink() && !path.parent().is_some_and(Path::is_symlink),
            "symlink in PCM path"
        );
        let deps = codec::dependencies(&fs::read(&path)?)?;
        if deps.is_empty() {
            continue;
        }
        // In the normal case every dependency belongs to the first parent.
        while !deps.iter().all(|base| allowed.contains(base)) {
            let Some(ancestor) = older.pop_front() else {
                // Keep the same ID and signatures, dropping the unrelated base.
                let obj = codec::read(dir, &id)?;
                ensure!(obj.kind == "pcm", "expected PCM");
                let full = codec::encode("pcm", &obj.data)?;
                ensure!(
                    codec::decode(dir, &full)?.data == obj.data,
                    "PCM self-check failed"
                );
                object::atomic(&path, &full)?;
                break;
            };
            if seen.insert(ancestor.clone()) {
                allowed.extend(blocks(dir, &snapshot(dir, Some(&ancestor))?)?);
                older.extend(parents(&json_object(dir, &ancestor, "commit")?)?);
            }
        }
    }
    Ok(())
}
