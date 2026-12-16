//! Select the native builds from the same Cargo product graph that produced the host.
use super::{
    abi::digest,
    cargo,
    evidence::valid_hash,
    execution::{storage::CargoRoots, RunContext},
    receipts,
    release::capture::{build_command, terminal_record},
    system::{DRIVERS, PLUGINS},
};
use crate::{
    architecture::compiler_audit::receipts::Driver,
    build_artifacts,
    package::native::{ImageKind, Target},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env::consts,
    fs::{self, File},
    io::Seek,
    path::Path,
    time::Duration,
};
use toml_edit::{DocumentMut, Item};

pub(super) fn sdk_identity(rows: &[Value], package: &str) -> AnyhowResult<String> {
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

/// Loaders must see the same SDK identity even when test and product units have different hashes.
pub(super) fn measurement_identity(root: &Path, events: &[Value]) -> AnyhowResult<String> {
    let manifest = root.join("ng-gateway-sdk/Cargo.toml");
    let source = root.join("ng-gateway-sdk/src/lib.rs");
    let mut package = None;
    for row in events.iter().filter(|event| {
        event["reason"] == "compiler-artifact" && event["target"]["name"] == "ng_gateway_sdk"
    }) {
        let id = row["package_id"]
            .as_str()
            .context("Missing measurement SDK package")?;
        ensure!(
            row["manifest_path"] == json!(manifest)
                && row["target"]["src_path"] == json!(source)
                && row["profile"]["test"] == false
                && row["features"] == json!([])
                && row["profile"]["debug_assertions"] == false
                && row["profile"]["opt_level"] == "s"
                && package.is_none_or(|n| n == id),
            "Unregistered measurement SDK source, profile or feature"
        );
        package = Some(id);
    }
    sdk_identity(events, package.context("No measurement SDK library")?)
}

/// Cargo can compile distinct dependency units for test and product consumers.
/// Their output files must be distinct but every consumer must see the same SDK.
pub(super) fn select(
    root: &Path,
    rows: &[Value],
    target: &Path,
    expected: Option<&Value>,
) -> AnyhowResult<Value> {
    let sdk = root.join("ng-gateway-sdk/Cargo.toml");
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
            let suffix = file
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.strip_prefix("libng_gateway_sdk-"));
            ensure!(
                suffix.is_some_and(|s| s.len() == 16
                    && s.bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())),
                "Unrelated library in SDK artifact"
            );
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
    if let Some(expected) = expected {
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

/// Select a complete second build with the first invocation's SDK features and identity.
pub(super) fn products(
    root: &Path,
    events: &[Value],
    roots: &CargoRoots,
    directory: &Path,
    run: &RunContext,
    driver: &Driver,
) -> AnyhowResult<Value> {
    let host = select(root, events, &roots.intermediates, None)?;
    let names = host["packages"]
        .as_object()
        .context("Missing registered modules")?
        .values()
        .map(|value| value.as_str().context("No module name"))
        .collect::<AnyhowResult<BTreeSet<_>>>()?;
    let expected = DRIVERS
        .iter()
        .map(|p| format!("ng-driver-{p}"))
        .chain(
            PLUGINS
                .iter()
                .map(|p| format!("ng-plugin-{}", p.replace('_', "-"))),
        )
        .collect::<BTreeSet<_>>();
    ensure!(
        names
            .iter()
            .copied()
            .eq(expected.iter().map(String::as_str)),
        "Unexpected native module roster"
    );
    let sdk = host["identity"].as_str().context("Missing SDK build id")?;
    let mut spec = build_command(root, Duration::from_secs(1800))?;
    roots.configure(&mut spec);
    driver.attach(root, &directory.join("native-compiler"), &mut spec)?;
    spec.command().args([
        "build",
        "--locked",
        "--release",
        "--all-features",
        "-j",
        "2",
        "--message-format=json-render-diagnostics",
    ]);
    let features: Vec<String> = serde_json::from_value(host["features"].clone())?;
    if !features.is_empty() {
        let args = features
            .iter()
            .map(|name| format!("ng-gateway-sdk/{name}"))
            .collect::<Vec<_>>()
            .join(",");
        spec.command().args(["--features", &args]);
    }
    for name in names {
        spec.command().args(["-p", name]);
    }
    let process = spec.run(run, &directory.join("native-cargo-artifacts"), &[])?;
    let terminal = terminal_record(&process, roots)?;
    receipts::terminal(&directory.join("native-cargo-terminal.json"), &terminal)?;
    process.require_success()?;
    let raw = process.log.context("Missing native compiler output")?;
    let rows = cargo::events(&raw.path)?;
    let selected: Vec<usize> =
        serde_json::from_value(select(root, &rows, &roots.intermediates, Some(&host))?)?;
    ensure!(
        selected.len() == expected.len(),
        "Missing native production units"
    );
    let mut images = BTreeMap::new();
    for index in selected {
        let row = &rows[index];
        let name = row["target"]["name"]
            .as_str()
            .context("Missing module target")?;
        ensure!(
            expected.contains(&name.replace('_', "-"))
                && row["profile"]["opt_level"] == "s"
                && row["profile"]["debug_assertions"] == false,
            "Invalid native product target or profile"
        );
        let path = roots
            .products
            .join("release")
            .join(format!("lib{name}{}", consts::DLL_SUFFIX));
        ensure!(
            row["filenames"]
                .as_array()
                .is_some_and(|files| files.contains(&json!(path)))
                && path.is_file()
                && path.canonicalize()? == path,
            "Wrong production artifact {}",
            path.display()
        );
        let mut file = File::open(&path)?;
        Target::host()?.verify(&mut file, ImageKind::Library)?;
        Seek::rewind(&mut file)?;
        let sha = build_artifacts::checksum(&mut file, None, Some(sdk))?;
        ensure!(images.insert(path, sha).is_none(), "Repeated native image");
    }
    let recorded = serde_json::to_value(&images)?;
    cargo::libraries(root, &rows, &roots.products, &recorded)?;
    ensure!(
        digest(&raw.path)? == raw.sha256,
        "Native compilation stream changed"
    );
    Ok(
        json!({"native_images_sha256":recorded,"native_sdk":host,"native_cargo_events_sha256":raw.sha256}),
    )
}
