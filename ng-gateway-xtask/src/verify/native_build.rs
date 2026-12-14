//! Select the native builds from the same Cargo product graph that produced the host.
use super::evidence::valid_hash;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};
use toml_edit::{DocumentMut, Item};

fn sdk_identity(rows: &[Value], package: &str) -> AnyhowResult<String> {
    let scripts: Vec<_> = rows
        .iter()
        .filter(|row| row["reason"] == "build-script-executed" && row["package_id"] == package)
        .collect();
    let [script] = scripts.as_slice() else {
        anyhow::bail!("Expected exactly one SDK build script")
    };
    let vars = script["env"]
        .as_array()
        .context("Missing SDK build environment")?;
    let ids: Vec<_> = vars
        .iter()
        .filter(|pair| pair[0] == "NG_SDK_BUILD_ID")
        .collect();
    let [id] = ids.as_slice() else {
        anyhow::bail!("Missing or repeated SDK build identity")
    };
    ensure!(valid_hash(&id[1]), "Invalid SDK build identity");
    Ok(id[1].as_str().context("Missing SDK identity")?.to_owned())
}

pub(super) fn selection(root: &Path, facts: &Value) -> AnyhowResult<Value> {
    let rows = facts["products"]
        .as_array()
        .context("Missing Cargo products")?;
    let sdk = root.join("ng-gateway-sdk/Cargo.toml");
    // Cargo can compile distinct dependency units for test and product consumers.
    // Their output files must be distinct but every consumer must see the same SDK.
    let target = Path::new(
        facts["target"]
            .as_str()
            .context("Missing native build directory")?,
    );
    let deps = target.join("release/deps");
    let mut compiled = None;
    let mut libraries = BTreeSet::new();
    let mut packages = BTreeMap::new();
    let mut production = BTreeSet::new();
    let mut selected = Vec::new();
    for (index, event) in rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row["reason"] == "compiler-artifact")
    {
        let manifest = Path::new(
            event["manifest_path"]
                .as_str()
                .context("Missing artifact manifest")?,
        );
        let test = event["profile"]["test"]
            .as_bool()
            .context("Missing test profile flag")?;
        if !test && manifest == sdk && event["target"]["name"] == "ng_gateway_sdk" {
            let features: Vec<String> = serde_json::from_value(event["features"].clone())?;
            let mut features = features;
            features.sort();
            let package = event["package_id"]
                .as_str()
                .context("Missing SDK package id")?;
            let mut files = event["filenames"]
                .as_array()
                .context("Missing SDK outputs")?
                .iter()
                .filter_map(Value::as_str)
                .map(Path::new)
                .filter(|path| path.extension().is_some_and(|ext| ext == "rlib"));
            let file = files.next().context("Missing SDK rlib")?;
            ensure!(
                files.next().is_none()
                    && file.parent() == Some(deps.as_path())
                    && file.canonicalize()? == file
                    && file.is_file()
                    && libraries.insert(file)
                    && features.windows(2).all(|pair| pair[0] != pair[1]),
                "Duplicate or redirected SDK library or feature"
            );
            let unit = (package, features);
            ensure!(
                compiled.as_ref().is_none_or(|previous| previous == &unit),
                "Different production SDK package or features"
            );
            compiled = Some(unit);
        }
        let Ok(relative) = manifest.strip_prefix(root) else {
            continue;
        };
        if relative.components().count() != 3
            || !relative.ends_with("Cargo.toml")
            || !(relative.starts_with("ng-gateway-northward")
                || relative.starts_with("ng-gateway-southward"))
            || !event["target"]["crate_types"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == "cdylib"))
        {
            continue;
        }
        ensure!(
            manifest.canonicalize()? == manifest,
            "Redirected plugin manifest"
        );
        let metadata = fs::read_to_string(manifest)?.parse::<DocumentMut>()?;
        let name = metadata
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(Item::as_str)
            .context("Missing native package")?;
        packages.insert(manifest, name.to_owned());
        if !test {
            ensure!(
                production.insert(manifest),
                "Duplicate native production image: {}",
                manifest.display()
            );
            selected.push(index);
        }
    }
    let (package, features) = compiled.context("No shared production SDK unit")?;
    let identity = sdk_identity(rows, package)?;
    ensure!(
        !packages.is_empty(),
        "No native product manifests in workspace Release"
    );
    let plan =
        json!({"packages":packages,"package_id":package,"features":features,"identity":identity});
    if let Some(expected) = facts.get("host") {
        ensure!(
            production.len() == packages.len() && expected["packages"] == plan["packages"],
            "Cargo did not build exactly the registered native products"
        );
        ensure!(
            expected == &plan,
            "Native products used SDK features or build identity different from the host"
        );
        return Ok(json!(selected));
    }
    Ok(plan)
}
