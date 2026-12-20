//! Deployment checks may only run a production binary and its exact integration target.
use super::{executables, verify, COMPOSE, TESTS};
use crate::{verify::abi::digest, workspace_root};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{fs, path::Path};

/// R018. Selection, independent replay and both wrong host sets from the original table.
#[test]
fn configuration_checks_use_the_current_production_binary_and_test_profile() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let target = base.join("target");
    let deps = target.join("release/deps");
    let products = base.join("artifacts");
    fs::create_dir_all(&deps)?;
    fs::create_dir_all(products.join("release"))?;
    let host = products.join("release/ng-gateway-bin");
    let test = deps.join("ng-gateway-bin-unit");
    let check = deps.join("config_check");
    let duplicate = products.join("release/ng-gateway-bin-duplicate");
    for path in [&host, &test, &check, &duplicate] {
        fs::write(path, b"tool")?;
    }
    let package = workspace_root()?.join("ng-gateway-bin");
    let id = format!("path+file://{}#0.0.0-boot", package.display());
    let artifact = |path: &Path, name: &str, kind: &str, is_test: bool| {
        json!({"reason":"compiler-artifact","package_id":id,
        "manifest_path":package.join("Cargo.toml"),"target":{"name":name,"kind":[kind]},"profile":{"test":is_test},"executable":path})
    };
    let events = vec![
        artifact(&test, "ng-gateway-bin", "bin", true),
        artifact(&host, "ng-gateway-bin", "bin", false),
        artifact(&check, "config_check", "test", true),
    ];
    let log = base.join("config-tests.stdout");
    let mut inventory = TESTS;
    inventory.sort();
    let mut text = inventory
        .iter()
        .map(|name| format!("test {name} ... ok\n"))
        .collect::<String>();
    text.push_str("test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured\n");
    fs::write(&log, text)?;
    let mut facts = json!({"package_id":id,"target":target,"products":products,"events":events,"log":log,
        "report":{"test_executable":check,"tests":inventory,"compose":COMPOSE.map(|file|json!({"file":file})),
            "helm":[{"runtime_overrides":false},{"runtime_overrides":true}],"executables_sha256":{}}});
    for file in [&host, &check] {
        facts["report"]["executables_sha256"][file.to_str().context("Invalid file")?] =
            json!(digest(file)?);
    }
    assert_eq!(
        executables(&facts)?,
        json!({"ng-gateway-bin":host,"config_check":check})
    );
    verify(&facts)?;
    facts["report"]["test_executable"] = json!(host);
    assert!(verify(&facts).is_err());
    facts["report"]["test_executable"] = json!(check);
    let mut more = events.clone();
    more.push(artifact(&duplicate, "ng-gateway-bin", "bin", false));
    for invalid in [vec![events[0].clone(), events[2].clone()], more] {
        facts["events"] = Value::Array(invalid);
        for failure in [executables(&facts), verify(&facts)] {
            assert!(failure.unwrap_err().to_string().contains("ng-gateway-bin"));
        }
    }
    facts["events"] = json!(events);
    facts["events"][1]["package_id"] = json!("wrong-source");
    facts["package_id"] = json!(id);
    assert!(executables(&facts).is_err());
    temp.close()?;
    Ok(())
}
