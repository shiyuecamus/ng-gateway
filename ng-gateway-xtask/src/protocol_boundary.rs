//! Check the declared boundary of audited protocol libraries using Cargo's resolved metadata.

use crate::architecture::workspace::{Dependency, Member, Workspace};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::Path};
use syn::{
    punctuated::Punctuated,
    visit::{self, Visit},
    ItemMod, ItemUse, Meta, Token, Visibility,
};

const REQUIRED_EXTRACTIONS: [(&str, &str); 6] = [
    ("ng-proto-cjt188", "ng-driver-cjt188"),
    ("ng-proto-dlt645", "ng-driver-dlt645"),
    ("ng-proto-iec104", "ng-driver-iec104"),
    ("ng-proto-iec61850", "ng-driver-iec61850"),
    ("ng-proto-mc", "ng-driver-mc"),
    ("ng-proto-s7", "ng-driver-s7"),
];

/// The protocol boundaries actually checked in this Cargo declaration scope.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Overview {
    kernels: Vec<String>,
    extracted_drivers: Vec<String>,
    engineering_adapters: Vec<String>,
    generation_tools: Vec<String>,
}

impl Overview {
    /// Require the actual kernel and driver names selected by the boundary contract.
    pub(crate) fn complete(&self) -> bool {
        [
            &self.kernels,
            &self.extracted_drivers,
            &self.engineering_adapters,
            &self.generation_tools,
        ]
        .iter()
        .all(|names| {
            names.iter().all(|name| !name.is_empty()) && names.windows(2).all(|p| p[0] < p[1])
        }) && REQUIRED_EXTRACTIONS.iter().all(|&(kernel, driver)| {
            self.kernels.iter().any(|n| n == kernel)
                && self.extracted_drivers.iter().any(|n| n == driver)
        })
    }

    pub(crate) fn write_text(&self, mut output: impl Write) -> AnyhowResult<()> {
        for (label, names) in [
            ("Protocol boundary verified", &self.kernels),
            (
                "Extracted driver module ownership verified",
                &self.extracted_drivers,
            ),
            (
                "Engineering adapter boundary verified",
                &self.engineering_adapters,
            ),
            (
                "Engineering generation tool boundary verified",
                &self.generation_tools,
            ),
        ] {
            for name in names {
                writeln!(output, "{label}: {name}")?;
            }
        }
        Ok(())
    }
}

/// Keep the approved source-artifact producer distinct from runtime engineering adapters.
fn verify_codegen_boundary(package: &Member, engineering_root: &Path) -> AnyhowResult<()> {
    ensure!(
        package.name == "ng-gateway-opcua-codegen"
            && package.manifest_path == engineering_root.join("opcua-codegen/Cargo.toml"),
        "Generation tool {} must use its reviewed package and manifest identity",
        package.name
    );
    for dependency in package
        .dependencies
        .iter()
        .filter(|dependency| dependency.kind.as_deref() != Some("dev"))
    {
        ensure!(
            dependency.kind.is_none()
                && matches!(
                    dependency.name.as_str(),
                    "async-opcua-codegen"
                        | "ng-gateway-runtime"
                        | "serde"
                        | "serde_json"
                        | "sha2"
                        | "syn"
                        | "hex"
                        | "tempfile"
                ),
            "Generation tool {} has forbidden dependency {}",
            package.name,
            dependency.name
        );
    }
    ensure!(
        package.targets.iter().any(|target| target.kind == ["lib"])
            && package.targets.iter().any(|target| target.kind == ["bin"])
            && package.targets.iter().all(|target| target
                .kind
                .iter()
                .all(|kind| matches!(kind.as_str(), "lib" | "bin" | "test"))
                && target
                    .crate_types
                    .iter()
                    .all(|kind| matches!(kind.as_str(), "lib" | "rlib" | "bin"))),
        "Generation tool {} must retain its library/CLI boundary without a loadable driver or build script",
        package.name
    );
    Ok(())
}

