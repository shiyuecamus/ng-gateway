//! Reconcile Clippy's real compile units, dep-info and the shared Release input set.
use super::{
    abi::digest,
    benchmarks::BENCH,
    cargo,
    evidence::read_json,
    execution::RunContext,
    iec_assets,
    release::capture::{registered, ReleaseSet},
    terminal::{self, TerminalState},
};
use crate::architecture::compiler_audit::receipts::Audit;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    mem,
    path::{Path, PathBuf},
};

/// A Cargo feature choice governs both the command and its first-party roots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Selection {
    Workspace,
    AllFeatures,
    BenchModbus,
    BenchOpcua,
}

pub(super) const SELECTIONS: [Selection; 4] = [
    Selection::Workspace,
    Selection::AllFeatures,
    Selection::BenchModbus,
    Selection::BenchOpcua,
];

impl Selection {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Workspace => "workspace_default",
            Self::AllFeatures => "workspace_all_features",
            Self::BenchModbus => "bench_modbus",
            Self::BenchOpcua => "bench_opcua",
        }
    }

    pub(super) fn selects(self, package: &str) -> bool {
        match self {
            Self::Workspace => true,
            Self::AllFeatures => package != BENCH,
            Self::BenchModbus | Self::BenchOpcua => package == BENCH,
        }
    }

    pub(super) fn driver(self) -> Option<&'static str> {
        match self {
            Self::Workspace | Self::AllFeatures => None,
            Self::BenchModbus => Some("modbus"),
            Self::BenchOpcua => Some("opcua"),
        }
    }

    pub(super) fn command(self) -> Vec<&'static str> {
        let mut args = vec!["cargo", "clippy", "--locked", "--all-targets"];
        if let Some(driver) = self.driver() {
            args.extend(["-p", BENCH, "--no-default-features", "--features", driver]);
        } else {
            args.push("--workspace");
            if self == Self::AllFeatures {
                args.extend(["--exclude", BENCH, "--all-features"]);
            }
        }
        args.extend([
            "--message-format=json-render-diagnostics",
            "--",
            "-D",
            "warnings",
        ]);
        args
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Ord, PartialOrd, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub(super) enum Domain {
    Host,
    Target,
}

impl Domain {
    /// Clippy emits metadata for the selected roots. The same root can also be
    /// linked into a build dependency or built as a host-side procedural macro.
    fn of(event: &Value) -> AnyhowResult<Self> {
        let outputs = event["filenames"]
            .as_array()
            .context("Missing Clippy products")?;
        let mut host = false;
        ensure!(!outputs.is_empty(), "Empty Clippy product set");
        for entry in outputs {
            let path = Path::new(entry.as_str().context("Invalid compiler path")?);
            match path.extension().and_then(|v| v.to_str()) {
                Some("rmeta") => {}
                Some("rlib" | "dylib" | "so") => host = true,
                None if path.file_name().is_some_and(|n| n == "build-script-build") => host = true,
                _ => anyhow::bail!("Unknown Clippy product {}", path.display()),
            }
        }
        Ok(if host { Self::Host } else { Self::Target })
    }
}

/// A Make depfile escapes whitespace, '#' and path separators. Never split such a path.
fn words(line: &str) -> AnyhowResult<Vec<String>> {
    let mut result = vec![];
    let mut token = String::new();
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            token.push(chars.next().context("Incomplete dependency record")?);
        } else if ch.is_whitespace() {
            if !token.is_empty() {
                result.push(mem::take(&mut token));
            }
        } else {
            token.push(ch);
        }
    }
    if !token.is_empty() {
        result.push(token);
    }
    Ok(result)
}

fn depfile(unit: &Value, build: &Path) -> AnyhowResult<PathBuf> {
    let mut files = BTreeSet::new();
    for name in unit["filenames"]
        .as_array()
        .context("No compiler products")?
    {
        let product = Path::new(name.as_str().context("Invalid compiler product")?);
        ensure!(
            product.starts_with(build) && product.canonicalize()? == product && product.is_file(),
            "Redirected compiler output {}",
            product.display()
        );
        let stem = product
            .file_stem()
            .and_then(|s| s.to_str())
            .context("Invalid unit filename")?;
        if stem == "build-script-build" {
            for entry in fs::read_dir(product.parent().context("No build script directory")?)? {
                let file = entry?.path();
                if file
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|name| {
                        name.starts_with("build_script_build-") && name.ends_with(".d")
                    })
                {
                    files.insert(file);
                }
            }
        } else {
            let path =
                product.with_file_name(format!("{}.d", stem.strip_prefix("lib").unwrap_or(stem)));
            if path.is_file() {
                files.insert(path);
            }
        }
    }
    ensure!(
        files.len() == 1,
        "Missing or ambiguous compiler dep-info for {}",
        unit["target"]["src_path"]
    );
    files.pop_first().context("Missing dep-info")
}

