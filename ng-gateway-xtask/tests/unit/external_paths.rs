//! Failed compilation is meaningful only for the exact approved source and diagnostic set.
use super::{checked_diagnostics, Libraries, SURFACES};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs, path::Path};

/// Exercise two Cargo contexts for the SDK, including the legal case of
/// identical bytes in two independently selected artifacts.
pub(in crate::verify) fn consumer_records(events: &str) -> (Value, Value) {
    let mut libraries = json!({});
    let mut cases = Vec::new();
    for api in &SURFACES {
        let hash = hex::encode(Sha256::digest(api.name.as_bytes()));
        let contexts = if api.name == "ng_gateway_sdk" { 2 } else { 1 };
        for ordinal in 0..contexts {
            let file = format!("lib{}-{ordinal:016x}.rlib", api.name);
            libraries[api.name][&file] = json!(hash);
            for probe in api.probes() {
                cases.push(json!({
                    "path":probe.path, "library":file, "library_sha256":hash,
                    "source_sha256":hex::encode(Sha256::digest(probe.code.as_bytes())),
                    "exit_code":if probe.errors.is_empty() {0} else {1},
                    "diagnostics":probe.errors,
                }));
            }
        }
    }
    (
        libraries,
        json!({"cargo_events_sha256":events, "cases":cases}),
    )
}

#[test]
fn independent_library_probes_preserve_every_retired_member_and_positive_control(
) -> AnyhowResult<()> {
    let mut paths = BTreeSet::new();
    let mut positive = 0;
    for api in &SURFACES {
        let mut control = 0;
        for item in api.probes() {
            syn::parse_file(&item.code)?;
            assert!(paths.insert(item.path));
            control += usize::from(item.errors.is_empty());
        }
        assert_eq!(control, 1);
        positive += control;
    }
    assert_eq!((positive, paths.len()), (8, 60));
    for path in [
        "ng_gateway_repository::driver::DriverRepository::delete",
        "ng_gateway_domain::error::auth::AuthError::Storage::sql_err",
        "ng_gateway_core::northward::manager::NGNorthwardManager::create_and_start_app",
    ] {
        assert!(paths.contains(path));
    }
    Ok(())
}

#[test]
fn topology_repositories_must_be_absent_even_inside_private_modules() -> AnyhowResult<()> {
    let events = "a".repeat(64);
    let (selected, record) = consumer_records(&events);
    let libraries: Libraries = serde_json::from_value(selected)?;
    libraries.check_consumers(&events, &record)?;
    for path in [
        "ng_gateway_repository::channel::ChannelRepository",
        "ng_gateway_repository::device::DeviceRepository",
        "ng_gateway_repository::point::PointRepository",
    ] {
        for incomplete in [json!(["E0603"]), json!(["E0432"])] {
            let mut changed = record.clone();
            let case = changed["cases"]
                .as_array_mut()
                .context("No external probes")?
                .iter_mut()
                .find(|entry| entry["path"] == path)
                .context("Missing private topology probe")?;
            assert_eq!(case["diagnostics"], json!(["E0432", "E0603"]));
            case["diagnostics"] = incomplete;
            assert!(libraries.check_consumers(&events, &changed).is_err());
        }
    }
    Ok(())
}

#[test]
fn dependency_failures_never_satisfy_a_retired_path() -> AnyhowResult<()> {
    let tmp = tempfile::tempdir()?;
    let source = tmp.path().join("consumer.rs");
    let log = tmp.path().join("raw.stderr");
    let program = "pub use retired::Original;";
    fs::write(&source, program)?;
    let row = |file: &Path, code: &str, primary: bool| {
        json!({"code":{"code":code},"level":"error","message":"unavailable",
        "spans":[{"file_name":file,"is_primary":primary,"byte_start":8,"byte_end":15,"line_start":1,"text":[{"text":program}]}]})
    };
    let missing = row(&source, "E0432", true);
    let private = row(&source, "E0603", true);
    let expected = ["E0432", "E0603"];
    fs::write(&log, format!("{private}\n{missing}\n"))?;
    checked_diagnostics(&source, &log, &expected)?;
    fs::write(&log, format!("{private}\n{missing}\n{missing}\n"))?;
    assert!(checked_diagnostics(&source, &log, &expected).is_err());
    for other in [
        row(&source, "E0463", true),
        row(&source, "E0603", false),
        row(&tmp.path().join("other.rs"), "E0603", true),
        missing.clone(),
    ] {
        fs::write(&log, format!("{missing}\n{other}\n"))?;
        assert!(checked_diagnostics(&source, &log, &expected).is_err());
    }
    tmp.close()?;
    Ok(())
}
