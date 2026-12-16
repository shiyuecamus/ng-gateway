//! An unrelated HIR success must not satisfy an installation consumer.
use super::checked_paths;
use anyhow::{Context, Result as AnyhowResult};
use serde_json::json;
use std::path::Path;

#[test]
fn staged_evidence_binds_cargo_roots_and_both_compilation_modes() -> AnyhowResult<()> {
    let root = Path::new("/staged/budget");
    let file = root.join("src/lib.rs");
    let result = json!({"kind":"crate_rust_use_sites","crates":[{"crate_root":file,"cfg_flags":["test"],
        "modules":[{"segments":[],"file":file,"inspected_paths":12,"findings":[]}]}]});
    let report = json!({"target":null,"no_default_features":false,"features":[],"all_targets":true,"test_cfg":true,
        "files":[{"file":"src/lib.rs","results":[result]}]});
    assert_eq!(checked_paths(&report, root, true)?, 12);
    assert!(checked_paths(&report, root, false).is_err());
    for (path, value) in [
        ("/test_cfg", json!(false)),
        ("/all_targets", json!(false)),
        ("/features", json!(["alternate"])),
        ("/files/0/results/0/crates/0/cfg_flags", json!([])),
        (
            "/files/0/results/0/crates/0/crate_root",
            json!("/other/src/lib.rs"),
        ),
        (
            "/files/0/results/0/crates/0/modules/0/file",
            json!("/other/src/lib.rs"),
        ),
        (
            "/files/0/results/0/crates/0/modules/0/inspected_paths",
            json!(0),
        ),
        (
            "/files/0/results/0/crates/0/modules/0/findings",
            json!([{"rule":"RS004"}]),
        ),
    ] {
        let mut changed = report.clone();
        *changed.pointer_mut(path).context("Missing test field")? = value;
        assert!(
            checked_paths(&changed, root, true).is_err(),
            "Accepted {path}"
        );
    }
    Ok(())
}