pub(crate) fn inspect(root: &Path, metadata: &Workspace) -> AnyhowResult<Overview> {
    let protocol_root = root.join("ng-gateway-protocols");
    let kernels: Vec<_> = metadata
        .members()
        .filter(|package| package.manifest_path.starts_with(&protocol_root))
        .collect();
    for (name, driver) in REQUIRED_EXTRACTIONS {
        let kernel = kernels
            .iter()
            .copied()
            .find(|package| package.name == name)
            .with_context(|| format!("Required extracted kernel {name} is missing"))?;
        require_extraction(root, metadata, kernel, driver)?;
    }
    let mut overview = Overview::default();
    for kernel in &kernels {
        inspect_kernel(kernel)?;
        overview.kernels.push(kernel.name.clone());
    }
    let southward_root = root.join("ng-gateway-southward");
    for package in metadata.members().filter(|package| {
        package.manifest_path.starts_with(&southward_root)
            && package.dependencies.iter().any(|dependency| {
                dependency.kind.is_none()
                    && kernels.iter().any(|kernel| {
                        dependency.name == kernel.name
                            && dependency.path.as_deref() == Some(kernel.root())
                    })
            })
    }) {
        inspect_module_boundary(package, true)?;
        overview.extracted_drivers.push(package.name.clone());
    }
    let engineering_root = root.join("ng-gateway-engineering");
    for package in metadata
        .members()
        .filter(|package| package.manifest_path.starts_with(&engineering_root))
    {
        if package.name == "ng-gateway-opcua-codegen"
            || package.manifest_path == engineering_root.join("opcua-codegen/Cargo.toml")
        {
            verify_codegen_boundary(package, &engineering_root)?;
            overview.generation_tools.push(package.name.clone());
            continue;
        }
        ensure!(
            package.name.starts_with("ng-engineering-"),
            "Engineering package {} must identify its adapter boundary",
            package.name
        );
        for dependency in package
            .dependencies
            .iter()
            .filter(|dependency| dependency.kind.as_deref() != Some("dev"))
        {
            ensure!(
                dependency.kind.is_none()
                    && (matches!(
                        dependency.name.as_str(),
                        "ng-gateway-sdk" | "ng-proto-iec61850"
                    ) || reviewed_mms_archive_dependency(
                        package,
                        &engineering_root,
                        dependency
                    )),
                "Engineering adapter {} has forbidden dependency {}",
                package.name,
                dependency.name
            );
        }
        ensure!(
            package.targets.iter().all(|target| target
                .kind
                .iter()
                .all(|kind| matches!(kind.as_str(), "lib" | "test"))
                && target
                    .crate_types
                    .iter()
                    .all(|kind| matches!(kind.as_str(), "lib" | "rlib" | "bin"))),
            "Engineering adapter {} cannot own a driver, runtime binary or build script",
            package.name
        );
        overview.engineering_adapters.push(package.name.clone());
    }
    overview.kernels.sort_unstable();
    overview.extracted_drivers.sort_unstable();
    overview.engineering_adapters.sort_unstable();
    overview.generation_tools.sort_unstable();
    Ok(overview)
}

/// JSON here records and replays original MMS engineering archives.
fn reviewed_mms_archive_dependency(
    package: &Member,
    engineering_root: &Path,
    dependency: &Dependency,
) -> bool {
    package.name == "ng-engineering-iec61850"
        && package.manifest_path == engineering_root.join("iec61850/Cargo.toml")
        && dependency.kind.is_none()
        && dependency.target.is_none()
        && !dependency.optional
        && dependency.rename.is_none()
        && dependency.path.is_none()
        && dependency.source.as_deref()
            == Some("registry+https://github.com/rust-lang/crates.io-index")
        && dependency.uses_default_features
        && match dependency.name.as_str() {
            "serde" => dependency.features == ["derive"],
            "serde_json" => dependency.features == ["raw_value"],
            _ => false,
        }
}

