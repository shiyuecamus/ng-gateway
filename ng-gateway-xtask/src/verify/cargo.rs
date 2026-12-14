//! Derive runtime test and image ownership from the actual Cargo messages.
use super::{
    abi::digest,
    evidence::{decode, read_json, records},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub(super) fn events(path: &Path) -> AnyhowResult<Vec<Value>> {
    let mut rows = Vec::new();
    let mut finished = false;
    records(path, |_, line| {
        let row: Value = decode(line.as_bytes())?;
        ensure!(!finished, "Output after Cargo completed");
        match row["reason"].as_str() {
            Some("build-finished") => {
                ensure!(
                    row == json!({"reason":"build-finished","success":true}),
                    "Cargo did not finish successfully"
                );
                finished = true;
            }
            Some("compiler-artifact" | "compiler-message" | "build-script-executed") => {}
            _ => anyhow::bail!("Unknown Cargo message"),
        }
        rows.push(row);
        Ok(())
    })?;
    ensure!(
        finished,
        "Cargo artifacts have no unique successful terminal event"
    );
    Ok(rows)
}

#[derive(Deserialize)]
struct Metadata {
    version: u32,
    workspace_root: PathBuf,
    packages: Vec<Package>,
    workspace_members: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    manifest_path: PathBuf,
    targets: Vec<Value>,
    features: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    pub(super) package: String,
    pub(super) target: String,
    pub(super) package_id: String,
    pub(super) manifest: PathBuf,
    pub(super) source: PathBuf,
    pub(super) programs: BTreeMap<String, PathBuf>,
    declaration: Value,
    features: BTreeSet<String>,
}

fn kind(target: &Value, selected: &str) -> bool {
    target["test"] == true
        && target["kind"].as_array().is_some_and(|kinds| {
            kinds.iter().any(|k| {
                if selected == "lib" {
                    matches!(
                        k.as_str(),
                        Some("lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro")
                    )
                } else {
                    matches!(k.as_str(), Some("bin" | "test")) && target["name"] == selected
                }
            })
        })
}

pub(super) fn targets(
    root: &Path,
    path: &Path,
    keys: BTreeSet<(String, String)>,
) -> AnyhowResult<Vec<Target>> {
    let metadata: Metadata = read_json(path)?;
    ensure!(
        metadata.version == 1 && metadata.workspace_root == root && !keys.is_empty(),
        "Different workspace or missing test targets"
    );
    let mut packages = BTreeMap::new();
    let mut members = metadata.workspace_members;
    for package in metadata.packages {
        ensure!(
            members.remove(&package.id) && packages.insert(package.name.clone(), package).is_none(),
            "Missing or ambiguous workspace package"
        );
    }
    ensure!(members.is_empty(), "Unresolved workspace member");
    let mut selected = Vec::new();
    for (package, target) in keys {
        let owner = packages.get(&package).context("Unknown test package")?;
        let mut candidates = owner
            .targets
            .iter()
            .filter(|declaration| kind(declaration, &target));
        let declaration = candidates
            .next()
            .with_context(|| format!("No target {package}/{target}"))?;
        ensure!(
            candidates.next().is_none(),
            "Ambiguous target {package}/{target}"
        );
        let manifest = &owner.manifest_path;
        let source = PathBuf::from(
            declaration["src_path"]
                .as_str()
                .context("No target source")?,
        );
        ensure!(
            manifest.starts_with(root)
                && manifest.canonicalize()? == *manifest
                && source.starts_with(manifest.parent().context("Invalid manifest")?)
                && source.canonicalize()? == source,
            "Redirected test owner {package}/{target}"
        );
        selected.push(Target {
            package,
            target,
            package_id: owner.id.clone(),
            manifest: manifest.clone(),
            source,
            programs: BTreeMap::new(),
            declaration: declaration.clone(),
            features: owner.features.keys().cloned().collect(),
        });
    }
    Ok(selected)
}

pub(super) fn programs(
    events: &[Value],
    artifacts: &Path,
) -> AnyhowResult<BTreeMap<String, BTreeMap<String, PathBuf>>> {
    let mut result = BTreeMap::<String, BTreeMap<String, PathBuf>>::new();
    for event in events {
        if event["reason"] != "compiler-artifact"
            || event["profile"]["test"] != false
            || event["target"]["kind"] != json!(["bin"])
        {
            continue;
        }
        let Some(file) = event["executable"].as_str() else {
            continue;
        };
        let path = PathBuf::from(file);
        let manifest = event["manifest_path"]
            .as_str()
            .context("Missing binary owner")?;
        let name = event["target"]["name"]
            .as_str()
            .context("Missing binary name")?;
        ensure!(
            path.parent() == Some(artifacts.join("release").as_path())
                && path.file_stem().and_then(|s| s.to_str()) == Some(name)
                && path.is_file()
                && path.canonicalize()? == path,
            "The selected package binary escaped its build: {file}"
        );
        ensure!(
            result
                .entry(manifest.to_owned())
                .or_default()
                .insert(name.to_owned(), path)
                .is_none(),
            "Ambiguous Cargo package binary {name}"
        );
    }
    Ok(result)
}

pub(super) fn libraries(
    root: &Path,
    events: &[Value],
    artifacts: &Path,
    recorded: &Value,
) -> AnyhowResult<Value> {
    let mut images = BTreeMap::new();
    let mut paths = BTreeSet::new();
    for event in events {
        if event["reason"] != "compiler-artifact"
            || event["profile"]["test"] != false
            || !event["target"]["crate_types"]
                .as_array()
                .is_some_and(|types| types.iter().any(|v| v == "cdylib"))
        {
            continue;
        }
        let manifest = Path::new(
            event["manifest_path"]
                .as_str()
                .context("Missing image manifest")?,
        );
        let Ok(path) = manifest.strip_prefix(root) else {
            continue;
        };
        let Some(package) = path.parent() else {
            continue;
        };
        if path.components().count() != 3
            || !path.ends_with("Cargo.toml")
            || !["ng-gateway-southward", "ng-gateway-northward"]
                .iter()
                .any(|p| path.starts_with(p))
        {
            continue;
        }
        let mut binaries = event["filenames"]
            .as_array()
            .context("Missing image filenames")?
            .iter()
            .filter_map(Value::as_str)
            .map(Path::new)
            .filter(|file| {
                matches!(
                    file.extension().and_then(|s| s.to_str()),
                    Some("so" | "dylib" | "dll")
                )
            });
        let image = binaries.next().context("Missing emitted native image")?;
        let key = image.to_str().context("Invalid native path")?;
        ensure!(
            image.parent() == Some(artifacts.join("release").as_path())
                && image.canonicalize()? == image
                && image.is_file()
                && recorded[key] == digest(image)?,
            "Native image differs from the current Release build: {}",
            package.display()
        );
        ensure!(
            binaries.next().is_none()
                && paths.insert(image)
                && images.insert(package, image).is_none(),
            "Repeated native image: {}",
            package.display()
        );
    }
    ensure!(!images.is_empty(), "No native products");
    Ok(serde_json::to_value(images)?)
}

pub(super) fn artifacts(
    rows: &[Value],
    targets: &[Target],
    deps: &Path,
    all_features: bool,
) -> AnyhowResult<BTreeMap<(String, String), PathBuf>> {
    let mut paths = BTreeMap::new();
    let mut files = BTreeSet::new();
    for row in rows {
        if row["reason"] != "compiler-artifact" || row["profile"]["test"] != true {
            continue;
        }
        let Some(executable) = row["executable"].as_str() else {
            continue;
        };
        for target in targets {
            if row["package_id"] != target.package_id
                || row["target"]["src_path"].as_str() != target.source.to_str()
            {
                continue;
            }
            let key = (target.package.clone(), target.target.clone());
            let features: Vec<String> = serde_json::from_value(row["features"].clone())?;
            let actual: BTreeSet<_> = features.iter().cloned().collect();
            ensure!(
                row["manifest_path"].as_str() == target.manifest.to_str()
                    && ["name", "kind", "crate_types", "edition", "src_path"]
                        .iter()
                        .all(|&k| row["target"][k] == target.declaration[k])
                    && row["profile"]["opt_level"] == "s"
                    && row["profile"]["debug_assertions"] == false
                    && actual.len() == features.len()
                    && actual.is_subset(&target.features)
                    && (!all_features || actual == target.features),
                "Unexpected Release test unit, features or profile: {key:?}"
            );
            let path = PathBuf::from(executable);
            ensure!(
                path.is_file()
                    && path.canonicalize()? == path
                    && path.parent() == Some(deps)
                    && row["filenames"]
                        .as_array()
                        .is_some_and(|names| names.iter().any(|name| name == executable)),
                "Unbound test executable: {executable}"
            );
            ensure!(
                files.insert(path.clone()) && paths.insert(key, path).is_none(),
                "Repeated Cargo test artifact: {executable}"
            );
        }
    }
    ensure!(
        paths.len() == targets.len(),
        "Missing Cargo libtest artifacts"
    );
    Ok(paths)
}

pub(super) fn mapping_executable(root: &Path, facts: &Value) -> AnyhowResult<Value> {
    let events = Path::new(facts["events"].as_str().context("Missing mapping events")?);
    let metadata = Path::new(
        facts["metadata"]
            .as_str()
            .context("Missing mapping metadata")?,
    );
    let name = "sdk_mapping_profile";
    let declarations = targets(
        root,
        metadata,
        BTreeSet::from([("ng-gateway-bench".to_owned(), name.to_owned())]),
    )?;
    let owner = declarations.first().context("No mapping target")?;
    let emitted = self::events(events)?;
    let target = Path::new(facts["target"].as_str().context("Missing mapping output")?);
    let programs = programs(&emitted, target)?;
    let file = programs
        .get(owner.manifest.to_str().context("Invalid package path")?)
        .and_then(|outputs| outputs.get(name))
        .context("Missing mapping benchmark executable")?;
    ensure!(
        emitted
            .iter()
            .any(|row| row["package_id"] == owner.package_id
                && row["executable"] == json!(file)
                && row["features"] == json!(["modbus"])
                && row["target"]["src_path"] == json!(owner.source)
                && row["profile"]["opt_level"] == "s"
                && row["profile"]["debug_assertions"] == false),
        "Incorrect SDK mapping unit or profile"
    );
    Ok(json!(file))
}

pub(super) fn selected(root: &Path, input: &Value) -> AnyhowResult<Value> {
    let path = Path::new(
        input["metadata"]
            .as_str()
            .context("Missing Cargo metadata file")?,
    );
    let keys = serde_json::from_value(input["keys"].clone())?;
    let mut units = targets(root, path, keys)?;
    if let Some(file) = input["events"].as_str() {
        let rows = events(Path::new(file))?;
        let target = Path::new(input["target"].as_str().context("Missing Cargo target")?);
        let outputs = Path::new(
            input["outputs"]
                .as_str()
                .context("Missing binary directory")?,
        );
        let mut binaries = programs(&rows, outputs)?;
        let mut paths = artifacts(
            &rows,
            &units,
            &target.join("release/deps"),
            input["all_features"]
                .as_bool()
                .context("Missing feature selection")?,
        )?;
        let mut results = Vec::new();
        for unit in &mut units {
            if let Some(group) =
                binaries.get_mut(unit.manifest.to_str().context("Invalid binary manifest")?)
            {
                unit.programs.clone_from(group);
            }
            let key = (unit.package.clone(), unit.target.clone());
            results.push(
                json!({"unit":unit,"artifact":paths.remove(&key).context("Omitted libtest")?}),
            );
        }
        Ok(Value::Array(results))
    } else {
        Ok(serde_json::to_value(units)?)
    }
}

/// libtest shares stdout with Cargo. Stop at the first complete build terminal,
/// preserving the exact byte range before any test or native logging starts.
pub(super) fn build_prefix(output: &Path, events: &Path) -> AnyhowResult<(u64, bool)> {
    let mut source = BufReader::new(File::open(output)?);
    let mut prefix = NamedTempFile::new_in(events.parent().context("No output directory")?)?;
    let mut offset = 0;
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = (&mut source)
            .take(1024 * 1024 + 1)
            .read_until(b'\n', &mut line)?;
        offset += n as u64;
        ensure!(
            n <= 1024 * 1024 && offset <= 64 * 1024 * 1024 && line.ends_with(b"\n"),
            "Missing complete Cargo build-finished event before test output"
        );
        let item: Value = decode(line.as_slice())?;
        prefix.write_all(&line)?;
        match item["reason"].as_str() {
            Some("build-finished") => {
                let success = item["success"]
                    .as_bool()
                    .context("Invalid Cargo terminal")?;
                ensure!(
                    item == json!({"reason":"build-finished","success":success}),
                    "Invalid Cargo terminal fields"
                );
                prefix.persist_noclobber(events)?;
                return Ok((offset, success));
            }
            Some("compiler-message" | "compiler-artifact" | "build-script-executed") => {}
            _ => anyhow::bail!("Unexpected Cargo build prefix message"),
        }
    }
}
