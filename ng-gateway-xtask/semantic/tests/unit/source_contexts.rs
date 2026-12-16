//! Exercise analyzer admission before loading a Cargo graph, and distinguish
//! multiple active views of a single source file without relying on path order.
use super::{ModuleContext, Request};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::json;
use std::{collections::BTreeMap, path::Path};

#[test]
fn distinct_cfg_and_module_owners_survive_but_identical_views_do_not() -> AnyhowResult<()> {
    let context = |module: &str, feature: &str| ModuleContext {
        crate_root: "consumer/src/lib.rs".into(),
        edition: "2021".into(),
        segments: vec![module.into()],
        cfg_flags: vec!["foundation_generated".into()],
        cfg_values: BTreeMap::from([("feature".into(), vec![feature.into()])]),
    };
    let active = ModuleContext::ordered(vec![
        context("right", "base"),
        context("left", "extra"),
        context("left", "base"),
    ])?;
    let keys = active
        .iter()
        .map(|row| (&row.segments[0], &row.cfg_values["feature"][0]))
        .map(|(name, cfg)| (name.as_str(), cfg.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        keys,
        [("left", "base"), ("left", "extra"), ("right", "base")]
    );
    let collision = ModuleContext::ordered(vec![
        context("left", "base"),
        context("right", "base"),
        context("left", "base"),
    ])
    .err()
    .context("The same Cargo context cannot satisfy two requests")?;
    assert!(collision
        .to_string()
        .contains("cannot distinguish two Cargo contexts"));
    Ok(())
}

#[test]
fn canonical_source_aliases_and_unscoped_subprojects_fail_before_cargo() -> AnyhowResult<()> {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
    let modules = |file: &str| json!({"file":file,"queries":[{"kind":"crate_modules"}]});
    for (additional, files, reason) in [
        (
            json!([]),
            json!([modules("src/main.rs"), modules("src/../src/main.rs")]),
            "requested more than once",
        ),
        (
            json!(["src"]),
            json!([modules("src/main.rs")]),
            "at least one use-site query",
        ),
        (
            json!(["src", "src/."]),
            json!([modules("src/main.rs")]),
            "repeated or outside",
        ),
        (
            json!([]),
            json!([{"file":"src/main.rs","queries":[]}]),
            "at least one query",
        ),
    ] {
        let request: Request = serde_json::from_value(
            json!({"workspace":workspace,"additional_workspaces":additional,"files":files}),
        )?;
        let refusal = request
            .inspect()
            .err()
            .context("Ambiguous Cargo context was admitted")?;
        assert!(
            refusal.to_string().contains(reason),
            "unexpected rejection: {refusal:#}"
        );
    }
    Ok(())
}
