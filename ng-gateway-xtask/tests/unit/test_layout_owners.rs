//! The isolated allocation macro cannot be covered by an ordinary product crate.
use super::{select_macros, REGISTRY};
use crate::{verify::discovery, workspace_root};
use anyhow::Result as AnyhowResult;
use serde_json::json;
use std::{collections::BTreeMap, path::PathBuf};

/// R011. Missing, overlapping and different Cargo owners must all be rejected.
#[test]
fn allocation_observer_has_one_real_sdk_test_consumer() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let default = discovery::registered(&root, &root.join(REGISTRY))?;
    let source = "ng-gateway-sdk/src/measurement.rs";
    let owner = "ng-gateway-sdk/src/lib.rs";
    let inputs = json!({(source):"included"});
    let mut roots = BTreeMap::new();
    let error = select_macros(&root, &default, &inputs, &roots).expect_err("missing test unit");
    assert!(error
        .to_string()
        .contains("Missing or ambiguous Cargo test owner"));
    roots.insert(PathBuf::from(owner), Some(root.join("ng-gateway-sdk")));
    let (inventory, sites) = select_macros(&root, &default, &inputs, &roots)?;
    assert_eq!(
        sites,
        BTreeMap::from([(PathBuf::from(source), PathBuf::from(owner))])
    );
    let file = &inventory["scopes"]["layout-in-tests"]["files"][0];
    assert_eq!(file["file"], source);
    assert_eq!(file["queries"][0]["kind"], "module_contexts");
    assert_eq!(file["queries"][1]["kind"], "expand_macro");
    assert!(file["queries"][2].is_null());
    roots.insert(PathBuf::from("other.rs"), Some(root.join("ng-gateway-sdk")));
    assert!(select_macros(&root, &default, &inputs, &roots).is_err());
    roots.remove(&PathBuf::from(owner));
    assert!(select_macros(&root, &default, &inputs, &roots).is_err());
    Ok(())
}
