//! Server-side B.9 requests and validation of advertised refs.
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::{Batch, lock, wire};
use crate::{codec, object, repo};

fn public(name: &str) -> bool {
    repo::valid_ref(name) && (name.starts_with("refs/heads/") || name.starts_with("refs/tags/"))
}

pub(super) fn refs(dir: &Path) -> Result<BTreeMap<String, String>> {
    let mut names = BTreeMap::new();
    for group in ["refs/heads", "refs/tags"] {
        for child in repo::ref_files(&dir.join(group))? {
            let name = format!("{group}/{child}");
            if let Some(id) = repo::read_ref(dir, &name)? {
                names.insert(name, id);
            }
        }
    }
    Ok(names)
}

pub(super) struct Advertisement {
    pub(super) head: Option<String>,
    pub(super) refs: BTreeMap<String, String>,
}

impl Advertisement {
    pub(super) fn from_json(msg: &Value) -> Result<Self> {
        // As in reference/seri/remote.py, a pre-extension advertisement
        // without these keys denotes format 1 and the default SHA-256.
        if let Some(format) = msg.get("format") {
            ensure!(
                format.as_u64() == Some(1),
                "unsupported remote format {format}; a newer seri is needed"
            );
        }
        if let Some(ext) = msg.get("extensions") {
            for (name, value) in ext.as_object().context("invalid remote extensions")? {
                repo::check_extension(
                    name,
                    value
                        .as_str()
                        .with_context(|| format!("invalid remote extension {name}"))?,
                )?;
            }
        }
        let head = match msg.get("head").context("missing HEAD")? {
            Value::Null => None,
            Value::String(s)
                if object::valid_id(s) || (s.starts_with("refs/heads/") && repo::valid_ref(s)) =>
            {
                Some(s.to_owned())
            }
            _ => bail!("invalid remote HEAD"),
        };
        let mut refs = BTreeMap::new();
        for (name, id) in msg["refs"].as_object().context("missing refs")? {
            let id = id.as_str().context("expected reference ID")?;
            ensure!(
                public(name) && object::valid_id(id),
                "invalid remote reference {name:?}"
            );
            refs.insert(name.clone(), id.to_owned());
        }
        Ok(Self { head, refs })
    }
}

fn check_target(dir: &Path, name: &str, id: &str) -> Result<()> {
    let obj = codec::read(dir, id)?;
    ensure!(
        obj.kind == "commit" || (name.starts_with("refs/tags/") && obj.kind == "tag"),
        "invalid object type for {name}"
    );
    Ok(())
}

pub(super) fn verify_tips(dir: &Path, remote: &Advertisement) -> Result<()> {
    for (name, id) in &remote.refs {
        check_target(dir, name, id)?;
    }
    if let Some(id) = remote.head.as_ref().filter(|s| object::valid_id(s)) {
        check_target(dir, "HEAD", id)?;
    }
    Ok(())
}

fn update(dir: &Path, req: &Value) -> Result<()> {
    let name = req["ref"].as_str().context("missing ref")?;
    ensure!(public(name), "invalid reference {name:?}");
    let field = |key: &str| -> Result<Option<&str>> {
        match req.get(key) {
            Some(Value::String(s)) if object::valid_id(s) => Ok(Some(s)),
            Some(Value::Null) => Ok(None),
            _ => bail!("invalid or missing {key} ID"),
        }
    };
    let old = field("old")?;
    let new = field("new")?;
    let force = req["force"].as_bool().context("invalid force")?;
    let _lock = lock(dir)?;
    ensure!(
        repo::read_ref(dir, name)?.as_deref() == old,
        "{name} changed since the last fetch"
    );
    let bare = repo::config(dir, "core.bare", "false")?.eq_ignore_ascii_case("true");
    if let Some(branch) = name.strip_prefix("refs/heads/") {
        ensure!(
            bare || !repo::checked_out(dir, branch)?,
            "cannot push to checked out branch {branch}"
        );
    }
    let Some(new) = new else {
        ensure!(old.is_some(), "cannot delete missing reference {name}");
        return repo::write_ref(dir, name, None, "push: deleted");
    };
    check_target(dir, name, new)?;
    if let Some(previous) = old
        && !force
    {
        ensure!(!name.starts_with("refs/tags/"), "tag already exists");
        ensure!(
            repo::is_ancestor(dir, previous, new)?,
            "non-fast-forward push"
        );
    }
    repo::write_ref(dir, name, Some(new), "push")
}

