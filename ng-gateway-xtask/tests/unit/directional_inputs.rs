//! Bind the actual Rust roots and their UI import programs.
use super::{contracts, inputs};
use crate::workspace_root;
use anyhow::{Context, Result as AnyhowResult};
use std::path::Path;

#[test]
fn current_directional_sources_and_import_programs_are_complete() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let mut rules = contracts::rules()?;
    let roots = &mut rules.roots;
    let files = inputs(&root, roots)?;
    // Preserve the original reviewed set and independently bind the actual formatter inputs.
    const EXISTING_INPUTS: usize = 254;
    let formatter = [
        "ng-gateway-ui/.npmrc",
        "ng-gateway-ui/apps/web-antd/tailwind.config.mjs",
        "ng-gateway-ui/internal/lint-configs/eslint-config/build.config.ts",
        "ng-gateway-ui/internal/tailwind-config/package.json",
        "ng-gateway-ui/internal/tailwind-config/build.config.ts",
        "ng-gateway-ui/internal/tailwind-config/src/index.ts",
        "ng-gateway-ui/internal/tailwind-config/src/module.d.ts",
        "ng-gateway-ui/internal/tailwind-config/src/plugins/entry.ts",
        "ng-gateway-ui/internal/tailwind-config/src/postcss.config.ts",
    ];
    for config in formatter {
        assert!(
            files.contains_key(Path::new(config)),
            "Unbound formatter input {config}"
        );
    }
    assert_eq!(files.len(), EXISTING_INPUTS + formatter.len());
    assert!(files.contains_key(Path::new(
        "ng-gateway-ui/apps/web-antd/tests/types/control-detail.ts"
    )));
    assert!(files.contains_key(Path::new(
        "ng-gateway-contracts/src/management/control/mod.rs"
    )));
    roots
        .get_mut("control-detail")
        .context("No control detail")?
        .prefix = "absent-consumer".to_owned();
    assert!(inputs(&root, roots).is_err());
    Ok(())
}

#[test]
fn an_existing_consumer_cannot_authorize_another_export_variable() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let mut rules = contracts::rules()?;
    let roots = &mut rules.roots;
    let other = roots["app-sub-create"].variable;
    roots
        .get_mut("app-sub-update")
        .context("Missing PATCH root")?
        .variable = other;
    assert!(
        inputs(&root, roots).is_err(),
        "an unrelated schema switch was accepted"
    );
    Ok(())
}
