//! Reconcile Clippy's real compile units, dep-info and the shared Release input set.
use super::{
    abi::digest,
    cargo,
    evidence::{decode, read_json},
    iec_assets, terminal,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    mem,
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) const SELECTIONS: [(&str, &[&str]); 4] = [
    ("workspace_default", &["--workspace"]),
    (
        "workspace_all_features",
        &[
            "--workspace",
            "--exclude",
            "ng-gateway-bench",
            "--all-features",
        ],
    ),
    (
        "bench_modbus",
        &[
            "-p",
            "ng-gateway-bench",
            "--no-default-features",
            "--features",
            "modbus",
        ],
    ),
    (
        "bench_opcua",
        &[
            "-p",
            "ng-gateway-bench",
            "--no-default-features",
            "--features",
            "opcua",
        ],
    ),
];

pub(super) fn commands() -> BTreeMap<&'static str, Vec<&'static str>> {
    SELECTIONS
        .iter()
        .map(|&(name, options)| {
            let mut argv = vec!["cargo", "clippy", "--locked", "--all-targets"];
            argv.extend(options);
            argv.extend([
                "--message-format=json-render-diagnostics",
                "--",
                "-D",
                "warnings",
            ]);
            (name, argv)
        })
        .collect()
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

fn profile(
    root: &Path,
    directory: &Path,
    build: &Path,
    name: &str,
    packages: &BTreeMap<String, Value>,
    authored: &BTreeSet<PathBuf>,
) -> AnyhowResult<Value> {
    let directory = directory.join(name);
    let log = directory.join("cargo.jsonl");
    let status: Value = read_json(&directory.join("terminal.json"))?;
    let hash = digest(&log)?;
    ensure!(
        status["argv"] == json!(commands().get(name))
            && status["cwd"].as_str() == root.to_str()
            && status["target"].as_str() == build.to_str()
            && status["state"] == "PASSED"
            && terminal::outcome(&status)? == "PASSED"
            && status["log"] == json!({"path":log,"sha256":hash}),
        "Missing, failed or stale strict Cargo command {name}"
    );
    let driver = name.strip_prefix("bench_");
    let selected = |pkg: &Value| match name {
        "workspace_default" => true,
        "workspace_all_features" => pkg["name"] != "ng-gateway-bench",
        _ => pkg["name"] == "ng-gateway-bench",
    };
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
    let mut dependencies = BTreeMap::new();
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
        let path = depfile(&event, build)?;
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
        let sources = words(line)?
            .into_iter()
            .filter(|s| s.ends_with(".rs"))
            .map(|s| root.join(s).canonicalize())
            .collect::<Result<BTreeSet<_>, _>>()?;
        ensure!(
            sources.contains(source),
            "Missing root {} in {}",
            source.display(),
            path.display()
        );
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
        inputs.extend(sources);
        ensure!(
            dependencies
                .insert(path.strip_prefix(build)?.to_owned(), digest(&path)?)
                .is_none(),
            "Repeated compilation unit in {name}"
        );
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
        json!({"roots":observed.len(),"units":dependencies.len(),"authored_sources":inputs.intersection(authored).count(),
        "generated_sdk_sources":inputs.intersection(&generated).count(),"events_sha256":hash,"dependency_files":dependencies}),
    )
}

pub(crate) fn inspect(root: &Path, directory: &Path, record: bool) -> AnyhowResult<Value> {
    ensure!(
        directory.canonicalize()? == directory && directory.starts_with(root),
        "Profile evidence leaves the current workspace"
    );
    let release =
        PathBuf::from(env::var_os("NG_GATEWAY_BUILD_RECEIPT").context("No shared Release")?);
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
    let metadata = Command::new("cargo")
        .current_dir(root)
        .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
        .output()?;
    ensure!(
        metadata.status.success(),
        "Cannot inspect locked Cargo metadata"
    );
    let graph: Value = decode(metadata.stdout.as_slice())?;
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
    for (name, _) in SELECTIONS {
        profiles.insert(
            name,
            profile(root, directory, build, name, &packages, &authored)?,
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
        row.as_object_mut()
            .context("Invalid profile")?
            .remove("dependency_files");
    }
    Ok(serde_json::to_value(profiles)?)
}

#[cfg(test)]
mod tests {
    use super::words;
    use anyhow::Result as AnyhowResult;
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
