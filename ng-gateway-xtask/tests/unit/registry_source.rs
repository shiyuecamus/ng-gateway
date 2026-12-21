//! The registration API can only relocate the four approved public edges.
use super::{relocate, Client, StagedDependency, CRATES_IO};
use crate::sdk::{
    archive::{graph::Edge, Archives},
    contract::PACKAGES,
};
use anyhow::Result as AnyhowResult;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::symlink,
};

#[test]
fn redirected_dependencies_are_rejected_before_anonymous_serving() -> AnyhowResult<()> {
    let mut public = json!({"name":"installed","package":"ng-gateway-error","req":"=0.5.0",
        "features":[],"kind":"normal","registry":CRATES_IO,"optional":false,"default_features":true,
        "target":null,"public":null,"artifact":null,"bindep_target":null,"lib":false});
    let mut third = public.clone();
    third["name"] = json!("arc-swap");
    third["package"] = Value::Null;
    third["req"] = json!("^1.9.2");
    let expected = BTreeSet::from([
        serde_json::from_value::<Edge>(public.clone())?,
        serde_json::from_value::<Edge>(third.clone())?,
    ]);
    let review = |value: &Value| -> AnyhowResult<Value> {
        let mut dependencies = Vec::<StagedDependency>::deserialize(&value["deps"])?;
        relocate(&mut dependencies, &expected)?;
        Ok(json!({"deps":dependencies}))
    };
    let good = review(&json!({"deps":[public,third]}))?;
    assert_eq!(good["deps"][0]["registry"], Value::Null);
    assert_eq!(good["deps"][1]["registry"], CRATES_IO);
    for (field, changed) in [
        ("registry", json!("https://example.invalid/not-the-index")),
        ("kind", json!("dev")),
        ("optional", json!(true)),
        ("package", json!("ng-gateway-models")),
        ("target", json!("cfg(unix)")),
        ("artifact", json!(["bin"])),
        ("features", json!(["new"])),
    ] {
        let mut denied = json!({"deps":[public,third]});
        denied["deps"][1][field] = changed;
        assert!(review(&denied).is_err(), "{field}");
    }
    for key in ["public", "artifact", "target", "bindep_target", "package"] {
        let mut incomplete = json!({"deps":[public,third]});
        incomplete["deps"][1]
            .as_object_mut()
            .expect("dependency")
            .remove(key);
        assert!(review(&incomplete).is_err(), "Missing {key}");
    }
    public["registry"] = Value::Null;
    assert!(review(&json!({"deps":[public,third]})).is_err());
    assert!(review(&json!({"deps":[third,third]})).is_err());
    Ok(())
}

/// A local registry binds the unmodified Cargo index even when relocation
/// would produce identical sparse responses from two different inputs.
#[test]
fn staging_checks_the_original_source_before_and_after_handoff() -> AnyhowResult<()> {
    let work = tempfile::tempdir()?;
    let root = work.path().canonicalize()?;
    let staged = root.join("tmp-registry");
    let index = staged.join("index/ng/-g");
    fs::create_dir_all(&index)?;
    let mut checksums = BTreeMap::new();
    for name in PACKAGES {
        let sha = hex::encode(Sha256::digest(name.as_bytes()));
        let row = json!({"name":name,"vers":"0.5.0","deps":[],"features":{},"features2":null,
            "cksum":sha,"yanked":false,"links":null,"rust_version":null,"pubtime":null,"v":2});
        fs::write(index.join(name), format!("{row}\n"))?;
        for dir in [&root, &staged] {
            fs::write(dir.join(format!("{name}-0.5.0.crate")), name)?;
        }
        checksums.insert(name.to_owned(), sha);
    }
    let archives = || -> AnyhowResult<Archives> {
        Ok(Archives {
            directory: root.clone(),
            version: "0.5.0".parse()?,
            checksums: checksums.clone(),
            dependencies: PACKAGES
                .into_iter()
                .map(|name| (name.to_owned(), BTreeSet::new()))
                .collect(),
        })
    };
    let name = "ng-gateway-error";
    let entry = index.join(name);
    let raw = fs::read_to_string(&entry)?;
    fs::remove_file(&entry)?;
    archives()?.recheck()?;
    assert!(archives()?
        .stage()
        .is_err_and(|e| e.to_string().contains("Missing index")));
    for bad in [
        format!("{raw}{raw}"),
        raw.replace(&checksums[name], &"a".repeat(64)),
        raw.replace("0.5.0", "0.5.1"),
        raw.replace("\"yanked\":false", "\"yanked\":true"),
        raw.replace("\"v\":2", "\"v\":1"),
    ] {
        assert_ne!(raw, bad);
        fs::write(&entry, bad)?;
        assert!(archives()?.stage().is_err());
    }
    fs::write(&entry, &raw)?;
    let source = archives()?.stage()?;
    let local = root.join("consumer");
    fs::create_dir(&local)?;
    let snapshot = source.snapshot(Some(&local), Client::Local)?;
    let docker = source.snapshot(None, Client::Docker)?;
    assert!(snapshot.packages == docker.packages);
    assert_eq!(
        fs::read_to_string(local.join(format!("{name}.crate")))?,
        name
    );
    fs::write(&entry, raw.replace('\n', " "))?;
    assert!(source.snapshot(None, Client::Local).is_err());
    fs::write(&entry, &raw)?;
    let file = format!("{name}-0.5.0.crate");
    for dir in [&staged, &root] {
        let path = dir.join(&file);
        fs::write(&path, name.to_uppercase())?;
        assert!(source.snapshot(None, Client::Docker).is_err());
        fs::write(&path, name)?;
    }
    fs::remove_file(staged.join(&file))?;
    symlink(root.join(&file), staged.join(&file))?;
    assert!(source.snapshot(None, Client::Local).is_err());
    assert!(archives()?.stage().is_err());
    work.close()?;
    Ok(())
}
