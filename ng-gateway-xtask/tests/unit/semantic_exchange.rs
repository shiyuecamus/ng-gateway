//! The analyzer's wire format is positional. Counts alone cannot establish ownership.
use super::verify_exchange;
use anyhow::{Context, Result as AnyhowResult};
use serde_json::json;

#[test]
fn source_query_order_and_binding_identity_are_obligations() -> AnyhowResult<()> {
    let request = json!({"files":[{"file":"consumer.rs","queries":[
        {"kind":"resolve_path","span":{"start":1,"end":7}},
        {"kind":"resolve_path","span":{"start":12,"end":18}},
        {"kind":"resolve_type","span":{"start":21,"end":25}}
    ]},{"file":"binding.rs","queries":[
        {"kind":"resolve_module_binding","name":"First","expect":"absent"},
        {"kind":"resolve_module_binding","name":"Second","expect":"absent"}
    ]}]});
    let answer = json!({"target":null,"features":[],"test_cfg":false,"no_default_features":false,"all_targets":false,"files":[{"file":"consumer.rs","results":[
        {"kind":"resolved_path","span":{"start":1,"end":7}},
        {"kind":"resolved_path","span":{"start":12,"end":18}},
        {"kind":"resolved_type","span":{"start":21,"end":25}}
    ]},{"file":"binding.rs","results":[
        {"kind":"module_binding_absent","name":"First"},
        {"kind":"module_binding_absent","name":"Second"}
    ]}]});
    verify_exchange(&request, &answer)?;
    let mut accepted = Vec::new();
    for case in [
        "target absent",
        "cross target",
        "test scope",
        "features",
        "extra key",
        "count",
        "same kind",
        "other kind",
        "wrong span",
        "wrong binding",
        "wrong file",
        "same name different role",
    ] {
        let mut changed = answer.clone();
        let rows = changed["files"][0]["results"]
            .as_array_mut()
            .context("Missing fixture")?;
        match case {
            "target absent" => {
                changed
                    .as_object_mut()
                    .context("Not report")?
                    .remove("target");
            }
            "cross target" => changed["target"] = json!("aarch64-unknown-linux-gnu"),
            "test scope" => changed["test_cfg"] = json!(true),
            "features" => changed["features"] = json!(["extra-module"]),
            "extra key" => changed["other"] = json!(true),
            "count" => {
                rows.pop();
            }
            "same kind" => rows.swap(0, 1),
            "other kind" => rows[0]["kind"] = json!("resolved_method"),
            "wrong span" => rows[1]["span"]["end"] = json!(19),
            "wrong binding" => changed["files"][1]["results"]
                .as_array_mut()
                .context("Missing fixture")?
                .swap(0, 1),
            "wrong file" => changed["files"]
                .as_array_mut()
                .context("Missing source")?
                .swap(0, 1),
            "same name different role" => {
                changed["files"][1]["results"][0]["kind"] = json!("module_bindings")
            }
            _ => anyhow::bail!("Unknown test"),
        }
        if verify_exchange(&request, &changed).is_ok() {
            accepted.push(case);
        }
    }
    assert!(
        accepted.is_empty(),
        "misattributed HIR answers: {accepted:?}"
    );
    Ok(())
}
