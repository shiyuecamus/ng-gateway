//! Physical fixture invariants from the original uncompressed worksheet members.
use super::{Input, Request};
use anyhow::{Context, Result as AnyhowResult};
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::symlink};

#[test]
fn generated_worksheets_match_registered_original_members() -> AnyhowResult<()> {
    for (input, channel, expected) in [
        (
            Input::Dense { points: 1 },
            1,
            "410b52ec21bf9022c7689aa760e425eb15e7ed981aad5e629192639e5427bb90",
        ),
        (
            Input::Dense { points: 1000 },
            1,
            "46b785465675ae220abff3af26b61d0d2b3233d7df37c2bbd4affdbf07b69e7b",
        ),
        (
            Input::Dense { points: 100000 },
            10,
            "af60d7ffcb7a7ea5e35aacbf58b1e382f267328bc0da3aa8360ce381296ac171",
        ),
        (
            Input::NamedSingle {},
            1,
            "c388fdf2ef8e4c6177108cc6403e92df19c621cdc2f8d3e1b90f7d9bb54186d1",
        ),
        (
            Input::Snapshot {},
            1,
            "93c2f5535fb11256c8a49353c8cf5bac262c62f459d212892724ac54fc78e2d9",
        ),
    ] {
        let folder = tempfile::tempdir()?;
        let mut out = fs::File::create_new(folder.path().join("sheet"))?;
        input.fill(&mut out, channel)?;
        drop(out);
        let mut file = fs::File::open(folder.path().join("sheet"))?;
        let mut hasher = Sha256::new();
        let mut buf = [0; 16 * 1024];
        loop {
            let size = std::io::Read::read(&mut file, &mut buf)?;
            if size == 0 {
                break;
            }
            hasher.update(&buf[..size]);
        }
        assert_eq!(hex::encode(hasher.finalize()), expected, "{input:?}");
    }
    Ok(())
}

#[test]
fn no_input_can_supply_a_role_an_endpoint_or_an_unregistered_size() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().canonicalize()?.join("request");
    for invalid in [
        r#"{"schema_version":1,"inputs":[]}"#,
        r#"{"schema_version":1,"inputs":[{"kind":"dense","points":0}]}"#,
        r#"{"schema_version":1,"inputs":[{"kind":"dense","points":10001}]}"#,
        r#"{"schema_version":1,"inputs":[{"kind":"named_single","points":1}]}"#,
        r#"{"schema_version":1,"inputs":[{"kind":"snapshot","role":"baseline"}]}"#,
        r#"{"schema_version":1,"inputs":[{"kind":"snapshot"},{"kind":"snapshot"}]}"#,
        r#"{"schema_version":1,"inputs":[{"kind":"dense","points":100,"points":1000}]}"#,
        r#"{"schema_version":1,"inputs":[{"kind":"dense","points":100}],"host":"elsewhere"}"#,
        r#"{"schema_version":2,"inputs":[{"kind":"snapshot"}]}"#,
    ] {
        fs::write(&path, invalid)?;
        assert!(Request::read(&path).is_err(), "{invalid}");
    }
    Ok(())
}

#[test]
fn generation_cannot_replace_or_traverse_an_existing_path() -> AnyhowResult<()> {
    let owner = tempfile::tempdir()?;
    let root = owner.path().canonicalize()?;
    let source = root.join("request");
    fs::write(
        &source,
        r#"{"schema_version":1,"inputs":[{"kind":"named_single"}]}"#,
    )?;
    let linked = root.join("alias");
    symlink(&source, &linked)?;
    assert!(Request::read(&linked).is_err());
    let request = Request::read(&source)?;
    let first = request.publish(&root.join("first"))?;
    let second = request.publish(&root.join("second"))?;
    assert_eq!(
        first.files.first().context("Missing first")?.sha256,
        second.files.first().context("Missing second")?.sha256
    );
    assert!(request.publish(&root.join("first")).is_err());
    symlink(root.join("first"), root.join("other"))?;
    assert!(request.publish(&root.join("other/subdirectory")).is_err());
    assert!(request.publish(&root.join("other")).is_err());
    assert!(request.publish(&root.join("first/../escape")).is_err());
    assert!(!root.join("escape").exists());
    Ok(())
}