fn ids(req: &Value) -> Result<Vec<&str>> {
    req["ids"]
        .as_array()
        .context("invalid ids")?
        .iter()
        .map(|id| {
            id.as_str()
                .filter(|s| object::valid_id(s))
                .context("invalid object ID")
        })
        .collect()
}

fn put(dir: &Path, input: &mut impl Read, n: u64) -> Result<()> {
    let _lock = lock(dir)?;
    let mut batch = Batch::new(dir)?;
    let view = batch.view.path().to_owned();
    let dir = view.as_path();
    for _ in 0..n {
        let record = wire::record(input)?;
        let obj = codec::decode(dir, &record)?;
        // B.9 orders *all* references before their users, including tree entries,
        // commit parents, and dependencies that are not in a commit's tree.
        for (id, expected) in object::typed_links(&obj)? {
            let kind = match batch.created.get(&id) {
                Some(kind) => kind.clone(),
                None => {
                    codec::read(dir, &id)
                        .with_context(|| format!("missing or invalid reference {id}"))?
                        .kind
                }
            };
            ensure!(kind == expected, "wrong type for {id}: expected {expected}");
        }
        let id = object::id(&obj.kind, &obj.data);
        batch.insert(&id, &obj.kind, &record)?;
    }
    batch.commit()
}

fn request(dir: &Path, req: &Value, input: &mut impl Read, out: &mut impl Write) -> Result<bool> {
    let op = req["op"].as_str().context("missing operation")?;
    let response = match op {
        "refs" => {
            let head = fs::read_to_string(dir.join("HEAD"))?;
            let head = head.trim();
            let target = head.strip_prefix("ref: ").unwrap_or(head);
            let msg = json!({"refs":refs(dir)?, "head":(!target.is_empty()).then_some(target),
                "format":1,"extensions":{"objectformat":"sha256"}});
            Advertisement::from_json(&msg)?;
            msg
        }
        "has" => {
            let mut has = Vec::new();
            for id in ids(req)? {
                has.push(object::path(dir, id).is_file());
            }
            json!({"has":has})
        }
        "get" => {
            for id in ids(req)? {
                let record = fs::read(object::path(dir, id))?;
                let obj = codec::decode(dir, &record)?;
                ensure!(object::id(&obj.kind, &obj.data) == id, "ID mismatch: {id}");
                wire::write_frame(out, &record)?;
            }
            out.flush()?;
            return Ok(true);
        }
        "put" => {
            repo::recovery::run(dir, || {
                put(dir, input, req["n"].as_u64().context("invalid put count")?)
            })?;
            json!({"ok":true})
        }
        "update" => {
            repo::recovery::run(dir, || update(dir, req))?;
            json!({"ok":true})
        }
        "bye" => json!({"ok":true}),
        _ => bail!("unknown operation"),
    };
    wire::write_message(out, &response)?;
    Ok(op != "bye")
}

fn session(dir: &Path, input: &mut impl Read, out: &mut impl Write) -> Result<()> {
    while let Some(req) = wire::message(input)? {
        if !request(dir, &req, input, out)? {
            break;
        }
    }
    Ok(())
}

