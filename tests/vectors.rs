//! Test the on-disk records directly. No Python, fixture generation or network.
use anyhow::{Context, Result, ensure};
use seri::{codec, object};
use std::{fs, path::Path};

fn check(dir: &str, counts: (usize, usize)) -> Result<()> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(dir);
    let manifest = object::parse(&fs::read(dir.join("manifest.json"))?)?;
    let good = manifest["good"]
        .as_array()
        .context("missing good vectors")?;
    let bad = manifest["bad"].as_array().context("missing bad vectors")?;
    ensure!(
        (good.len(), bad.len()) == counts,
        "unexpected vector counts"
    );
    for v in good {
        let key = v["id"].as_str().context("missing ID")?;
        let obj = codec::read(&dir, key).with_context(|| v["note"].to_string())?;
        ensure!(
            obj.kind == v["type"] && object::id(&obj.kind, &obj.data) == key,
            "ID/type mismatch: {v}"
        );
    }
    for v in bad {
        let key = v["id"].as_str().context("missing ID")?;
        ensure!(
            object::path(&dir, key).is_file(),
            "missing bad vector {key}"
        );
        ensure!(codec::read(&dir, key).is_err(), "accepted bad vector: {v}");
    }
    Ok(())
}

#[test]
fn appendix_b8_55_good_51_bad() -> Result<()> {
    check("vectors", (55, 51))
}

#[test]
fn flac_depths_12_16_20() -> Result<()> {
    check("vectors-flac", (3, 0))
}
