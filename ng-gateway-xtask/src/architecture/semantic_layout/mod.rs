//! Bind shared, test-only and measurement-only macros to their actual compiler contexts.
use super::{semantic_queries::REGISTRY, semantic_receipt::checked_path, workspace::Workspace};
use crate::verify::{discovery, evidence::read_json, release::capture::ReleaseSet};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

fn rows<'a>(row: &'a Value, name: &str) -> AnyhowResult<&'a [Value]> {
    row[name]
        .as_array()
        .map(Vec::as_slice)
        .with_context(|| format!("Missing Cargo test field {name}"))
}

pub(super) const OBSERVER: &str = "ng-gateway-native/src/collection_observation.rs";
pub(super) const NATIVE_ROOT: &str = "ng-gateway-native/src/lib.rs";

#[derive(Debug)]
struct MacroSelection {
    tests: Value,
    test_units: BTreeMap<PathBuf, PathBuf>,
    measurement: Value,
}

fn select_macros(
    root: &Path,
    default: &Value,
    inputs: &Value,
    roots: &BTreeMap<PathBuf, Option<PathBuf>>,
) -> AnyhowResult<MacroSelection> {
    let mut covered = BTreeSet::new();
    for scope in default["scopes"]
        .as_object()
        .context("No default HIR registry")?
        .values()
    {
        for file in rows(scope, "files")? {
            for query in rows(file, "queries")?
                .iter()
                .filter(|q| q["kind"] == "expand_macro")
            {
                let span = &query["span"];
                covered.insert((
                    file["file"].as_str().context("Missing source")?,
                    usize::try_from(span["start"].as_u64().context("Missing start")?)?,
                    usize::try_from(span["end"].as_u64().context("Missing end")?)?,
                ));
            }
        }
    }
    let mut files = Vec::new();
    let mut measured = Vec::new();
    let mut units = BTreeMap::new();
    for (name, hash) in inputs.as_object().context("Missing Release inventory")? {
        if hash.is_null()
            || !name.ends_with(".rs")
            || name.starts_with("third-party/")
            || name.starts_with("ng-gateway-xtask/tests/fixtures/")
        {
            continue;
        }
        let path = Path::new(name);
        let source = checked_path(root, path)?;
        let mut queries = vec![json!({"kind":"module_contexts"})];
        for (start, end) in discovery::test_macros(root, path)? {
            if !covered.contains(&(name.as_str(), start, end)) {
                queries.push(json!({"kind":"expand_macro","span":{"start":start,"end":end}}));
            }
        }
        if queries.len() == 1 {
            continue;
        }
        let unit = if roots.contains_key(path) {
            path.to_owned()
        } else {
            let mut matching = roots.iter().filter(|(_, directory)| {
                directory
                    .as_ref()
                    .is_some_and(|dir| source.starts_with(dir))
            });
            let owner = matching.next();
            ensure!(
                owner.is_some() && matching.next().is_none(),
                "Missing or ambiguous Cargo test owner for {name}"
            );
            owner.context("Missing test owner")?.0.clone()
        };
        let entry = json!({"file":name,"queries":queries});
        if name == OBSERVER {
            // Absence in ordinary and test layouts is checked against both HIR graphs.
            // Only the independent measurement run may discharge these authored sites.
            ensure!(
                unit == Path::new(NATIVE_ROOT),
                "Wrong native observation owner"
            );
            measured.push(entry);
        } else {
            units.insert(path.to_owned(), unit);
            files.push(entry);
        }
    }
    ensure!(
        units
            .get(Path::new("ng-gateway-sdk/src/measurement.rs"))
            .is_some_and(|p| p == Path::new("ng-gateway-sdk/src/lib.rs")),
        "The allocation observer must be bound to the SDK test crate"
    );
    ensure!(
        measured.len() == 1,
        "Missing native measurement macro source"
    );
    let implementation = "ng-gateway-xtask/semantic/src/expansions.rs";
    Ok(MacroSelection {
        tests: json!({"scopes":{"layout-in-tests":{"sources":[implementation],"files":files}}}),
        test_units: units,
        measurement: json!({"scopes":{"layout-in-measurement":{
            "sources":[implementation, NATIVE_ROOT], "files":measured
        }}}),
    })
}

/// Actual test executables supply their own targets and enabled feature sets.
pub(super) struct Layout {
    pub(super) features: Vec<String>,
    pub(super) unit_features: BTreeMap<PathBuf, Vec<String>>,
    pub(super) configuration: Value,
    pub(super) measurement: Value,
    pub(super) identity: Value,
    pub(super) products: BTreeMap<String, String>,
    source_units: BTreeMap<PathBuf, PathBuf>,
}