/// Inspect the inputs of this rustc unit, not the workspace-wide list of
/// paths watched by build scripts for reproducibility.
fn check_input_ownership(
    root: &Path,
    event: &Value,
    inputs: &BTreeSet<PathBuf>,
) -> AnyhowResult<()> {
    let manifest = Path::new(
        event["manifest_path"]
            .as_str()
            .context("Missing input owner")?,
    )
    .strip_prefix(root)?;
    let test = event["profile"]["test"]
        .as_bool()
        .context("Missing compiler test mode")?;
    let kinds = event["target"]["kind"]
        .as_array()
        .context("Missing compiler target kind")?;
    if test
        || kinds
            .iter()
            .any(|kind| matches!(kind.as_str(), Some("test" | "bench" | "example")))
        || matches!(
            manifest.to_str(),
            Some(
                "ng-gateway-xtask/Cargo.toml"
                    | "ng-gateway-xtask/peers/Cargo.toml"
                    | "tests/support/Cargo.toml"
            )
        )
    {
        return Ok(());
    }
    let package = manifest.parent().context("Missing package directory")?;
    for input in inputs {
        let Ok(relative) = input.strip_prefix(root) else {
            continue;
        };
        // Some tools are themselves workspace crates under deploy/.../scripts.
        // Their own src is an ordinary input, independent of the parent name.
        let local = relative.strip_prefix(package).unwrap_or(relative);
        ensure!(
            !relative.starts_with("ng-gateway-xtask")
                && !local
                    .components()
                    .any(|part| part.as_os_str() == "tests" || part.as_os_str() == "scripts"),
            "Product {} depends on verification input {}",
            manifest.display(),
            relative.display(),
        );
    }
    Ok(())
}

/// Read the primary dependency rule. A later phony target does not prove an input.
pub(crate) fn rust_inputs(
    root: &Path,
    build: &Path,
    event: &Value,
) -> AnyhowResult<(PathBuf, BTreeSet<PathBuf>)> {
    let source = Path::new(
        event["target"]["src_path"]
            .as_str()
            .context("Missing compiler input")?,
    );
    let path = depfile(event, build)?;
    ensure!(path.canonicalize()? == path, "Redirected depfile");
    let contents = terminal::log(&path)?;
    let (owner, line) = contents
        .lines()
        .next()
        .and_then(|s| s.split_once(": "))
        .context("No compiler dependency record")?;
    ensure!(
        words(owner)? == [path.to_str().context("Non-UTF8 depfile")?],
        "Compiler depfile binds another unit {}",
        path.display()
    );
    let mut sources = words(line)?
        .into_iter()
        .map(|s| root.join(s).canonicalize())
        .collect::<Result<BTreeSet<_>, _>>()?;
    check_input_ownership(root, event, &sources)?;
    sources.retain(|file| file.extension().is_some_and(|ext| ext == "rs"));
    ensure!(
        sources.contains(source),
        "Missing root {} in {}",
        source.display(),
        path.display()
    );

    Ok((path, sources))
}

