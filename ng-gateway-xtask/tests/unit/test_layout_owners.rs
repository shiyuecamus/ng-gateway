//! The isolated allocation macro cannot be covered by an ordinary product crate.
use super::{select_macros, NATIVE_ROOT, OBSERVER, REGISTRY};
use crate::{
    architecture::semantic_queries::{Queries, TOOL},
    verify::{abi::digest, discovery},
    workspace_root,
};
use anyhow::Result as AnyhowResult;
use serde_json::json;
use std::{collections::BTreeMap, path::PathBuf};

#[test]
fn layout_requests_only_open_workspaces_with_actual_queries() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let mut inputs = json!({});
    let tool_entry = "ng-gateway-xtask/semantic/src/main.rs";
    for name in [
        OBSERVER,
        NATIVE_ROOT,
        "Cargo.lock",
        "rust-toolchain.toml",
        tool_entry,
    ] {
        inputs[name] = json!(digest(&root.join(name))?);
    }
    for (file, query, expected) in [
        (OBSERVER, "module_contexts", json!([])),
        (tool_entry, "crate_rust_use_sites", json!([TOOL])),
    ] {
        let inventory = json!({"scopes":{"layout":{
            "sources":[NATIVE_ROOT, tool_entry],
            "files":[{"file":file,"queries":[{"kind":query}]}]
        }}});
        let plan = Queries::select(&root, inventory)?;
        let request = plan.request(&root, &inputs, json!({}))?;
        assert_eq!(request["additional_workspaces"], expected);
        assert_eq!(request["files"][0]["file"], file);
    }
    Ok(())
}

/// R011. Missing, overlapping and different Cargo owners must all be rejected.
#[test]
fn allocation_observer_has_one_real_sdk_test_consumer() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let default = discovery::registered(&root, &root.join(REGISTRY))?;
    let source = "ng-gateway-sdk/src/measurement.rs";
    let owner = "ng-gateway-sdk/src/lib.rs";
    let inputs = json!({(source):"included", (OBSERVER):"included"});
    let mut roots = BTreeMap::new();
    let error = select_macros(&root, &default, &inputs, &roots).expect_err("missing test unit");
    assert!(error
        .to_string()
        .contains("Missing or ambiguous Cargo test owner"));
    roots.insert(PathBuf::from(owner), Some(root.join("ng-gateway-sdk")));
    let native = PathBuf::from(NATIVE_ROOT);
    let package = root.join("ng-gateway-native");
    roots.insert(native.clone(), Some(package.clone()));
    let selected = select_macros(&root, &default, &inputs, &roots)?;
    let sites = selected.test_units;
    let inventory = selected.tests;
    assert_eq!(
        sites,
        BTreeMap::from([(PathBuf::from(source), PathBuf::from(owner))])
    );
    let file = &inventory["scopes"]["layout-in-tests"]["files"][0];
    assert_eq!(file["file"], source);
    assert_eq!(file["queries"][0]["kind"], "module_contexts");
    assert_eq!(file["queries"][1]["kind"], "expand_macro");
    assert!(file["queries"][2].is_null());
    let measured = &selected.measurement["scopes"]["layout-in-measurement"]["files"];
    assert_eq!(measured[0]["file"], OBSERVER);
    assert_eq!(measured[0]["queries"][0]["kind"], "module_contexts");
    assert_eq!(measured[0]["queries"][1]["kind"], "expand_macro");
    assert!(measured[1].is_null());
    assert!(select_macros(&root, &default, &json!({(source):"included"}), &roots).is_err());
    roots.remove(&native);
    roots.insert(PathBuf::from("different.rs"), Some(package.clone()));
    let wrong = select_macros(&root, &default, &inputs, &roots).expect_err("wrong library");
    assert!(wrong.to_string().contains("Wrong native observation owner"));
    roots.remove(&PathBuf::from("different.rs"));
    roots.insert(native, Some(package));
    roots.insert(PathBuf::from("other.rs"), Some(root.join("ng-gateway-sdk")));
    assert!(select_macros(&root, &default, &inputs, &roots).is_err());
    roots.remove(&PathBuf::from(owner));
    assert!(select_macros(&root, &default, &inputs, &roots).is_err());
    Ok(())
}
