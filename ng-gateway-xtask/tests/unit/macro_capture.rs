//! Check the actual authored selection independently of HIR's eventual answers.
use super::{augment, select};
use crate::workspace_root;
use anyhow::Result as AnyhowResult;
use serde_json::json;

#[test]
fn all_macro_files_and_exact_behavior_owners_are_registered() -> AnyhowResult<()> {
    let selection = select(&workspace_root()?)?;
    assert_eq!(selection.inputs.len(), 10);
    assert_eq!(selection.calls, 23);
    assert_eq!(selection.required.len(), 22);
    Ok(())
}

#[test]
fn a_procedural_owner_must_contain_the_original_call() -> AnyhowResult<()> {
    let mut request = json!({"features":["role"],"target":null,"no_default_features":false,"all_targets":true,"test_cfg":true,
        "files":[{"file":"src/lib.rs","queries":[{"kind":"module_contexts"},{"kind":"expand_macro","span":{"start":10,"end":19},"native_blocks":true}]}]});
    let mut report = request.clone();
    report["files"][0] = json!({"file":"src/lib.rs","results":[{"kind":"module_contexts"},
        {"kind":"expanded_macro","span":{"start":10,"end":19},"attribute_item":{"start":3,"end":25}}]});
    for (path, value) in [
        ("/test_cfg", json!(false)),
        ("/files/0/results/1/attribute_item/start", json!(11)),
        ("/files/0/results/1/attribute_item/end", json!(18)),
        ("/files/0/results/1/span/end", json!(18)),
        ("/files/0/file", json!("shadow.rs")),
    ] {
        let mut bad = report.clone();
        *bad.pointer_mut(path).expect("Registered input") = value;
        assert!(augment(&mut request.clone(), &bad).is_err(), "{path}");
    }
    augment(&mut request, &report)?;
    assert_eq!(
        request["files"][0]["queries"][2],
        json!({"kind":"expand_attribute","span":{"start":3,"end":25},"native_blocks":true})
    );
    Ok(())
}
