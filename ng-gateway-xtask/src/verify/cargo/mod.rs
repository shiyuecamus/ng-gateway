//! Derive runtime test and image ownership from the actual Cargo messages.
use super::{
    abi::digest,
    evidence::{decode, read_json, records},
    execution::{build_jobs, CommandSpec, RunContext},
    release::capture::build_command,
};
use crate::package::native::{ImageKind, Target as NativeTarget};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, Item, Table};

#[cfg(test)]
#[path = "../../../tests/unit/cargo_ownership.rs"]
mod ownership;

pub(crate) fn events(path: &Path) -> AnyhowResult<Vec<Value>> {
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
    pub(super) declaration: Value,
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

/// Cargo's metadata test flag does not imply a libtest harness. A target
/// with harness=false can run its own main and ignore all test filters.
fn harness(manifest: &Path, package: &str, target: &str, declaration: &Value) -> AnyhowResult<()> {
    let contents = fs::read_to_string(manifest)?.parse::<DocumentMut>()?;
    ensure!(
        contents
            .get("package")
            .and_then(|row| row.get("name"))
            .and_then(Item::as_str)
            == Some(package),
        "Test manifest has another package owner"
    );
    let check = |table: &Table| -> AnyhowResult<()> {
        ensure!(
            table
                .get("harness")
                .is_none_or(|flag| flag.as_bool() == Some(true)),
            "Target {package}/{target} does not use libtest"
        );
        Ok(())
    };
    if target == "lib" {
        if let Some(table) = contents.get("lib") {
            check(table.as_table().context("Malformed lib target")?)?;
        }
        return Ok(());
    }
    let section = declaration["kind"][0]
        .as_str()
        .context("Missing target kind")?;
    if let Some(raw) = contents.get(section) {
        let tables = raw.as_array_of_tables().context("Malformed target table")?;
        for table in tables {
            if table
                .get("name")
                .and_then(Item::as_str)
                .is_none_or(|name| name == target)
            {
                check(table)?;
            }
        }
    }
    Ok(())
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
        harness(manifest, &package, &target, declaration)?;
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
                && path.file_name().and_then(|s| s.to_str()) == Some(name)
                && event["filenames"].as_array().is_some_and(|files| files
                    .iter()
                    .filter(|v| v.as_str() == Some(file))
                    .count()
                    == 1)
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

/// Only these non-test executables participate in formal benchmark observations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BenchProgram {
    GatewayWorkload,
    SdkMapping,
}

pub(super) struct BenchProduct {
    pub(super) executable: PathBuf,
    pub(super) sha256: String,
    pub(super) events_sha256: String,
}

impl BenchProgram {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::GatewayWorkload => "gateway_workload",
            Self::SdkMapping => "sdk_mapping_profile",
        }
    }

    /// Bind one registered public benchmark to the compiler's selected Release product.
    pub(super) fn build(
        self,
        root: &Path,
        target: &Path,
        dir: &Path,
        run: &RunContext,
    ) -> AnyhowResult<BenchProduct> {
        let mut metadata = CommandSpec::cargo(root, Duration::from_secs(90))?;
        metadata
            .command()
            .args(["metadata", "--no-deps", "--format-version=1", "--locked"]);
        metadata
            .run(run, &dir.join("metadata"), &[])?
            .require_success()?;
        let timeout = match self {
            Self::GatewayWorkload => 1800,
            Self::SdkMapping => 1600,
        };
        let mut build = build_command(root, Duration::from_secs(timeout))?;
        build
            .command()
            .env("CARGO_TARGET_DIR", target)
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .args([
                "build",
                "--locked",
                "-p",
                "ng-gateway-bench",
                "--no-default-features",
                "--features",
                "modbus",
                "--release",
                "--bin",
                self.name(),
                "--message-format=json-render-diagnostics",
                "-j",
                build_jobs(),
            ]);
        let compiled = build.run(run, &dir.join("build"), &[])?;
        compiled.require_success()?;
        let log = compiled.log.context("Missing workload build events")?;
        let product = self.select(root, &dir.join("metadata.stdout"), &log.path, target)?;
        ensure!(
            product.events_sha256 == log.sha256,
            "Replaced workload compiler stream"
        );
        Ok(product)
    }

    /// Metadata and compiler events must agree with the independent source coordinate.
    pub(super) fn select(
        self,
        root: &Path,
        metadata: &Path,
        log: &Path,
        target: &Path,
    ) -> AnyhowResult<BenchProduct> {
        let name = self.name();
        let package = "ng-gateway-bench";
        let package_root = root.join(package);
        let mut declarations = targets(
            root,
            metadata,
            BTreeSet::from([(package.to_owned(), name.to_owned())]),
        )?;
        let owner = declarations
            .pop()
            .context("Missing benchmark program declaration")?;
        ensure!(
            declarations.is_empty()
                && owner.manifest == package_root.join("Cargo.toml")
                && owner.source == package_root.join(format!("src/bin/{name}.rs"))
                && owner.declaration["kind"] == json!(["bin"])
                && owner.declaration["crate_types"] == json!(["bin"]),
            "Unexpected benchmark source or manifest for {name}"
        );
        let events_sha256 = digest(log)?;
        let rows = events(log)?;
        let mut matching = rows.iter().filter(|event| {
            event["reason"] == "compiler-artifact" && event["target"]["name"] == name
        });
        let row = matching.next().context("No executable benchmark event")?;
        let program = target.join("release").join(name);
        ensure!(
            matching.next().is_none()
                && row["package_id"] == owner.package_id
                && row["manifest_path"] == json!(owner.manifest)
                && row["target"]["src_path"] == json!(owner.source)
                && row["target"]["kind"] == json!(["bin"])
                && row["target"]["crate_types"] == json!(["bin"])
                && row["features"] == json!(["modbus"])
                && row["profile"]["test"] == false
                && row["profile"]["opt_level"] == "s"
                && row["profile"]["debug_assertions"] == false
                && row["executable"] == json!(program)
                && row["filenames"] == json!([program])
                && program.is_file()
                && program.canonicalize()? == program
                && digest(log)? == events_sha256,
            "Incorrect benchmark unit, feature or profile for {name}"
        );
        NativeTarget::host()?.verify(&mut File::open(&program)?, ImageKind::Program)?;
        Ok(BenchProduct {
            sha256: digest(&program)?,
            executable: program,
            events_sha256,
        })
    }
}