fn inspect_kernel(package: &Member) -> AnyhowResult<()> {
    ensure!(
        package.name.starts_with("ng-proto-"),
        "Protocol package {} must identify its protocol boundary",
        package.name
    );
    // This is an explicit review gate, not a blacklist that a renamed runtime
    // dependency can bypass. Extend only alongside a reviewed kernel requirement.
    for dependency in package
        .dependencies
        .iter()
        .filter(|dependency| dependency.kind.as_deref() != Some("dev"))
    {
        ensure!(
            dependency.kind.is_none(),
            "Protocol package {} must not execute a build script dependency {}",
            package.name,
            dependency.name
        );
        let reviewed_xml = package.name == "ng-proto-iec61850"
            && dependency.name == "quick-xml"
            && dependency.features.is_empty()
            && !dependency.uses_default_features;
        // S7 calendar formats require deterministic date arithmetic only.
        // Explicit std without defaults excludes chrono's system clock and IANA/runtime features.
        let reviewed_calendar = package.name == "ng-proto-s7"
            && dependency.name == "chrono"
            && dependency.features == ["std"]
            && !dependency.uses_default_features;
        // These exact tools describe IEC104 octets/enums; they do not own I/O or protocol services.
        let reviewed_fields = package.name == "ng-proto-iec104"
            && package
                .manifest_path
                .ends_with("ng-gateway-protocols/iec104/Cargo.toml")
            && dependency.features.is_empty()
            && match dependency.name.as_str() {
                "bitfield-struct" => dependency.req == "=0.13.0",
                "num_enum" => dependency.req == "=0.7.6" && !dependency.uses_default_features,
                _ => false,
            };
        ensure!(matches!(dependency.name.as_str(), "bytes" | "thiserror") || reviewed_xml || reviewed_calendar || reviewed_fields,
            "Protocol package {} depends on unreviewed production infrastructure {} (SDK, runtime, transport and IEC implementation dependencies belong outside the kernel)", package.name, dependency.name);
    }
    ensure!(
        package.targets.iter().all(|target| target
            .kind
            .iter()
            .all(|kind| matches!(kind.as_str(), "lib" | "test" | "bench" | "example"))
            && target
                .crate_types
                .iter()
                .all(|kind| matches!(kind.as_str(), "lib" | "rlib" | "bin"))),
        "Protocol package {} cannot be a driver cdylib, executable or custom build target",
        package.name
    );
    verify_pure_library_safety(package)?;
    inspect_module_boundary(package, false)
}

fn verify_pure_library_safety(package: &Member) -> AnyhowResult<()> {
    let entry = package
        .targets
        .iter()
        .find(|target| target.kind == ["lib"])
        .context("Protocol kernel has no Cargo library entrypoint")?;
    let input = fs::read_to_string(&entry.src_path)
        .with_context(|| format!("Read {}", entry.src_path.display()))?;
    let source = syn::parse_file(&input)?;
    for attribute in &source.attrs {
        if attribute.path().is_ident("forbid") {
            let lints =
                attribute.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
            if lints
                .iter()
                .any(|lint| matches!(lint, Meta::Path(path) if path.is_ident("unsafe_code")))
            {
                return Ok(());
            }
        }
    }
    anyhow::bail!(
        "Pure protocol kernel {} must declare crate-level forbid(unsafe_code) in {}",
        package.name,
        entry.src_path.display()
    )
}

fn require_extraction(
    root: &Path,
    workspace: &Workspace,
    kernel: &Member,
    driver: &str,
) -> AnyhowResult<()> {
    let driver_root = root.join("ng-gateway-southward");
    let package = workspace
        .members()
        .find(|package| package.name == driver && package.manifest_path.starts_with(&driver_root))
        .with_context(|| {
            format!("Required driver {driver} is missing from the southward workspace")
        })?;
    ensure!(
        package.dependencies.iter().any(|dependency| {
            dependency.kind.is_none()
                && dependency.target.is_none()
                && !dependency.optional
                && dependency.name == kernel.name
                && dependency.path.as_deref() == Some(kernel.root())
        }),
        "Driver {driver} requires an unconditional normal dependency on workspace kernel {} at {}",
        kernel.name,
        kernel.root().display()
    );
    Ok(())
}

