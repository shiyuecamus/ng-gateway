//! Preserve all independent selector and compiler ownership rejections.
use super::{Queries, REGISTRY};
use crate::{
    architecture::authored::native_review,
    verify::{
        cases::{self, Suite},
        discovery,
        release::inputs::REQUIRED,
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, path::Path};

/// R009. A multibyte comment and same-named invocation must leave only the intended owner.
#[test]
fn syntax_selection_survives_utf8_shifts_and_refuses_ambiguous_owners() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let file = root.join("lib.rs");
    let registry = root.join("scopes.toml");
    fs::write(
        &registry,
        r#"[scopes.macros]
sources=[]
[[scopes.macros.targets]]
file="lib.rs"
checks=[{kind="expand_macro",symbol="impl_downcast",owner="driver"}]
"#,
    )?;
    let prefix =
        "// 位移 impl_downcast!(sync Driver);\nimpl_downcast!(sync Other);\nfn driver() { ";
    let call = "impl_downcast!(sync Driver);";
    fs::write(&file, format!("{prefix}{call}}}"))?;
    let result = discovery::registered(&root, &registry)?;
    assert_eq!(
        result["scopes"]["macros"]["files"][0]["queries"],
        json!([{"kind":"expand_macro",
        "span":{"start":prefix.len(),"end":prefix.len()+13}}])
    );
    for copies in [0, 2] {
        fs::write(&file, format!("{prefix}{}}}", call.repeat(copies)))?;
        let error = discovery::registered(&root, &registry).expect_err("ambiguous syntax");
        assert!(format!("{error:#}").contains("Missing or ambiguous"));
    }
    dir.close()?;
    Ok(())
}

/// R010. Every reviewed branch of the real CJ/T 188 record must retain its compiled owner.
#[test]
fn every_selected_call_checks_the_exact_span_and_crate_root() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let inventory = discovery::registered(&root, &root.join(REGISTRY))?;
    let plan = Queries::select(&root, inventory)?;
    let path = Path::new("ng-gateway-protocols/cjt188/src/record.rs");
    let mut output = BTreeMap::new();
    let mut count = 0;
    let mut last = None;
    for ((name, index), call) in &plan.callees {
        let row = output
            .entry(name.as_path())
            .or_insert_with(|| vec![Value::Null; plan.queries[name].len()]);
        let query = &plan.queries[name][*index];
        let mut actual = json!({"span":query["span"],"kind":"resolved_call",
            "callee":{"kind":"function","crate_root":call.crate_root,"definition":call.definition}});
        if query["kind"] == "resolve_method" {
            let (owner, symbol) = call
                .definition
                .rsplit_once("::")
                .context("Missing method owner")?;
            actual = json!({"span":query["span"],"kind":"resolved_method",
                "crate_root":call.crate_root,"definition":owner,"name":symbol});
        }
        row[*index] = actual;
        if name == path {
            count += 1;
            last = Some(*index);
        }
    }
    ensure!(count > 2, "Lost repeated target cases");
    let last = last.context("No active record calls")?;
    let verify = |rows: &BTreeMap<&Path, Vec<Value>>| {
        plan.verify(
            &root,
            &rows
                .iter()
                .map(|(name, values)| (*name, values.as_slice()))
                .collect(),
        )
    };
    verify(&output)?;
    for (pointer, value) in [
        ("/callee/crate_root", json!("shadow/src/lib.rs")),
        ("/span/start", json!(0)),
        ("/callee/kind", json!("closure")),
    ] {
        let mut changed = output.clone();
        *changed.get_mut(path).context("Missing target")?[last]
            .pointer_mut(pointer)
            .context("Missing fact")? = value;
        let error = verify(&changed).expect_err("shadowed definition");
        assert!(format!("{error:#}").contains("record.rs:"), "{error:#}");
    }
    Ok(())
}

/// R090. Derive every obligation from portable sources, without a planning document.
#[test]
fn deliverable_inputs_cover_the_full_static_and_native_registries() -> AnyhowResult<()> {
    let root = workspace_root()?;
    for &name in REQUIRED {
        let path = root.join(name);
        ensure!(
            path.is_file()
                && path.canonicalize()? == path
                && !name.starts_with(".hermes/")
                && !name.ends_with(".md"),
            "Undeliverable release owner {name}"
        );
    }
    for (suite, expected) in [
        (
            Suite::Foundation,
            55 + crate::architecture::resource_policy::mailbox_cases(&root)?.len(),
        ),
        (Suite::Lifecycle, 68),
        (Suite::Collection, 57),
        (Suite::Delivery, 52),
        (Suite::Contracts, cases::REQUIRED_CONTRACTS),
        (Suite::Schema, 9),
    ] {
        assert_eq!(cases::checked(suite)?.len(), expected);
    }
    let plan = Queries::select(&root, discovery::registered(&root, &root.join(REGISTRY))?)?;
    assert_eq!(plan.scopes.len(), 57);
    assert!(!plan
        .queries
        .contains_key(Path::new("ng-gateway-sdk/src/measurement.rs")));
    assert!(plan.queries.values().map(Vec::len).sum::<usize>() >= 617);
    assert!(plan.callees.len() >= 34);
    let name = Path::new("ng-gateway-protocols/cjt188/src/record.rs");
    let contents = fs::read_to_string(root.join(name))?;
    for method in ["quantity", "money"] {
        let mut actual = Vec::new();
        for (i, query) in plan.queries[name].iter().enumerate() {
            if query["kind"] == "resolve_call" {
                let start = usize::try_from(
                    query["span"]["start"]
                        .as_u64()
                        .context("Missing syntax start")?,
                )?;
                if contents[start..].starts_with(&format!("Field::{method}(")) {
                    actual.push(i);
                }
            }
        }
        let matched = plan
            .callees
            .iter()
            .filter_map(|((file, i), target)| {
                (file == name && target.definition == format!("record::Field::{method}"))
                    .then_some(*i)
            })
            .collect::<Vec<_>>();
        assert!(!actual.is_empty());
        assert_eq!(actual, matched);
    }
    assert_eq!(native_review::declarations(&root)?.len(), 112);
    Ok(())
}