pub(super) fn serve(root: &Path) -> Result<()> {
    let nested = root.join(".seri");
    let dir = if nested.is_dir() {
        nested.as_path()
    } else {
        root
    };
    let mut out = io::BufWriter::new(io::stdout().lock());
    let result = repo::check_format(dir).and_then(|()| {
        // SSH clients can pass ../shared. Resolve it before adding journal,
        // quarantine and object components. On Windows this also supplies
        // the extended path prefix needed by temporary-file persistence.
        let resolved = dir.canonicalize()?;
        let dir = resolved.as_path();
        drop(repo::recovery::enter(dir, false)?);
        session(dir, &mut io::stdin().lock(), &mut out)
    });
    if let Err(err) = result {
        // A broken frame may leave an unknown amount of input pending. Send one
        // error and close instead of treating record bytes as a new operation.
        wire::write_message(&mut out, &json!({"error":format!("{err:#}")}))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertisement_version_checked_before_refs() -> Result<()> {
        let mut adv = json!({"head":null,"refs":{}});
        Advertisement::from_json(&adv)?;
        for format in [json!(null), json!("1"), json!(true), json!(1.0), json!(2)] {
            adv["format"] = format;
            assert!(Advertisement::from_json(&adv).is_err());
        }
        adv["format"] = json!(1);
        for ext in [json!({}), json!({"ObjectFormat":"sha256"})] {
            adv["extensions"] = ext;
            Advertisement::from_json(&adv)?;
        }
        for ext in [
            json!({"OBJECTFORMAT":"sha1"}),
            json!({"ObjectFormat":"SHA256"}),
            json!({"future":"true"}),
            json!({"objectformat":null}),
            json!(false),
            json!([]),
            json!(null),
        ] {
            adv["extensions"] = ext;
            assert!(Advertisement::from_json(&adv).is_err());
        }
        let tmp = tempfile::tempdir()?;
        let dir = repo::init(tmp.path(), true)?;
        let mut reply = Vec::new();
        request(&dir, &json!({"op":"refs"}), &mut io::empty(), &mut reply)?;
        let msg = wire::message(&mut &reply[..])?.unwrap();
        assert_eq!(msg["format"], 1);
        assert_eq!(msg["extensions"], json!({"objectformat":"sha256"}));
        Ok(())
    }

    #[test]
    fn invalid_ref_update_rejected_before_access() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = repo::init(tmp.path(), true)?;
        for group in ["heads", "tags"] {
            for short in [
                "",
                "@",
                "-n",
                "/a",
                "a/",
                "a.",
                "a..b",
                "a//b",
                "a@{1}",
                "a b",
                "a\u{1f}",
                "a\u{7f}",
                "a~",
                "a^",
                "a:",
                "a?",
                "a*",
                "a[",
                "a\\b",
                ".x",
                "x/.y",
                "foo.lock",
                "foo.lock/bar",
            ] {
                let name = format!("refs/{group}/{short}");
                let req = json!({"op":"update","ref":name,"old":null,"new":null,"force":true});
                let err = update(&dir, &req).unwrap_err();
                assert!(
                    err.to_string().starts_with("invalid reference"),
                    "{name:?}: {err}"
                );
            }
            for good in [
                "a",
                "a@b",
                "release/-1",
                "demo.tmp",
                "参考/第1版",
                "x.locked",
                "a.b/c",
                "a]",
            ] {
                assert!(public(&format!("refs/{group}/{good}")), "{good}");
            }
        }
        Ok(())
    }

    #[test]
    fn delete_requires_explicit_null_and_current_non_null_id() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = repo::init(tmp.path(), true)?;
        let id = "a".repeat(64);
        for name in ["refs/heads/topic", "refs/tags/mix/v1"] {
            repo::write_ref(&dir, name, Some(&id), "create")?;
            let mut req = json!({"op":"update","ref":name,"old":id,"force":true});
            assert!(update(&dir, &req).is_err());
            for wrong in [json!(""), json!(false), json!(42), json!({})] {
                req["new"] = wrong;
                assert!(update(&dir, &req).is_err());
            }
            req["new"] = Value::Null;
            for wrong in [Value::Null, json!("b".repeat(64)), json!("bad")] {
                req["old"] = wrong;
                assert!(update(&dir, &req).is_err());
                assert_eq!(repo::read_ref(&dir, name)?.as_ref(), Some(&id));
            }
            req["old"] = json!(id);
            req["force"] = json!(false);
            let mut response = Vec::new();
            request(&dir, &req, &mut io::empty(), &mut response)?;
            assert_eq!(
                wire::message(&mut response.as_slice())?,
                Some(json!({"ok":true}))
            );
            assert!(repo::read_ref(&dir, name)?.is_none());
            req["old"] = Value::Null;
            assert!(update(&dir, &req).is_err());
        }
        Ok(())
    }

    #[test]
    fn force_cannot_delete_checked_out_branch() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = repo::init(tmp.path(), false)?;
        let id = "a".repeat(64);
        repo::write_ref(&dir, "refs/heads/main", Some(&id), "create")?;
        for name in ["refs/heads/main", "refs/heads/MAIN"] {
            let req = json!({"op":"update","ref":name,"old":id,"new":null,"force":true});
            assert!(update(&dir, &req).is_err());
            assert_eq!(repo::read_ref(&dir, "refs/heads/main")?.as_ref(), Some(&id));
        }
        Ok(())
    }

    #[test]
    fn invalid_ref_and_invalid_ids() {
        let id = "a".repeat(64);
        for bad in [
            "refs/heads/../../HEAD",
            "refs/remotes/bad",
            "refs/tags/../x",
            "refs/heads/",
        ] {
            let msg = json!({"head":null, "refs":{(bad):id}});
            assert!(Advertisement::from_json(&msg).is_err());
        }
        assert!(ids(&json!({"ids":[id, "x"]})).is_err());
    }

    #[test]
    fn extensions_identified_locally_and_rejected_by_put() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let base = "a".repeat(64);
        let hdr = json!({"type":"pcm","enc":"delta","deps":[base],"p":{
            "bits":24,"base":{"cat":[base],"off":0,"len":1},"hist":null,"depth":1
        }});
        let mut custom = codec::encode("blob", b"custom")?;
        let start = custom.windows(3).position(|v| v == b"raw").unwrap();
        custom[start..start + 3].copy_from_slice(b"x-a");
        for (record, missing) in [
            (custom, "encoding \"x-a\""),
            (
                codec::encode_delta(
                    hdr,
                    json!({"ops":[{"t":"COPY","b":0,"n":1,"m":1000}]}),
                    &[0],
                    &[],
                )?,
                "model 1000",
            ),
        ] {
            let error = codec::decode(dir, &record).unwrap_err();
            assert!(error.to_string().contains(missing));
            let mut batch = Vec::new();
            wire::write_frame(&mut batch, &codec::encode("blob", b"new")?)?;
            wire::write_frame(&mut batch, &record)?;
            let error = put(dir, &mut batch.as_slice(), 2).unwrap_err();
            assert!(error.to_string().contains(missing));
            assert!(!object::path(dir, &object::id("blob", b"new")).exists());
        }
        Ok(())
    }

    #[test]
    fn rollback_only_new_records() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let old = object::put(dir, "blob", b"existing")?;
        let new = object::id("blob", b"new");
        let mut stream = Vec::new();
        for data in [b"existing".as_slice(), b"new"] {
            wire::write_frame(&mut stream, &codec::encode("blob", data)?)?;
        }
        wire::write_frame(&mut stream, b"damaged")?;
        assert!(put(dir, &mut stream.as_slice(), 3).is_err());
        assert!(object::path(dir, &old).is_file());
        assert!(!object::path(dir, &new).exists());
        Ok(())
    }

    #[test]
    fn invalid_audio_rolls_back_all_records() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let parts = [0u8; 44];
        let parts_id = object::id("blob", &parts);
        let descriptor = serde_json::to_vec(&json!({
            "format":{"kind":"wav","sample":"i","bits":16,"channels":1,
                      "rate":48000,"prefix":44,"payload":0},
            "parts": parts_id, "frames":0, "block":48000,"carry":0,"restart":4,
            "blocks":[], "lens":[], "file":{"size":44,"exact":"bytes","sha256":"0".repeat(64)}
        }))?;
        object::validate("audio", &descriptor)?;
        let mut stream = Vec::new();
        wire::write_frame(&mut stream, &codec::encode("blob", &parts)?)?;
        wire::write_frame(&mut stream, &codec::encode("audio", &descriptor)?)?;
        let err = put(dir, &mut stream.as_slice(), 2).unwrap_err();
        assert!(err.to_string().contains("invalid received audio"));
        assert!(!object::path(dir, &parts_id).exists());
        assert!(!object::path(dir, &object::id("audio", &descriptor)).exists());
        Ok(())
    }

    #[test]
    fn reject_malformed_requests() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        for req in [
            json!({"op":"put","n":-1}),
            json!({"op":"update","ref":"refs/heads/main","new":"a".repeat(64),"force":true}),
            json!({"op":"get","ids":[3]}),
            json!({"op":"has","ids":["../../HEAD"]}),
        ] {
            assert!(request(tmp.path(), &req, &mut io::empty(), &mut io::sink()).is_err());
        }
        Ok(())
    }
}
