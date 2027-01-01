//! Product roots, compiled dependencies and their effective lock entries.
//!
//! Cargo metadata describes the entire workspace. The tree selects normal and
//! build edges for the requested images. The publisher independently checks
//! the selection against compiler-artifact events before accepting any image.

use super::{feature_arguments, BuildResult};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    path::Path,
    process::Command,
    str,
};
use toml_edit::de;

type Units = BTreeSet<Vec<String>>;

/// Stable keys never contain the checkout directory. Cargo IDs are kept
/// separately for correlating events within the actual compiler invocation.
pub(super) struct Selection<'a> {
    pub(super) packages: BTreeMap<String, &'a Value>,
    features: BTreeMap<String, Units>,
    edges: BTreeSet<(String, String)>,
}

fn field<'a>(package: &'a Value, name: &str) -> BuildResult<&'a str> {
    package[name]
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| format!("Missing Cargo {name}").into())
}

fn identity(package: &Value) -> BuildResult<String> {
    let source = match package.get("source") {
        Some(Value::Null) => "workspace",
        Some(Value::String(value)) if !value.is_empty() => value,
        _ => return Err("Missing package origin".into()),
    };
    Ok(format!(
        "{}@{}#{source}",
        field(package, "name")?,
        field(package, "version")?
    ))
}

fn roots(metadata: &Value, context: &Value) -> BuildResult<BTreeSet<String>> {
    let members: BTreeSet<&str> = metadata["workspace_members"]
        .as_array()
        .ok_or("Missing workspace members")?
        .iter()
        .map(|value| value.as_str().ok_or("Invalid workspace member"))
        .collect::<Result<_, _>>()?;
    let mut images = BTreeSet::new();
    for package in metadata["packages"].as_array().ok_or("Missing packages")? {
        if !members.contains(field(package, "id")?) {
            continue;
        }
        let name = field(package, "name")?;
        let targets = package["targets"]
            .as_array()
            .ok_or("Missing Cargo targets")?;
        if name == "ng-gateway-bin"
            || targets.iter().any(|target| {
                target["crate_types"]
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|ty| ty == "cdylib"))
            })
        {
            images.insert(name.to_owned());
        }
    }
    if context.is_null() {
        if images.is_empty() {
            return Err("Missing native workspace build roots".into());
        }
        return Ok(images);
    }
    let selected: Vec<String> = serde_json::from_value(context["packages"].clone())?;
    if context["schema"] != 1
        || !selected.iter().any(|name| name == "ng-gateway-bin")
        || !selected.windows(2).all(|pair| pair[0] < pair[1])
        || !selected.iter().all(|name| images.contains(name))
    {
        return Err("Invalid native build selection".into());
    }
    Ok(selected.into_iter().collect())
}

impl<'a> Selection<'a> {
    pub(super) fn resolve(
        cargo: &str,
        root: &Path,
        metadata: &'a Value,
        context: &Value,
    ) -> BuildResult<Self> {
        let roots = roots(metadata, context)?;
        let mut command = Command::new(cargo);
        command.current_dir(root).args([
            "tree",
            "--locked",
            "--color",
            "never",
            "--charset",
            "ascii",
            "--target",
            &env::var("TARGET")?,
            "--edges",
            "normal,build",
            "--prefix",
            "depth",
            "--format",
            "|{p}|{f}",
        ]);
        feature_arguments(&mut command, context)?;
        for package in &roots {
            command.arg("--package").arg(package);
        }
        let result = command.output()?;
        if !result.status.success() {
            return Err(format!(
                "Could not select the locked product graph: {}",
                String::from_utf8_lossy(&result.stderr)
            )
            .into());
        }
        let mut selected = Self::from_tree(metadata, &roots, str::from_utf8(&result.stdout)?)?;
        selected.retain_buildable(metadata, &roots)?;
        Ok(selected)
    }