impl Layout {
    pub(super) fn select(
        root: &Path,
        workspace: &Workspace,
        release: &ReleaseSet,
    ) -> AnyhowResult<Self> {
        let manifest = &release.manifest;
        ensure!(
            manifest["workspace_tests_sha256"].is_string()
                && rows(manifest, "command")?.contains(&json!("--workspace")),
            "Test layout requires a workspace test build"
        );
        let mut tests = BTreeMap::new();
        let mut unit_features = BTreeMap::new();
        let mut products = BTreeMap::new();
        let mut roots = BTreeMap::new();
        let mut enabled = BTreeSet::from(["serde_json/arbitrary_precision".to_owned()]);
        let mut executables = BTreeMap::new();
        for event in &release.events {
            if event["reason"] != "compiler-artifact"
                || event["profile"]["test"] != true
                || !event["executable"].is_string()
            {
                continue;
            }
            let input = Path::new(
                event["manifest_path"]
                    .as_str()
                    .context("No test manifest")?,
            );
            let Ok(relative) = input.strip_prefix(root) else {
                continue;
            };
            if relative.starts_with("third-party") {
                continue;
            }
            let package = workspace
                .first_party()
                .find(|p| p.manifest_path == input && event["package_id"] == p.id)
                .context("Unknown Cargo test package")?;
            let target = &event["target"];
            let name = target["name"].as_str().context("Unnamed Cargo target")?;
            let path = Path::new(target["src_path"].as_str().context("Missing test source")?)
                .strip_prefix(root)?;
            let file = checked_path(root, path)?;
            let declared = package
                .targets
                .iter()
                .find(|unit| {
                    unit.name == name && unit.src_path == file && target["kind"] == json!(unit.kind)
                })
                .context("Undeclared test root")?;
            let library = declared
                .kind
                .iter()
                .all(|kind| !matches!(kind.as_str(), "test" | "bin" | "example" | "bench"));
            let unit = if library { "lib" } else { name };
            let command = event["executable"].as_str().context("Missing executable")?;
            let hash = manifest["executables_sha256"][command]
                .as_str()
                .context("Unbound Cargo test executable")?;
            ensure!(
                executables
                    .insert(PathBuf::from(command), hash.to_owned())
                    .is_none(),
                "Duplicate Cargo test executable"
            );
            let mut features: Vec<String> = serde_json::from_value(event["features"].clone())?;
            features.sort();
            ensure!(
                features.windows(2).all(|pair| pair[0] != pair[1]),
                "Duplicate compiled feature"
            );
            enabled.extend(
                features
                    .iter()
                    .map(|feat| format!("{}/{feat}", package.name)),
            );
            ensure!(
                roots
                    .insert(path.to_owned(), library.then(|| package.root().to_owned()))
                    .is_none(),
                "Ambiguous Cargo test root {}",
                path.display()
            );
            ensure!(
                products
                    .insert(format!("{}/{unit}", package.name), hash.to_owned())
                    .is_none(),
                "Duplicate compiled unit name"
            );
            tests.insert(
                path,
                json!({"package":package.name,"target":unit,"features":features}),
            );
            unit_features.insert(path.to_owned(), features);
        }
        ensure!(
            !tests.is_empty(),
            "No compiled first-party test executables"
        );
        release.verify(&executables)?;
        let default = discovery::registered(root, &root.join(REGISTRY))?;
        let selection = select_macros(root, &default, &manifest["inputs_sha256"], &roots)?;
        let features = enabled.into_iter().collect::<Vec<_>>();
        let mut identity = release.identity.clone();
        identity["test_units"] = json!(tests);
        identity["mode"] = json!({"features":features,"target":null,"no_default_features":false,"all_targets":true,"test_cfg":true});
        Ok(Self {
            features,
            unit_features,
            configuration: selection.tests,
            source_units: selection.test_units,
            measurement: selection.measurement,
            identity,
            products,
        })
    }

    pub(super) fn verify(&self, root: &Path, directory: &Path) -> AnyhowResult<()> {
        let mode: Value = read_json(&directory.join("test-layout-mode.json"))?;
        ensure!(
            mode == self.identity,
            "Changed test unit or feature selection"
        );
        let report: Value = read_json(&directory.join("inference.stdout"))?;
        for (key, value) in mode["mode"].as_object().context("Expected test mode")? {
            ensure!(
                report.get(key) == Some(value),
                "Different compiler mode for {key}"
            );
        }
        let macros: Value = read_json(&directory.join("layout-in-tests.json"))?;
        let mut seen = BTreeMap::new();
        for item in rows(&macros["report"], "files")? {
            let file = PathBuf::from(item["file"].as_str().context("Unnamed macro file")?);
            let (ctx, expanded) = rows(item, "results")?
                .split_first()
                .context("No test expansions")?;
            let [consumer] = rows(ctx, "contexts")? else {
                anyhow::bail!("Ambiguous macro consumer")
            };
            let owner = Path::new(
                consumer["crate_root"]
                    .as_str()
                    .context("Missing macro root")?,
            )
            .strip_prefix(root)?;
            ensure!(
                ctx["kind"] == "module_contexts"
                    && !expanded.is_empty()
                    && expanded.iter().all(|v| v["kind"] == "expanded_macro")
                    && rows(consumer, "cfg_flags")?.contains(&json!("test"))
                    && seen.insert(file, owner.to_owned()).is_none(),
                "Incomplete or wrong test macro consumer"
            );
        }
        ensure!(seen == self.source_units, "Test macro consumers changed");
        let roots: Value = read_json(&directory.join("module-layout-tests.json"))?;
        let mut units = BTreeMap::new();
        for item in rows(&roots["report"], "files")? {
            let name = PathBuf::from(item["file"].as_str().context("Unnamed test root")?);
            let [layout] = rows(item, "results")? else {
                anyhow::bail!("Wrong test layout count")
            };
            let mut tests = rows(layout, "crates")?.iter().filter(|c| {
                c["cfg_flags"]
                    .as_array()
                    .is_some_and(|flags| flags.contains(&json!("test")))
            });
            let compiled = tests.next().context("No compiled test consumer")?;
            let mut features: Vec<String> = compiled["cfg_values"]
                .get("feature")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default();
            features.sort();
            ensure!(
                layout["kind"] == "crate_module_layouts"
                    && tests.next().is_none()
                    && compiled["crate_root"] == json!(root.join(&name))
                    && units.insert(name, features).is_none(),
                "Unverified or repeated HIR test unit"
            );
        }
        ensure!(
            units == self.unit_features,
            "Release and HIR test features or root membership differ"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/test_layout_owners.rs"]
mod tests;