/// Inspect authored Rust modules rather than matching comments, strings or imported SDK paths.
fn inspect_module_boundary(package: &Member, driver: bool) -> AnyhowResult<()> {
    let source = package
        .manifest_path
        .parent()
        .context("manifest has no parent")?
        .join("src");
    if driver {
        ensure!(
            !source.join("protocol").exists() && !source.join("protocol.rs").exists(),
            "{} retains a legacy src/protocol module after acquiring a native kernel",
            package.name
        );
    }
    let mut pending = vec![source];
    let mut files = Vec::new();
    while let Some(directory) = pending.pop() {
        for entry in
            fs::read_dir(&directory).with_context(|| format!("read {}", directory.display()))?
        {
            let entry = entry?;
            let kind = entry.file_type()?;
            ensure!(
                !kind.is_symlink(),
                "authored protocol module cannot be a symlink: {}",
                entry.path().display()
            );
            if kind.is_dir() {
                pending.push(entry.path());
            } else if entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "rs")
            {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    ensure!(
        !files.is_empty(),
        "{} has no inspected Rust sources",
        package.name
    );
    for file in files {
        let input = fs::read_to_string(&file)?;
        let syntax =
            syn::parse_file(&input).with_context(|| format!("parse {}", file.display()))?;
        let mut policy = ModulePolicy {
            driver,
            violations: Vec::new(),
        };
        policy.visit_file(&syntax);
        ensure!(
            policy.violations.is_empty(),
            "{}: {}",
            file.display(),
            policy.violations.join("; ")
        );
    }
    Ok(())
}

/// This narrow source gate enforces module/export ownership, not runtime behavior or all foundation rules.
struct ModulePolicy {
    driver: bool,
    violations: Vec<&'static str>,
}

impl<'ast> Visit<'ast> for ModulePolicy {
    fn visit_item_mod(&mut self, item: &'ast ItemMod) {
        if self.driver && item.ident == "protocol" {
            self.violations.push(
                "extracted driver must name the actual adapter owner, not define mod protocol",
            );
        }
        visit::visit_item_mod(self, item);
    }

    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        if !matches!(item.vis, Visibility::Inherited) {
            self.violations.push(
                "protocol kernels and extracted drivers cannot retain compatibility re-exports",
            );
        }
        visit::visit_item_use(self, item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result as AnyhowResult;
    use serde_json::Value;
    use std::{
        env,
        process::{self, Command},
        sync::atomic::{AtomicU64, Ordering},
    };

    /// Cargo declarations admit only the observed MMS archive dependency boundary.
    #[test]
    fn reviewed_mms_archive_scope() -> AnyhowResult<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .context("Missing Gateway workspace root")?;
        let metadata = Workspace::load(root)?;
        let engine = root.join("ng-gateway-engineering");
        let adapter = metadata
            .members()
            .find(|member| member.name == "ng-engineering-iec61850")
            .context("Missing IEC 61850 engineering adapter")?;
        let kernel = metadata
            .members()
            .find(|member| member.name == "ng-proto-iec61850")
            .context("Missing IEC 61850 protocol kernel")?;
        let archive = ["serde", "serde_json"];
        for name in archive {
            let declared = adapter
                .dependencies
                .iter()
                .find(|dependency| dependency.name == name)
                .context("Missing authored archive dependency")?;
            assert!(reviewed_mms_archive_dependency(adapter, &engine, declared));
            assert!(!reviewed_mms_archive_dependency(kernel, &engine, declared));
        }
        let overview = inspect(root, &metadata)?;
        assert!(overview.engineering_adapters.contains(&adapter.name));

        let serde_json = serde_json::json!({
            "name": "serde_json",
            "source": "registry+https://github.com/rust-lang/crates.io-index",
            "req": "^1",
            "kind": null,
            "rename": null,
            "optional": false,
            "uses_default_features": true,
            "features": ["raw_value"],
            "target": null,
            "path": null,
        });
        let declared = serde_json::from_value(serde_json.clone())?;
        assert!(reviewed_mms_archive_dependency(adapter, &engine, &declared));
        let other_manifest = serde_json::json!({
            "id": "alternate-engineering-adapter",
            "version":adapter.version,"features":adapter.features,
            "name": "ng-engineering-iec61850",
            "manifest_path": engine.join("unreviewed/Cargo.toml"),
            "dependencies": [],
            "targets": [],
        });
        let other = serde_json::from_value(other_manifest)?;
        assert!(!reviewed_mms_archive_dependency(&other, &engine, &declared));
        for (field, value) in [
            ("name", serde_json::json!("serde_core")),
            (
                "source",
                serde_json::json!("registry+https://example.invalid/index"),
            ),
            ("kind", serde_json::json!("build")),
            ("rename", serde_json::json!("archive_json")),
            ("optional", serde_json::json!(true)),
            ("uses_default_features", serde_json::json!(false)),
            ("features", serde_json::json!([])),
            (
                "features",
                serde_json::json!(["raw_value", "preserve_order"]),
            ),
            ("target", serde_json::json!("cfg(unix)")),
            ("path", serde_json::json!("/other/vendor/serde_json")),
        ] {
            let mut changed = serde_json.clone();
            changed[field] = value;
            let dependency = serde_json::from_value(changed)?;
            assert!(
                !reviewed_mms_archive_dependency(adapter, &engine, &dependency),
                "accepted changed archive input {field}"
            );
        }
        Ok(())
    }

    #[test]
    fn required_kernel_must_belong_to_its_driver() -> AnyhowResult<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .context("Missing Gateway workspace root")?;
        let workspace = Workspace::load(root)?;
        let kernel = workspace
            .members()
            .find(|package| package.name == "ng-proto-s7")
            .context("Missing S7 kernel")?;
        require_extraction(root, &workspace, kernel, "ng-driver-s7")?;
        let error = require_extraction(root, &workspace, kernel, "ng-driver-opcua")
            .err()
            .context("Unrelated driver accepted the required S7 kernel")?;
        assert!(error
            .to_string()
            .contains("ng-driver-opcua requires an unconditional normal dependency on workspace kernel ng-proto-s7"));
        Ok(())
    }

    static NEXT_BOUNDARY_FIXTURE: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn forbid_covers_macro_output() -> AnyhowResult<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("kernel_macro.rs");
        fs::write(
            &source,
            include_bytes!("../tests/fixtures/policy/RS007/kernel_macros/source.rs"),
        )?;
        let output = Command::new("rustc")
            .args([
                "--edition=2024",
                "--crate-type=lib",
                "--emit=metadata",
                "--error-format=json",
            ])
            .arg(&source)
            .arg("-o")
            .arg(directory.path().join("kernel_macro.rmeta"))
            .output()?;
        ensure!(
            output.status.code() == Some(1),
            "Expected the Rust compiler to reject unsafe macro code"
        );
        let stderr = String::from_utf8(output.stderr)?;
        let events = stderr
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        assert!(
            events.iter().any(|event| {
                event["level"] == "error"
                    && event["code"]["code"] == "unsafe_code"
                    && event["spans"].as_array().is_some_and(|spans| {
                        spans
                            .iter()
                            .any(|span| span["is_primary"] == true && span["expansion"].is_object())
                    })
            }),
            "{stderr}"
        );
        Ok(())
    }

    /// Real Cargo metadata and authored AST enforce the exact owner/version/feature boundary.
    #[test]
    fn reviewed_iec104_fields_pass_without_admitting_runtime_or_source_escapes() -> AnyhowResult<()>
    {
        let root = env::temp_dir().join(format!(
            "ng-protocol-field-gate-{}-{}",
            process::id(),
            NEXT_BOUNDARY_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root)?;
        let root = root.canonicalize()?;
        let result: AnyhowResult<()> = (|| {
            fs::write(
                root.join("Cargo.toml"),
                "[workspace]\nmembers = [\"ng-gateway-protocols/iec104\"]\nresolver = \"2\"\n",
            )?;
            let protocol = root.join("ng-gateway-protocols/iec104");
            fs::create_dir_all(protocol.join("src"))?;
            for (name, version) in [
                ("bitfield-struct", "0.13.0"),
                ("num_enum", "0.7.6"),
                ("tokio", "1.99.0"),
            ] {
                let tool = root.join("tools").join(name);
                fs::create_dir_all(tool.join("src"))?;
                fs::write(tool.join("Cargo.toml"), format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n[features]\ndefault = []\nstd = []\n"))?;
                fs::write(tool.join("src/lib.rs"), "#![forbid(unsafe_code)]\n")?;
            }
            let valid = "[dependencies]\nbitfield-struct = { version = \"=0.13.0\", path = \"../../tools/bitfield-struct\" }\nnum_enum = { version = \"=0.7.6\", path = \"../../tools/num_enum\", default-features = false }\n";
            let manifest = |name: &str, dependencies: &str| {
                fs::write(protocol.join("Cargo.toml"), format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2021\"\n{dependencies}"))
            };
            fs::write(
                protocol.join("src/lib.rs"),
                "#![forbid(unsafe_code)]\npub struct Raw(u8);\n",
            )?;
            let verify_fixture = || {
                let workspace = Workspace::load(&root)?;
                let package = workspace
                    .members()
                    .find(|package| package.root() == protocol)
                    .context("Cargo fixture kernel is missing")?;
                inspect_kernel(package)
            };
            manifest("ng-proto-iec104", valid)?;
            verify_fixture()?;
            fs::write(
                protocol.join("src/lib.rs"),
                "#![deny(unsafe_code)]\npub struct Raw(u8);\n",
            )?;
            let error = verify_fixture()
                .err()
                .context("Lowerable crate safety was accepted")?;
            ensure!(
                error
                    .to_string()
                    .contains("must declare crate-level forbid(unsafe_code)"),
                "{error}"
            );
            fs::write(
                protocol.join("src/lib.rs"),
                "#![forbid(unsafe_code)]\npub struct Raw(u8);\n",
            )?;
            for (owner, dependencies, expected) in [
                ("ng-proto-s7", valid.to_owned(), "unreviewed production infrastructure"),
                ("ng-proto-iec104", valid.replace("default-features = false", "default-features = true"), "unreviewed production infrastructure"),
                ("ng-proto-iec104", valid.replace("default-features = false", "default-features = false, features = [\"std\"]"), "unreviewed production infrastructure"),
                ("ng-proto-iec104", format!("{valid}tokio = {{ version = \"=1.99.0\", path = \"../../tools/tokio\" }}\n"), "unreviewed production infrastructure"),
                ("ng-proto-iec104", "[build-dependencies]\nbitfield-struct = { version = \"=0.13.0\", path = \"../../tools/bitfield-struct\" }\n".to_owned(), "build script dependency"),
            ] {
                manifest(owner, &dependencies)?;
                let error = verify_fixture().err().context("forbidden Cargo boundary was accepted")?;
                ensure!(error.to_string().contains(expected), "{error}");
            }
            let tool_manifest = root.join("tools/bitfield-struct/Cargo.toml");
            let original = fs::read_to_string(&tool_manifest)?;
            fs::write(&tool_manifest, original.replace("0.13.0", "0.13.1"))?;
            manifest("ng-proto-iec104", &valid.replace("=0.13.0", "=0.13.1"))?;
            let error = verify_fixture()
                .err()
                .context("unreviewed field-tool version was accepted")?;
            ensure!(
                error
                    .to_string()
                    .contains("unreviewed production infrastructure"),
                "{error}"
            );
            fs::write(&tool_manifest, original)?;
            manifest("ng-proto-iec104", valid)?;
            fs::write(
                protocol.join("src/lib.rs"),
                "#![forbid(unsafe_code)]\npub use old::Frame;\n",
            )?;
            let error = verify_fixture()
                .err()
                .context("compatibility re-export was accepted")?;
            ensure!(
                error.to_string().contains("compatibility re-exports"),
                "{error}"
            );
            Ok(())
        })();
        match result {
            Ok(()) => {
                fs::remove_dir_all(&root).context("Failed to remove owned Cargo boundary fixture")
            }
            Err(error) => Err(error.context(format!(
                "Cargo boundary fixture retained at {}",
                root.display()
            ))),
        }
    }

    /// The reviewed generator stays usable while identity, dependency and target escapes fail.
    #[test]
    fn source_artifact_generator_keeps_a_separate_closed_boundary() -> AnyhowResult<()> {
        let root = Path::new("/workspace/ng-gateway-engineering");
        let fixture = serde_json::json!({
            "id": "path+file:///workspace/ng-gateway-engineering/opcua-codegen#test",
            "name": "ng-gateway-opcua-codegen",
            "version":"1.0.0","features":{},
            "manifest_path": root.join("opcua-codegen/Cargo.toml"),
            "dependencies": [
                {"name": "async-opcua-codegen", "req": "*", "kind": null,
                 "features": [], "uses_default_features": true, "optional": false},
                {"name": "ng-gateway-runtime", "req": "*", "kind": null,
                 "features": [], "uses_default_features": true, "optional": false}
            ],
            "targets": [
                {"name":"ng_gateway_opcua_codegen","edition":"2021","test":true,"doctest":true,"kind": ["lib"], "crate_types": ["lib"], "src_path": "src/lib.rs"},
                {"name":"ng-gateway-opcua-codegen","edition":"2021","test":true,"doctest":false,"kind": ["bin"], "crate_types": ["bin"], "src_path": "src/main.rs"}
            ]
        });
        let accepted: Member = serde_json::from_value(fixture.clone())?;
        verify_codegen_boundary(&accepted, root)?;
        for (field, value, diagnostic) in [
            (
                "name",
                serde_json::json!("ng-engineering-other"),
                "reviewed package",
            ),
            (
                "manifest_path",
                serde_json::json!(root.join("other/Cargo.toml")),
                "reviewed package",
            ),
            (
                "dependencies",
                serde_json::json!([{"name": "ng-gateway-sdk", "req": "*", "kind": null,
                "features": [], "uses_default_features": true, "optional": false}]),
                "forbidden dependency",
            ),
            (
                "dependencies",
                serde_json::json!([{"name": "async-opcua-codegen", "req": "*", "kind": "build",
                "features": [], "uses_default_features": true, "optional": false}]),
                "forbidden dependency",
            ),
            (
                "targets",
                serde_json::json!([{"name":"ng_gateway_opcua_codegen","edition":"2021","test":false,"doctest":false,"kind": ["cdylib"], "crate_types": ["cdylib"], "src_path": "src/lib.rs"}]),
                "library/CLI boundary",
            ),
            (
                "targets",
                serde_json::json!([{"name":"build-script-build","edition":"2021","test":false,"doctest":false,"kind": ["custom-build"], "crate_types": ["bin"], "src_path": "build.rs"}]),
                "library/CLI boundary",
            ),
        ] {
            let mut candidate = fixture.clone();
            candidate[field] = value;
            let candidate: Member = serde_json::from_value(candidate)?;
            let error = verify_codegen_boundary(&candidate, root)
                .err()
                .context("unreviewed generation boundary was accepted")?;
            ensure!(error.to_string().contains(diagnostic), "{error}");
        }
        Ok(())
    }

    /// SDK supervision imports and documented examples are not legacy module declarations.
    #[test]
    fn native_adapter_owner_and_real_namespace_imports_pass() -> AnyhowResult<()> {
        let syntax = syn::parse_file(
            r#"
            mod connection { use ng_gateway_sdk::supervision::protocol::Session; }
            const EXAMPLE: &str = "pub mod protocol; pub use old::*;";
        "#,
        )?;
        let mut policy = ModulePolicy {
            driver: true,
            violations: Vec::new(),
        };
        policy.visit_file(&syntax);
        ensure!(policy.violations.is_empty());
        Ok(())
    }

    /// Inline nesting, cfg and restricted visibility cannot hide the obsolete namespace/export.
    #[test]
    fn legacy_protocol_and_every_visibility_reexport_fail() -> AnyhowResult<()> {
        for input in [
            "mod protocol {}",
            "#[cfg(any())] mod nested { mod protocol {} }",
            "pub use ng_proto_mc::frame::Format;",
            "pub(crate) use old::Session;",
        ] {
            let syntax = syn::parse_file(input)?;
            let mut policy = ModulePolicy {
                driver: true,
                violations: Vec::new(),
            };
            policy.visit_file(&syntax);
            ensure!(
                !policy.violations.is_empty(),
                "unchecked forbidden source: {input}"
            );
        }
        Ok(())
    }
}
