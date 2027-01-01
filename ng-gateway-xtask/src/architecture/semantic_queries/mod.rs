//! Bind ordered syntax selections to definitions returned by one compiler run.

use super::{semantic_receipt::checked_path, workspace::Workspace};
use crate::verify::{abi::digest, evidence::valid_hash};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{BufWriter, Write},
    ops::Range,
    path::{Path, PathBuf},
};

pub(super) const REGISTRY: &str = "ng-gateway-xtask/verification/architecture/semantic.toml";
pub(super) const TOOL: &str = "ng-gateway-xtask/semantic";
const DEFAULT_INPUTS: [&str; 3] = [
    "Cargo.lock",
    "rust-toolchain.toml",
    "ng-gateway-xtask/semantic/src/main.rs",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    scopes: BTreeMap<String, Scope>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    sources: Vec<PathBuf>,
    files: Vec<Selection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    file: PathBuf,
    queries: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    crate_root: PathBuf,
    definition: String,
}

struct Selected {
    sources: BTreeSet<PathBuf>,
    positions: Vec<(PathBuf, Range<usize>)>,
}

/// Retain every selected occurrence, including repeated calls in distinct branches.
pub(super) struct Queries {
    queries: BTreeMap<PathBuf, Vec<Value>>,
    scopes: BTreeMap<String, Selected>,
    callees: BTreeMap<(PathBuf, usize), Call>,
}

fn relative(root: &Path, absolute: &Path) -> AnyhowResult<PathBuf> {
    let path = absolute.strip_prefix(root)?;
    checked_path(root, path)?;
    Ok(path.to_owned())
}

fn layout(
    root: &Path,
    workspace: &Workspace,
) -> AnyhowResult<(BTreeSet<PathBuf>, BTreeSet<PathBuf>)> {
    let mut sources = BTreeSet::new();
    let mut roots = BTreeSet::new();
    for package in workspace.first_party() {
        sources.insert(relative(root, &package.manifest_path)?);
        for target in &package.targets {
            roots.insert(relative(root, &target.src_path)?);
        }
    }
    ensure!(!roots.is_empty(), "No first-party Cargo roots");
    Ok((sources, roots))
}

/// Derive the two dynamic scope families from the same actual Cargo root inventory.
pub(super) fn extend(
    root: &Path,
    inventory: &mut Value,
    workspace: &Workspace,
    tools: &Workspace,
    selected: Option<BTreeSet<PathBuf>>,
) -> AnyhowResult<()> {
    let (mut sources, mut roots) = layout(root, workspace)?;
    let (extra, additional) = layout(root, tools)?;
    let suffix = if let Some(units) = selected {
        ensure!(
            !units.is_empty() && units.is_subset(&roots),
            "Unknown Release test root"
        );
        roots = units;
        "-tests"
    } else {
        ""
    };
    let scopes = inventory["scopes"]
        .as_object_mut()
        .context("Missing semantic registry")?;
    for (scope, kind) in [
        ("module-layout", "crate_module_layouts"),
        ("use-sites", "crate_rust_use_sites"),
    ] {
        if scope == "use-sites" {
            sources.extend(extra.iter().cloned());
            for name in ["rust_use_sites.rs", "body_test_macros.rs"] {
                sources.insert(Path::new(TOOL).join("src").join(name));
            }
            ensure!(roots.is_disjoint(&additional), "Tool shares a product root");
            roots.extend(additional.iter().cloned());
        }
        let files = roots
            .iter()
            .map(|file| json!({"file":file,"queries":[{"kind":kind}]}))
            .collect::<Vec<_>>();
        ensure!(
            scopes
                .insert(
                    format!("{scope}{suffix}"),
                    json!({"sources":sources,"files":files})
                )
                .is_none(),
            "Duplicate dynamic scope {scope}"
        );
    }
    Ok(())
}