fn profile(
    root: &Path,
    directory: &Path,
    build: &Path,
    selection: Selection,
    packages: &BTreeMap<String, Value>,
    authored: &BTreeSet<PathBuf>,
) -> AnyhowResult<Value> {
    let name = selection.name();
    let directory = directory.join(name);
    let log = directory.join("cargo.stdout");
    let status: Value = read_json(&directory.join("terminal.json"))?;
    let hash = digest(&log)?;
    ensure!(
        status["argv"] == json!(selection.command())
            && status["cwd"].as_str() == root.to_str()
            && status["target"].as_str() == build.to_str()
            && TerminalState::read_command(&status)? == TerminalState::Passed
            && status["log"] == json!({"path":log,"sha256":hash,"bytes":log.metadata()?.len()}),
        "Missing, failed or stale strict Cargo command {name}"
    );
    let driver = selection.driver();
    let selected = |pkg: &Value| pkg["name"].as_str().is_some_and(|p| selection.selects(p));
    let mut expected = BTreeSet::new();
    for (id, package) in packages {
        if selected(package) {
            for target in package["targets"]
                .as_array()
                .context("Missing declared targets")?
            {
                ensure!(
                    expected.insert((id.clone(), serde_json::to_string(target)?)),
                    "Duplicate Cargo target"
                );
            }
        }
    }
    let mut observed = BTreeSet::new();
    let mut contexts = BTreeMap::new();
    let mut inputs = BTreeSet::new();
    let mut generated = BTreeSet::new();
    let mut owners = BTreeSet::new();
    for event in cargo::events(&log)? {
        let Some((id, package)) = event["package_id"]
            .as_str()
            .and_then(|id| packages.get_key_value(id))
        else {
            continue;
        };
        if event["reason"] == "build-script-executed" && package["name"] == "ng-gateway-sdk" {
            let dir = Path::new(
                event["out_dir"]
                    .as_str()
                    .context("Missing SDK build directory")?,
            );
            ensure!(
                dir.starts_with(build) && dir.canonicalize()? == dir,
                "Unexpected generated SDK directory"
            );
            generated.insert(dir.join("sdk_build_identity.rs"));
        }
        if event["reason"] != "compiler-artifact" {
            continue;
        }
        let target = &event["target"];
        let source = Path::new(
            target["src_path"]
                .as_str()
                .context("Missing Cargo unit source")?,
        );
        let declared = package["targets"]
            .as_array()
            .context("Missing target inventory")?
            .iter()
            .find(|row| {
                ["name", "kind", "crate_types", "src_path", "edition"]
                    .iter()
                    .all(|&key| row[key] == target[key])
            })
            .context("Undeclared compilation target")?;
        ensure!(
            event["manifest_path"] == package["manifest_path"],
            "Different target owner for {id}"
        );
        if selected(package) {
            observed.insert((id.clone(), serde_json::to_string(declared)?));
            if let Some(feature) = driver {
                ensure!(
                    event["features"] == json!([feature]),
                    "Unexpected benchmark feature for {name}"
                );
            }
        }
        let (path, sources) = rust_inputs(root, build, &event)?;
        if sources.contains(&root.join("ng-gateway-sdk/src/measurement.rs")) {
            let owner = source
                .strip_prefix(root)?
                .to_str()
                .context("Invalid allocator owner")?;
            ensure!(
                owner == "tests/support/src/lib.rs"
                    || (owner == "ng-gateway-sdk/src/lib.rs" && event["profile"]["test"] == true),
                "Measurement code entered {owner}"
            );
            owners.insert(owner.to_owned());
        }
        let file = path.strip_prefix(build)?;
        let hash = digest(&path)?;
        let manifest = Path::new(
            package["manifest_path"]
                .as_str()
                .context("Missing Clippy manifest")?,
        )
        .strip_prefix(root)?;
        ensure!(contexts.insert(file.to_owned(),json!({"source":source.strip_prefix(root)?,
            "name":target["name"],"package":package["name"],"kind":target["kind"],"test":event["profile"]["test"],
            "features":event["features"],"manifest":manifest,"domain":Domain::of(&event)?,"fresh":event["fresh"].as_bool().context("Missing compile freshness")?, "dep_info_sha256":hash})).is_none(),"Repeated Clippy compilation context");
        inputs.extend(sources);
    }
    ensure!(
        !expected.is_empty() && observed == expected,
        "Incomplete Cargo target coverage for {name}: {:?}",
        expected.difference(&observed).next()
    );
    ensure!(
        driver.is_some() || owners.len() == 2,
        "Missing SDK or test allocator owner"
    );
    for source in &inputs {
        ensure!(
            authored.contains(source) || generated.contains(source),
            "Unclassified compilation input {}",
            source.display()
        );
    }
    Ok(
        json!({"roots":observed.len(),"units":contexts.len(),"authored_sources":inputs.intersection(authored).count(),
        "generated_sdk_sources":inputs.intersection(&generated).count(),"events_sha256":hash,
        "command_sha256":hex::encode(Sha256::digest(serde_json::to_vec(&status["argv"])?)),
        "contexts":contexts}),
    )
}