    /// Cargo can display declared build dependencies on a package that has
    /// no build script. Traverse edges after checking the actual target kind.
    /// Another consumer can still reach the same child, including through a
    /// de-duplicated tree row which does not repeat its own descendants.
    pub(super) fn retain_buildable(
        &mut self,
        metadata: &Value,
        roots: &BTreeSet<String>,
    ) -> BuildResult<()> {
        let mut by_id = BTreeMap::new();
        let mut pending = Vec::new();
        for (key, package) in &self.packages {
            if roots.contains(field(package, "name")?) && package["source"].is_null() {
                pending.push(key.clone());
            }
            by_id.insert(field(package, "id")?, key);
        }
        let nodes = metadata["resolve"]["nodes"]
            .as_array()
            .ok_or("Missing resolved dependency edges")?;
        let mut children = BTreeMap::<_, BTreeSet<_>>::new();
        for node in nodes {
            let Some(&parent) = by_id.get(field(node, "id")?) else {
                continue;
            };
            let targets = self.packages[parent]["targets"]
                .as_array()
                .ok_or("Missing build targets")?;
            let builds = targets.iter().any(|target| {
                target["kind"]
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind == "custom-build"))
            });
            let active = children.entry(parent.clone()).or_default();
            for dependency in node["deps"]
                .as_array()
                .ok_or("Missing Cargo dependencies")?
            {
                let Some(&child) = by_id.get(field(dependency, "pkg")?) else {
                    continue;
                };
                if !self.edges.contains(&(parent.clone(), child.clone())) {
                    continue;
                }
                for edge in dependency["dep_kinds"]
                    .as_array()
                    .ok_or("Missing dependency kinds")?
                {
                    match edge.get("kind") {
                        Some(Value::Null) => {}
                        Some(kind) if kind == "build" && builds => {}
                        Some(kind) if kind == "dev" || kind == "build" => continue,
                        _ => return Err("Unknown Cargo dependency kind".into()),
                    }
                    active.insert(child.clone());
                }
            }
        }
        if pending.len() != roots.len() {
            return Err("Missing local product root".into());
        }
        let mut reached = BTreeSet::new();
        self.edges.clear();
        while let Some(parent) = pending.pop() {
            if reached.insert(parent.clone()) {
                for child in children.get(&parent).ok_or("Unresolved product node")? {
                    self.edges.insert((parent.clone(), child.clone()));
                    pending.push(child.clone());
                }
            }
        }
        self.packages.retain(|key, _| reached.contains(key));
        self.features.retain(|key, _| reached.contains(key));
        Ok(())
    }

    pub(super) fn from_tree(
        metadata: &'a Value,
        expected: &BTreeSet<String>,
        tree: &str,
    ) -> BuildResult<Self> {
        let mut index = BTreeMap::<_, Vec<_>>::new();
        for package in metadata["packages"].as_array().ok_or("Missing packages")? {
            let key = (field(package, "name")?, field(package, "version")?);
            index.entry(key).or_default().push(package);
        }
        let mut result = Self {
            packages: BTreeMap::new(),
            features: BTreeMap::new(),
            edges: BTreeSet::new(),
        };
        let mut path = Vec::<String>::new();
        let mut roots = BTreeSet::new();
        for line in tree.lines().filter(|row| !row.is_empty()) {
            let (depth, row) = line.split_once('|').ok_or("Missing dependency depth")?;
            let depth = depth.parse::<usize>()?;
            let (display, enabled) = row.rsplit_once('|').ok_or("Missing dependency features")?;
            let mut parts = display.split_whitespace();
            let name = parts.next().ok_or("Missing dependency name")?;
            let version = parts
                .next()
                .and_then(|part| part.strip_prefix('v'))
                .ok_or("Missing dependency version")?;
            let [package] = index
                .get(&(name, version))
                .ok_or("Unresolved Cargo package")?
                .as_slice()
            else {
                return Err(format!("Ambiguous Cargo package {name} {version}").into());
            };
            let key = identity(package)?;
            if depth > path.len() {
                return Err("Skipped a dependency level".into());
            }
            path.truncate(depth);
            if let Some(parent) = path.last() {
                result.edges.insert((parent.clone(), key.clone()));
            } else if !roots.insert(name.to_owned()) {
                return Err("Duplicate product root".into());
            }
            let enabled = enabled.strip_suffix(" (*)").unwrap_or(enabled);
            let mut features: Vec<String> =
                enabled.split_terminator(',').map(str::to_owned).collect();
            features.sort_unstable();
            if features.iter().any(String::is_empty)
                || features.windows(2).any(|pair| pair[0] == pair[1])
            {
                return Err("Malformed product feature set".into());
            }
            result
                .features
                .entry(key.clone())
                .or_default()
                .insert(features);
            result.packages.insert(key.clone(), package);
            path.push(key);
        }
        if roots != *expected || roots.is_empty() {
            return Err("Incomplete product roots".into());
        }
        Ok(result)
    }

    pub(super) fn compiler_selection(&self) -> BuildResult<String> {
        let mut units = BTreeMap::new();
        for (name, package) in &self.packages {
            if units
                .insert(field(package, "id")?, &self.features[name])
                .is_some()
            {
                return Err("Duplicate Cargo package identity".into());
            }
        }
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(&units)?)))
    }

    /// Keep the full lock on disk and in release provenance. Only packages
    /// reached by these roots and the edges actually selected affect the SDK.
    pub(super) fn bind(&self, fields: &mut BTreeMap<String, Vec<u8>>) -> BuildResult<()> {
        fields.insert("identity-scope".into(), b"native-product-v3".to_vec());
        fields.insert(
            "production/features".into(),
            serde_json::to_vec(&self.features)?,
        );
        fields.insert("production/edges".into(), serde_json::to_vec(&self.edges)?);
        let names = self
            .packages
            .values()
            .map(|p| field(p, "name"))
            .collect::<BuildResult<BTreeSet<_>>>()?;
        let lock = fields
            .get_mut("package/workspace/Cargo.lock")
            .ok_or("Missing workspace lock")?;
        let doc: Value = de::from_str(str::from_utf8(lock)?)?;
        let mut locked = BTreeMap::new();
        for entry in doc["package"].as_array().ok_or("Missing lock packages")? {
            let key = format!(
                "{}@{}#{}",
                field(entry, "name")?,
                field(entry, "version")?,
                entry["source"].as_str().unwrap_or("workspace")
            );
            if !self.packages.contains_key(&key) {
                continue;
            }
            if entry["source"]
                .as_str()
                .is_some_and(|src| src.starts_with("registry+"))
                && !entry["checksum"].as_str().is_some_and(|hash| {
                    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                })
            {
                return Err("Missing registry checksum".into());
            }
            if locked.insert(key, &entry["checksum"]).is_some() {
                return Err("Duplicate locked product package".into());
            }
        }
        if !locked.keys().eq(self.packages.keys()) {
            return Err("Unbound product dependency".into());
        }
        *lock = serde_json::to_vec(&(&doc["version"], locked))?;
        for owner in ["workspace", "compiled-sdk"].into_iter().chain(
            self.packages
                .iter()
                .filter(|(_, p)| p["source"].is_null())
                .map(|(key, _)| key.as_str()),
        ) {
            let data = fields
                .get_mut(&format!("package/{owner}/Cargo.toml"))
                .ok_or("Missing local package manifest")?;
            *data = manifest(data, &names)?;
        }
        Ok(())
    }
}

