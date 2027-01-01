//! Small independently encoded archives exercise the same strict decoder as real packages.
use super::{graph, Contents, Origin};
use crate::sdk::contract::Package;
use anyhow::Result as AnyhowResult;
use flate2::{write::GzEncoder, Compression};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Write,
    path::Path,
};
use tar::{Builder, EntryType, Header};

const STEM: &str = "ng-gateway-sdk-0.5.0";
const PACKAGE: &str = "ng-gateway-sdk";
const HEADER: &str = "abi/ng_gateway_plugin_v5.h";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// Make a real gzip tar, including cases a safe unpacker would never produce.
fn package(
    path: &Path,
    entries: &[(&str, &[u8])],
    unusual: Option<(&str, EntryType)>,
) -> AnyhowResult<()> {
    let encoder = GzEncoder::new(File::create_new(path)?, Compression::fast());
    let mut builder = Builder::new(encoder);
    let vcs = serde_json::to_vec(&json!({"git":{"sha1":HEAD},"path_in_vcs":PACKAGE}))?;
    for (name, bytes) in entries.iter().copied().chain([
        (".cargo_vcs_info.json", vcs.as_slice()),
        ("Cargo.toml", b"[package]"),
        ("Cargo.lock", b"version = 4"),
    ]) {
        let mut header = Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, format!("{STEM}/{name}"), bytes)?;
    }
    if let Some((name, kind)) = unusual {
        let mut header = Header::new_gnu();
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(0);
        header.set_cksum();
        builder.append(&header, &[][..])?;
    }
    builder.into_inner()?.finish()?.sync_all()?;
    Ok(())
}

/// R045. A clean marker cannot replace the original, byte-identical source closure.
#[test]
fn published_vcs_identity_does_not_excuse_missing_or_replaced_sources() -> AnyhowResult<()> {
    let entries = [
        ("Cargo.toml.orig", b"[package]".as_slice()),
        ("src/lib.rs", b"pub fn original() {}"),
        ("boot-contract", b"boot\n"),
        (HEADER, b"/* fixture */"),
    ];
    let mut expected = entries
        .iter()
        .map(|(k, v)| (k.to_string(), hex::encode(Sha256::digest(v))))
        .collect::<BTreeMap<_, _>>();
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("original.crate");
    package(&path, &entries, None)?;
    let mut contents = Contents::read(&path, STEM)?;
    contents.verify_sources(PACKAGE, HEAD, &expected)?;
    assert!(contents
        .verify_sources(PACKAGE, &"b".repeat(40), &expected)
        .is_err());
    contents.vcs.git.dirty = true;
    assert!(contents.verify_sources(PACKAGE, HEAD, &expected).is_err());
    assert!(Origin::Committed
        .check(&contents, PACKAGE, HEAD, &expected)
        .is_err());
    let changes = BTreeSet::from([PACKAGE]);
    let origin = Origin::Working(&changes);
    origin.check(&contents, PACKAGE, HEAD, &expected)?;
    let mut substituted = expected.clone();
    substituted.insert("src/lib.rs".to_owned(), "b".repeat(64));
    assert!(origin
        .check(&contents, PACKAGE, HEAD, &substituted)
        .is_err());
    assert!(origin
        .check(&contents, PACKAGE, &"a2".repeat(20), &expected)
        .is_err());
    contents.vcs.git.dirty = false;
    assert!(origin.check(&contents, PACKAGE, HEAD, &expected).is_err());
    expected.insert("src/removed.rs".to_owned(), "f".repeat(64));
    assert!(contents
        .verify_sources(PACKAGE, HEAD, &expected)
        .unwrap_err()
        .to_string()
        .contains("Missing packaged source"));
    expected.remove("src/removed.rs");
    contents
        .files
        .insert("src/removed.rs".into(), "e".repeat(64));
    assert!(contents
        .verify_sources(PACKAGE, HEAD, &expected)
        .unwrap_err()
        .to_string()
        .contains("removed.rs"));
    contents.files.remove("src/removed.rs");
    contents.verify_sources(PACKAGE, HEAD, &expected)?;
    let mut replaced = entries;
    replaced[1].1 = b"pub fn different() {}";
    let changed = dir.path().join("changed.crate");
    package(&changed, &replaced, None)?;
    let error = Contents::read(&changed, STEM)?
        .verify_sources(PACKAGE, HEAD, &expected)
        .unwrap_err();
    assert!(
        error.to_string().contains("ng-gateway-sdk/src/lib.rs"),
        "{error}"
    );
    contents.files.remove(HEADER);
    assert!(contents
        .verify_sources(PACKAGE, HEAD, &expected)
        .unwrap_err()
        .to_string()
        .contains(HEADER));
    Ok(())
}