/// Retain all four profiles, including the two mutually exclusive driver selections.
pub(super) fn capture(
    root: &Path,
    directory: &Path,
    release: &ReleaseSet,
    run: &RunContext,
) -> AnyhowResult<Value> {
    ensure!(
        release.directory
            == directory
                .parent()
                .context("Missing profile owner")?
                .join("release"),
        "Clippy inputs must belong to the same Release"
    );
    fs::create_dir(directory)?;
    let build = &release.roots.intermediates;
    let mut recorded = None;
    for selection in SELECTIONS {
        let label = selection.name();
        let command = selection.command();
        let path = directory.join(label);
        let driver = if selection == Selection::AllFeatures {
            Some(release.audit.as_ref().context("Missing compiler witness")?)
        } else {
            None
        };
        registered(root, build, &path, "cargo", &command, driver, run)?
            .require_success()
            .with_context(|| format!("Strict Cargo profile {label} failed"))?;
        if let Some(driver) = driver {
            recorded = Some(driver.reconcile(
                Audit {
                    workspace: root,
                    products: build,
                    intermediates: build,
                    compiler: "clippy-driver",
                },
                &path.join("cargo.stdout"),
                &path.join("compiler"),
            )?);
        }
    }
    let compiler = recorded.context("No strict Clippy audit")?;
    let profiles = inspect(root, directory, true)?;
    let path = directory.join("profiles.json");
    let original = digest(&path)?;
    let mut captured: Value = read_json(&path)?;
    ensure!(
        captured["release_sha256"] == release.identity["receipt_sha256"]
            && captured["profiles"] == profiles
            && digest(&path)? == original,
        "Clippy profile record changed before the architecture check"
    );
    captured
        .as_object_mut()
        .context("No Clippy profiles")?
        .remove("release_sha256");
    captured["state"] = json!("PASSED");
    captured["compiler_audit"] = compiler;
    captured["original_sha256"] = json!(original);
    Ok(captured)
}

pub(crate) fn inspect(root: &Path, directory: &Path, record: bool) -> AnyhowResult<Value> {
    ensure!(
        directory.canonicalize()? == directory && directory.starts_with(root),
        "Profile evidence leaves the current workspace"
    );
    let release = directory
        .parent()
        .context("Missing shared Release owner")?
        .join("release/build-receipt.json");
    let manifest: Value = read_json(&release)?;
    let build = Path::new(
        manifest["target"]
            .as_str()
            .context("Missing target directory")?,
    );
    ensure!(
        manifest["root"].as_str() == root.to_str()
            && manifest["cargo_lock_sha256"] == digest(&root.join("Cargo.lock"))?
            && manifest["profile"] == "release"
            && manifest["feature_selection"] == "all-features"
            && manifest["cargo_events_sha256"]
                == digest(&release.with_file_name("cargo-artifacts.stdout"))?,
        "Changed shared Release"
    );
    let authored: BTreeSet<_> = manifest["inputs_sha256"]
        .as_object()
        .context("Missing compile inputs")?
        .iter()
        .filter(|(name, hash)| name.ends_with(".rs") && !hash.is_null())
        .map(|(name, _)| root.join(name))
        .collect();
    let graph: Value = read_json(&release.with_file_name("cargo-metadata.stdout"))?;
    ensure!(
        graph["workspace_root"].as_str() == root.to_str() && graph["version"] == 1,
        "Unexpected Cargo workspace"
    );
    let mut members: BTreeSet<String> = serde_json::from_value(graph["workspace_members"].clone())?;
    let mut packages = BTreeMap::new();
    for package in graph["packages"]
        .as_array()
        .context("Missing Cargo packages")?
    {
        let id = package["id"].as_str().context("Missing package identity")?;
        ensure!(members.remove(id), "Unknown member {id}");
        let path = Path::new(
            package["manifest_path"]
                .as_str()
                .context("Missing package manifest")?,
        );
        if !path.strip_prefix(root)?.starts_with("third-party") {
            packages.insert(id.to_owned(), package.clone());
        }
    }
    ensure!(members.is_empty(), "Missing Cargo members");
    let release_events = release.with_file_name("cargo-artifacts.stdout");
    let mut observed = BTreeMap::new();
    for event in cargo::events(&release_events)? {
        if event["reason"] != "compiler-artifact"
            || event["target"]["name"] != "ng_proto_iec61850"
            || event["profile"]["test"] != true
        {
            continue;
        }
        let file = depfile(&event, build)?;
        let raw = terminal::log(&file)?;
        let (owner, line) = raw
            .lines()
            .next()
            .and_then(|s| s.split_once(": "))
            .context("Missing IEC dependency record")?;
        ensure!(
            words(owner)? == [file.to_str().context("Invalid depfile path")?],
            "Wrong IEC depfile"
        );
        let assets = words(line)?
            .into_iter()
            .filter(|p| p.ends_with(".xsd"))
            .map(|p| root.join(p).canonicalize())
            .collect::<Result<BTreeSet<_>, _>>()?;
        let count = iec_assets::compiled(root, &manifest["inputs_sha256"], &assets)?;
        ensure!(
            observed
                .insert(
                    file.strip_prefix(build)?.to_owned(),
                    json!({"count":count,"depfile_sha256":digest(&file)?})
                )
                .is_none(),
            "Repeated IEC Release unit"
        );
    }
    ensure!(!observed.is_empty(), "Missing IEC Release input evidence");
    let mut profiles = BTreeMap::new();
    for selection in SELECTIONS {
        profiles.insert(
            selection.name(),
            profile(root, directory, build, selection, &packages, &authored)?,
        );
    }
    let full =
        json!({"release_sha256":digest(&release)?,"profiles":profiles,"iec_assets":observed});
    let path = directory.join("profiles.json");
    if record {
        serde_json::to_writer(File::create_new(&path)?, &full)?;
    } else {
        ensure!(
            read_json::<Value>(&path)? == full,
            "Current Cargo profile evidence changed"
        );
    }
    for row in profiles.values_mut() {
        let fields = row.as_object_mut().context("Invalid profile")?;
        if !record {
            fields.remove("contexts");
            fields.remove("command_sha256");
        }
    }
    Ok(serde_json::to_value(profiles)?)
}

