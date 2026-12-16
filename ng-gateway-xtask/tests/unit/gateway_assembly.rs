//! Even physically equal paths cannot opt the current product into a historical feature.
use super::{Graph, Recipe, Role};
use crate::workspace_root;
use anyhow::Result as AnyhowResult;
use serde_json::Value;
use std::fs;

/// R003. Both aliases of the current product must be refused before a build directory is created.
#[test]
fn an_archive_feature_is_never_available_to_the_current_program() -> AnyhowResult<()> {
    let root = workspace_root()?.canonicalize()?;
    let dir = tempfile::tempdir()?;
    let other = dir.path().canonicalize()?;
    let manifest: Value = serde_json::from_slice(include_bytes!(
        "../../verification/performance/archive/ingress.json"
    ))?;
    let option = manifest["cargo_features"][0]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing frozen feature"))?;
    let output = other.join("work");
    for same in [&root, &root.join("ng-gateway-core/..")] {
        assert!(
            Recipe::select(&root, same, Role::Baseline, Some(option), Graph::Collector).is_err_and(
                |e| e
                    .to_string()
                    .contains("Current workload builds require ordinary Release")
            )
        );
        assert!(!output.try_exists()?);
    }
    let current = Recipe::select(&root, &root, Role::Candidate, None, Graph::Collector)?;
    assert!(!current.args.contains(&"--features"));
    assert!(current
        .args
        .windows(2)
        .any(|pair| pair == ["--profile", "measurement"]));
    let old = Recipe::select(
        &root,
        &other,
        Role::Baseline,
        Some(option),
        Graph::Collector,
    )?;
    assert!(old
        .args
        .windows(2)
        .any(|pair| pair == ["--features", option]));
    assert!(old.args.contains(&"--release"));
    assert!(!old.args.contains(&"--profile"));
    assert!(Recipe::select(
        &root,
        &root,
        Role::Candidate,
        Some(option),
        Graph::Collector
    )
    .is_err());
    assert!(Recipe::select(
        &root,
        &other,
        Role::Baseline,
        Some("unknown"),
        Graph::Collector
    )
    .is_err());
    assert!(Recipe::select(&root, &other, Role::Baseline, Some(option), Graph::Mapping).is_err());
    let manifest = fs::read_to_string(root.join("Cargo.toml"))?;
    super::profile(&manifest, Role::Candidate)?;
    for (original, new) in [
        ("inherits = \"release\"", "inherits = \"dev\""),
        ("opt-level = \"s\"", "opt-level = 2"),
        ("lto = true", "lto = false"),
    ] {
        let foreign = manifest.replace(original, new);
        assert_ne!(foreign, manifest);
        assert!(super::profile(&foreign, Role::Candidate).is_err());
    }
    Ok(())
}
