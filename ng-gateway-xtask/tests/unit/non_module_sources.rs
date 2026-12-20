//! External Rust source classification requires the original current consumer.
use super::{digest, identity, sources, Evidence, NonModuleState, IDENTITY, TEMPLATE};
use crate::{architecture::authored::native_review, workspace_root};
use anyhow::{Context, Result as AnyhowResult};
use std::{fs, path::Path};
use tempfile::TempDir;

/// A private checkout keeps the catalogue under its root even with an external Cargo target.
fn identity_checkout() -> AnyhowResult<TempDir> {
    let actual = workspace_root()?;
    let owner = tempfile::tempdir()?;
    for name in [TEMPLATE, IDENTITY, "Cargo.toml"] {
        let path = owner.path().join(name);
        fs::create_dir_all(path.parent().context("Missing parent")?)?;
        fs::copy(actual.join(name), path)?;
    }
    Ok(owner)
}

/// R101. Merely including the right template cannot prove it was compiled or loaded.
#[test]
fn correct_and_changed_wiring_both_wait_for_live_materialization() -> AnyhowResult<()> {
    let owner = identity_checkout()?;
    let root = owner.path().canonicalize()?;
    let first = identity(
        &root,
        &Evidence::default(),
        &native_review::current_tests(&root, None)?,
    )?;
    assert!(matches!(first.state, NonModuleState::Deferred));
    let current = root.join(IDENTITY);
    let raw = fs::read_to_string(&current)?;
    let changed = raw.replacen(
        "include_str!(\"identity/native_plugin_identity.rs\")",
        "include_str!(\"other.rs\")",
        1,
    );
    assert_ne!(raw, changed);
    fs::write(&current, changed)?;
    let report = identity(
        &root,
        &Evidence::default(),
        &native_review::current_tests(&root, None)?,
    )?;
    assert_ne!(report.inputs_sha256, first.inputs_sha256);
    assert!(matches!(report.state, NonModuleState::Deferred));
    owner.close()?;
    Ok(())
}

/// R102. Neither a catalogue name nor an empty current batch proves the identity template.
#[test]
fn empty_catalogue_cannot_discharge_both_role_obligations() -> AnyhowResult<()> {
    let work = identity_checkout()?;
    let root = work.path().canonicalize()?;
    let file = root.join("native-tests.json");
    fs::write(&file, r#"{"schema_version":1,"cases":[]}"#)?;
    let evidence = Evidence {
        catalogue: Some(&file),
        ..Evidence::default()
    };
    assert!(matches!(
        identity(
            &root,
            &evidence,
            &native_review::current_tests(&root, None)?
        )?
        .state,
        NonModuleState::Deferred
    ));
    let Err(missing) = native_review::current_tests(&root, Some(&file)) else {
        anyhow::bail!("A catalogue without Cargo evidence was accepted");
    };
    assert!(format!("{missing:#}").contains("missing field `cargo_events`"));

    // A well-formed build completion cannot substitute for a native test witness.
    let events = root.join("cargo.jsonl");
    fs::write(
        &events,
        b"{\"reason\":\"build-finished\",\"success\":true}\n",
    )?;
    let empty = serde_json::json!({
        "schema_version":1,
        "cargo_events":{"path":"cargo.jsonl","sha256":digest(&events)?},
        "cases":[]
    });
    fs::write(&file, serde_json::to_vec(&empty)?)?;
    let Err(error) = native_review::current_tests(&root, Some(&file)) else {
        anyhow::bail!("An empty current native catalogue supplied test witnesses");
    };
    assert_eq!(error.to_string(), "Empty current native test catalogue");
    work.close()?;
    Ok(())
}

/// R103-R104. An old directory or a foreign build can never own a current compiler receipt.
#[test]
fn opcua_requires_current_contract_outputs_and_both_consumers() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let other = tempfile::tempdir()?;
    let dir = other.path().join("contracts");
    fs::create_dir(&dir)?;
    fs::write(
        other.path().join("build-receipt.json"),
        serde_json::to_vec(
            &serde_json::json!({"root":root,"profile":"release","target":root.join("target")}),
        )?,
    )?;
    for contracts in [None, Some(dir.as_path())] {
        let evidence = Evidence {
            contracts,
            ..Evidence::default()
        };
        let registered = sources(
            &root,
            &evidence,
            &native_review::current_tests(&root, None)?,
        )?;
        let rows = registered
            .iter()
            .filter(|entry| entry.package == "ng-driver-opcua")
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert!(matches!(row.state, NonModuleState::Deferred));
            assert_eq!(row.inputs_sha256.len(), 3);
            for name in [
                row.source.as_path(),
                Path::new("ng-gateway-xtask/src/verify/compiler.rs"),
                Path::new("ng-gateway-xtask/src/verify/contracts/mod.rs"),
            ] {
                assert!(row.inputs_sha256.contains_key(name));
            }
            assert!(row.detail.contains(if contracts.is_some() {
                "outside the current Release"
            } else {
                "Contracts compiler output"
            }));
        }
    }
    other.close()?;
    Ok(())
}