/// Cargo resolves workspace membership, aliases and conditional dependencies.
/// Keep build settings and effective declarations without importing other
/// members' test targets or unrelated workspace dependency specifications.
fn manifest(bytes: &[u8], selected: &BTreeSet<&str>) -> BuildResult<Vec<u8>> {
    let mut root: Value = de::from_str(str::from_utf8(bytes)?)?;
    let table = root.as_object_mut().ok_or("Expected a Cargo manifest")?;
    for key in [
        "dev-dependencies",
        "dev_dependencies",
        "test",
        "bench",
        "example",
    ] {
        table.remove(key);
    }
    if let Some(target) = table.get_mut("target").and_then(Value::as_object_mut) {
        for entry in target.values_mut().filter_map(Value::as_object_mut) {
            entry.remove("dev-dependencies");
            entry.remove("dev_dependencies");
        }
    }
    if let Some(workspace) = table.get_mut("workspace").and_then(Value::as_object_mut) {
        for name in ["members", "exclude", "default-members"] {
            workspace.remove(name);
        }
        if let Some(deps) = workspace
            .get_mut("dependencies")
            .and_then(Value::as_object_mut)
        {
            deps.retain(|name, spec| selected.contains(spec["package"].as_str().unwrap_or(name)));
        }
    }
    Ok(serde_json::to_vec(&root)?)
}