#[cfg(test)]
mod tests {
    use super::{rust_inputs, words};
    use anyhow::Result as AnyhowResult;
    use serde_json::json;
    use std::fs;

    #[test]
    fn product_inputs_cannot_cross_into_verification_trees() -> AnyhowResult<()> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().canonicalize()?;
        let build = root.join("target");
        fs::create_dir(&build)?;
        let library = build.join("libprotocol-abc.rmeta");
        let depfile = build.join("protocol-abc.d");
        fs::write(&library, [])?;
        let mut event = json!({
            "filenames":[library],
            "manifest_path":root.join("protocol/Cargo.toml"),
            "profile":{"test":false},
            "target":{"kind":["lib"],"src_path":root.join("protocol/src/lib.rs")}
        });
        for path in [
            "protocol/src",
            "protocol/tests/unit",
            "ng-gateway-xtask/src",
            "scripts",
        ] {
            fs::create_dir_all(root.join(path))?;
        }
        fs::write(root.join("protocol/src/lib.rs"), "pub mod baseline;")?;
        let record = |input: &str| -> AnyhowResult<()> {
            fs::write(root.join(input), "")?;
            fs::write(
                &depfile,
                format!("{}: protocol/src/lib.rs {input}\n", depfile.display()),
            )?;
            Ok(())
        };
        record("protocol/src/baseline.rs")?;
        assert_eq!(rust_inputs(&root, &build, &event)?.1.len(), 2);
        for input in [
            "protocol/src/../tests/unit/baseline.rs",
            "protocol/tests/unit/original.bin",
            "protocol/src/../../ng-gateway-xtask/src/check.rs",
            "scripts/gateway.sh",
        ] {
            record(input)?;
            let error = rust_inputs(&root, &build, &event)
                .expect_err("verification input accepted as product source");
            assert!(
                error.to_string().contains("verification input"),
                "{input}: {error:#}"
            );
        }
        // An actual Cargo test unit retains its normal access to the same source.
        record("protocol/tests/unit/baseline.rs")?;
        event["profile"]["test"] = json!(true);
        assert_eq!(rust_inputs(&root, &build, &event)?.1.len(), 2);
        event["profile"]["test"] = json!(false);
        event["target"]["kind"] = json!(["test"]);
        event["target"]["src_path"] = json!(root.join("protocol/tests/unit/baseline.rs"));
        assert_eq!(rust_inputs(&root, &build, &event)?.1.len(), 2);
        Ok(())
    }

    #[test]
    fn escaped_dependency_names_are_single_inputs() -> AnyhowResult<()> {
        assert_eq!(
            words(r"src/a\ b.rs src/h\#x.rs")?,
            ["src/a b.rs", "src/h#x.rs"]
        );
        assert!(words("incomplete\\").is_err());
        Ok(())
    }
}