/// libtest shares stdout with Cargo. Stop at the first complete build terminal,
/// preserving the exact byte range before any test or native logging starts.
pub(super) fn build_prefix(output: &Path, events: &Path) -> AnyhowResult<(u64, bool)> {
    let meta = output.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= 64 * 1024 * 1024,
        "Invalid Cargo capture"
    );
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
                // A second Cargo sequence must never be interpreted as libtest output.
                let mut consumed = offset;
                loop {
                    line.clear();
                    let size = (&mut source)
                        .take(1024 * 1024 + 1)
                        .read_until(b'\n', &mut line)?;
                    if size == 0 {
                        break;
                    }
                    consumed += size as u64;
                    ensure!(
                        size <= 1024 * 1024 && consumed <= meta.len(),
                        "Oversized or changed Cargo test stream"
                    );
                    if line.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') {
                        if let Ok(row) = serde_json::from_slice::<Value>(&line) {
                            ensure!(
                                !matches!(
                                    row["reason"].as_str(),
                                    Some(
                                        "build-finished"
                                            | "compiler-artifact"
                                            | "compiler-message"
                                            | "build-script-executed"
                                    )
                                ),
                                "Repeated Cargo messages after build-finished"
                            );
                        }
                    }
                }
                ensure!(consumed == meta.len(), "Truncated Cargo stream");
                prefix.as_file().sync_all()?;
                prefix.persist_noclobber(events)?;
                return Ok((offset, success));
            }
            Some("compiler-message" | "compiler-artifact" | "build-script-executed") => {}
            _ => anyhow::bail!("Unexpected Cargo build prefix message"),
        }
    }
}