#[test]
fn repeated_or_escaping_members_and_trailing_streams_fail_before_extraction() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    for (index, (file, kind)) in [
        ("ng-gateway-sdk-0.5.0/src/lib.rs", EntryType::Regular),
        ("ng-gateway-sdk-0.5.0/src/Lib.rs", EntryType::Regular),
        ("ng-gateway-sdk-0.5.0/../escape", EntryType::Regular),
        ("/absolute/name", EntryType::Regular),
        ("ng-gateway-sdk-0.2.0/Cargo.toml", EntryType::Regular),
        ("ng-gateway-sdk-0.5.0/./file", EntryType::Regular),
        ("ng-gateway-sdk-0.5.0/external", EntryType::Symlink),
        ("ng-gateway-sdk-0.5.0/external", EntryType::Link),
        ("ng-gateway-sdk-0.5.0/external", EntryType::Fifo),
        ("ng-gateway-sdk-0.5.0/external", EntryType::GNUSparse),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(format!("{index}.crate"));
        package(&path, &[("src/lib.rs", b"body")], Some((file, kind)))?;
        assert!(Contents::read(&path, STEM).is_err(), "{file} {kind:?}");
    }
    let path = dir.path().join("trailing.crate");
    package(&path, &[], None)?;
    File::options()
        .append(true)
        .open(&path)?
        .write_all(b"trailing bytes")?;
    assert!(Contents::read(&path, STEM).is_err());
    Ok(())
}

#[test]
fn normalized_dependencies_and_packaged_lock_are_independently_checked() -> AnyhowResult<()> {
    let package: Package = serde_json::from_value(
        json!({"name":"ng-gateway-models","id":"models","version":"0.5.0",
        "source":null,"manifest_path":"/models/Cargo.toml","dependencies":[{"name":"ng-gateway-error","req":"=0.5.0",
        "rename":"errors","kind":null,"features":[],"optional":false,"uses_default_features":true}]}),
    )?;
    let manifest = format!(
        r#"[package]
name="ng-gateway-models"
edition="2021"
version="0.5.0"
rust-version="{}"
build=false
publish=true
[lib]
name="ng_gateway_models"
path="src/lib.rs"
[dependencies.errors]
package="ng-gateway-error"
version="=0.5.0"
"#,
        env!("CARGO_PKG_RUST_VERSION")
    );
    graph::normalized(&manifest, &package, "0.5.0")?;
    for corrupt in [
        manifest.replace("=0.5.0", "=0.2.0"),
        manifest.replace("errors", "other"),
        manifest.replace("dependencies.", "build-dependencies."),
        format!("{manifest}path='../elsewhere'\n"),
        format!("{manifest}default-features=false\n"),
        format!("{manifest}features=['forged']\n"),
    ] {
        assert!(graph::normalized(&corrupt, &package, "0.5.0").is_err());
    }
    let sha = "a".repeat(64);
    let checksums = BTreeMap::from([("ng-gateway-error".to_owned(), sha.clone())]);
    let lock = format!(
        r#"version = 4
[[package]]
name="ng-gateway-models"
version="0.5.0"
[[package]]
name="ng-gateway-error"
version="0.5.0"
source="registry+https://github.com/rust-lang/crates.io-index"
checksum="{sha}"
"#
    );
    graph::lock(&lock, &package.name, "0.5.0", &checksums)?;
    for corrupt in [
        lock.replace("0.5.0", "0.4.0"),
        lock.replace(&sha, &"b".repeat(64)),
        lock.replace("registry+", "git+"),
        lock.replace("ng-gateway-error", "extra"),
        format!("{lock}[[package]]\nname='ng-gateway-error'\nversion='0.5.0'\n"),
    ] {
        assert!(graph::lock(&corrupt, &package.name, "0.5.0", &checksums).is_err());
    }
    Ok(())
}
