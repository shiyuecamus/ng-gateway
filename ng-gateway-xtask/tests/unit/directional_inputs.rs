//! Bind the actual Rust roots and their UI import programs.
use super::{contracts, inputs};
use crate::{
    verify::cases::{COMMISSIONING_CASES, RETIRED_CONTRACTS},
    workspace_root,
};
use anyhow::{Context, Result as AnyhowResult};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::Path};

/// The 24 new and two retired producers each own a consumer and two declarations.
fn ownership(id: &str) -> AnyhowResult<[String; 3]> {
    let name = id
        .strip_suffix("-directional-roots")
        .context("Missing wire role")?;
    Ok([
        format!("ng-gateway-ui/apps/web-antd/tests/types/{name}.ts"),
        format!("ng-gateway-ui/apps/web-antd/src/api/generated/{name}-request.d.ts"),
        format!("ng-gateway-ui/apps/web-antd/src/api/generated/{name}-view.d.ts"),
    ])
}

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
    let mut original = files
        .keys()
        .map(|file| {
            file.to_str()
                .map(str::to_owned)
                .context("Invalid input path")
        })
        .collect::<AnyhowResult<BTreeSet<_>>>()?;
    // The namespace producer now owns a module directory. Require the new
    // path exactly once and project it back to the frozen input inventory.
    assert!(original.remove("ng-gateway-sdk/src/engineering/namespaces/mod.rs"));
    assert!(original.insert("ng-gateway-sdk/src/engineering/namespaces.rs".to_owned()));
    for file in [
        "ng-gateway-contracts/src/management/commissioning/mod.rs",
        "ng-gateway-contracts/src/management/commissioning/wire.rs",
    ] {
        assert!(original.remove(file), "Missing new producer {file}");
    }
    for id in COMMISSIONING_CASES {
        for file in ownership(id)? {
            assert!(
                original.remove(&file),
                "Missing consumer or declaration {file}"
            );
        }
    }
    for (id, _) in RETIRED_CONTRACTS {
        for file in ownership(id)? {
            assert!(
                original.insert(file),
                "Retired consumer is still registered"
            );
        }
    }
    assert_eq!(original.len(), EXISTING_INPUTS + formatter.len());
    // Independently enumerated from the old main and UI trees, including formatter inputs.
    let inventory = original
        .into_iter()
        .map(|name| format!("{name}\n"))
        .collect::<String>();
    assert_eq!(
        hex::encode(Sha256::digest(inventory)),
        "2291980b3d81c2845366d90402ffe4e9bff7cc8186d81d0ae0b5d014b28383fc"
    );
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