impl Queries {
    pub(super) fn select(root: &Path, inventory: Value) -> AnyhowResult<Self> {
        let inventory: Inventory = serde_json::from_value(inventory)?;
        ensure!(!inventory.scopes.is_empty(), "Missing semantic scopes");
        let mut queries = BTreeMap::<PathBuf, Vec<Value>>::new();
        let mut callees = BTreeMap::new();
        let mut scopes = BTreeMap::new();
        for (name, scope) in inventory.scopes {
            ensure!(
                name.split('-')
                    .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_lowercase()))
                    && !scope.files.is_empty(),
                "Invalid semantic scope {name}"
            );
            let mut sources: BTreeSet<_> = scope.sources.into_iter().collect();
            sources.extend(DEFAULT_INPUTS.map(PathBuf::from));
            let mut positions = Vec::new();
            let mut seen = BTreeSet::new();
            for selection in scope.files {
                let file = selection.file;
                ensure!(
                    seen.insert(file.clone()) && !selection.queries.is_empty(),
                    "Missing or repeated source in {name}"
                );
                sources.insert(file.clone());
                let entries = queries.entry(file.clone()).or_default();
                let start = entries.len();
                for mut query in selection.queries {
                    let parameters = query.as_object_mut().context("Expected a compiler query")?;
                    ensure!(!parameters.contains_key("site"), "Text-based HIR selector");
                    if let Some(expected) = parameters.remove("expect_callee") {
                        let mut call: Call = serde_json::from_value(expected)?;
                        ensure!(
                            matches!(
                                query["kind"].as_str(),
                                Some("resolve_call" | "resolve_method")
                            ) && !call.definition.trim().is_empty()
                                && query["span"]["start"].is_u64(),
                            "Invalid reviewed call in {}",
                            file.display()
                        );
                        sources.insert(call.crate_root.clone());
                        call.crate_root = checked_path(root, &call.crate_root)?;
                        callees.insert((file.clone(), entries.len()), call);
                    } else {
                        ensure!(
                            name != "function-callers",
                            "Missing reviewed definition in {}",
                            file.display()
                        );
                    }
                    entries.push(query);
                }
                positions.push((file, start..entries.len()));
            }
            for source in &sources {
                checked_path(root, source)?;
            }
            scopes.insert(name, Selected { sources, positions });
        }
        Ok(Self {
            queries,
            scopes,
            callees,
        })
    }

    fn verify(&self, root: &Path, results: &BTreeMap<&Path, &[Value]>) -> AnyhowResult<()> {
        for ((file, index), call) in &self.callees {
            let request = &self.queries[file][*index];
            let result = results
                .get(file.as_path())
                .and_then(|items| items.get(*index))
                .context("Missing compiled call")?;
            let definition = match (request["kind"].as_str(), result["kind"].as_str()) {
                (Some("resolve_call"), Some("resolved_call"))
                    if result["callee"]["kind"] == "function" =>
                {
                    result["callee"]["crate_root"] == json!(call.crate_root)
                        && result["callee"]["definition"] == call.definition
                }
                (Some("resolve_method"), Some("resolved_method")) => {
                    result["crate_root"] == json!(call.crate_root)
                        && call
                            .definition
                            .rsplit_once("::")
                            .is_some_and(|(owner, symbol)| {
                                result["definition"] == owner && result["name"] == symbol
                            })
                }
                _ => false,
            };
            if !definition || result["span"] != request["span"] {
                let source = fs::read(checked_path(root, file)?)?;
                let start =
                    usize::try_from(request["span"]["start"].as_u64().context("Missing span")?)?;
                let line = 1 + source
                    .get(..start)
                    .context("Invalid span")?
                    .iter()
                    .filter(|&&byte| byte == b'\n')
                    .count();
                anyhow::bail!(
                    "{}:{line} resolves to {result}, expected {} in {}",
                    file.display(),
                    call.definition,
                    call.crate_root.display()
                )
            }
        }
        Ok(())
    }

    pub(super) fn request(
        &self,
        root: &Path,
        inputs: &Value,
        mut mode: Value,
    ) -> AnyhowResult<Value> {
        for source in self
            .scopes
            .values()
            .flat_map(|scope| scope.sources.iter())
            .collect::<BTreeSet<_>>()
        {
            let key = source.to_str().context("Non-UTF8 HIR source")?;
            ensure!(
                valid_hash(&inputs[key]) && inputs[key] == digest(&checked_path(root, source)?)?,
                "Unbound or replaced semantic query input {key}"
            );
        }
        let files = self
            .queries
            .iter()
            .map(|(file, queries)| json!({"file":file,"queries":queries}))
            .collect::<Vec<_>>();
        mode["workspace"] = json!(root);
        // A source binding alone does not request analysis of another Cargo workspace.
        let mut additional = Vec::new();
        if self.queries.keys().any(|file| file.starts_with(TOOL)) {
            additional.push(TOOL);
        }
        mode["additional_workspaces"] = json!(additional);
        mode["files"] = json!(files);
        Ok(mode)
    }

    pub(super) fn publish(
        &self,
        root: &Path,
        output: &Path,
        inputs: &Value,
        identity: &Value,
        report: &Value,
    ) -> AnyhowResult<()> {
        let mut results = BTreeMap::new();
        for item in report["files"].as_array().context("Missing files")? {
            let name = Path::new(item["file"].as_str().context("Missing HIR source")?);
            let rows = item["results"]
                .as_array()
                .context("Missing HIR results")?
                .as_slice();
            ensure!(
                self.queries
                    .get(name)
                    .is_some_and(|q| q.len() == rows.len())
                    && results.insert(name, rows).is_none(),
                "Repeated or incomplete compiled file"
            );
        }
        ensure!(results.len() == self.queries.len(), "Incomplete HIR output");
        self.verify(root, &results)?;
        let fields = report
            .as_object()
            .context("Invalid HIR report")?
            .iter()
            .filter(|(key, _)| key.as_str() != "files")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Map<_, _>>();
        for (scope, selected) in &self.scopes {
            let mut envelope = identity.clone();
            let mut sources = BTreeMap::new();
            for source in &selected.sources {
                let name = source.to_str().context("Invalid semantic input")?;
                sources.insert(name, &inputs[name]);
            }
            let mut files = Vec::new();
            for (file, span) in &selected.positions {
                let observed = results
                    .get(file.as_path())
                    .and_then(|r| r.get(span.clone()))
                    .context("Incomplete HIR selection")?;
                files.push(json!({"file":file,"results":observed}));
            }
            envelope["source_sha256"] = json!(sources);
            envelope["report"] = Value::Object(fields.clone());
            envelope["report"]["files"] = Value::Array(files);
            let path = output.join(format!("{scope}.json"));
            let mut writer = BufWriter::new(File::create_new(&path)?);
            serde_json::to_writer(&mut writer, &envelope)?;
            writer.flush()?;
            ensure!(
                writer.get_ref().metadata()?.len() <= 64 * 1024 * 1024,
                "Oversized scope {scope}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/semantic_selectors.rs"]
mod tests;
