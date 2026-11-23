//! Check the declared boundary of audited protocol libraries using Cargo's resolved metadata.

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use syn::{visit::Visit, ItemMod, ItemUse, Visibility};

#[derive(Deserialize)]
pub(super) struct Metadata {
    packages: Vec<Package>,
}

impl Metadata {
    /// Inspect the workspace packages without building dependencies or applying features.
    pub(super) fn workspace(root: &Path) -> Result<Self> {
        let output = Command::new("cargo")
            .args([
                "metadata",
                "--format-version=1",
                "--no-deps",
                "--all-features",
            ])
            .current_dir(root)
            .output()
            .context("Failed to inspect Cargo workspace")?;
        ensure!(
            output.status.success(),
            "Cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).context("Invalid Cargo workspace metadata")
    }

    /// Package roots owned by the gateway.
    pub(super) fn owned_package_roots(&self) -> impl Iterator<Item = &Path> {
        self.packages
            .iter()
            .filter(|package| package.name.starts_with("ng-"))
            .filter_map(|package| package.manifest_path.parent())
    }

    /// Production Rust sources in the first-party packages.
    pub(super) fn owned_rust_sources(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.owned_package_roots()
            .map(|folder| folder.join("src"))
            .filter(|source| source.is_dir())
    }

    /// Integration target source paths paired with their declared package test directory.
    pub(super) fn owned_test_targets(&self) -> impl Iterator<Item = (PathBuf, &Path)> + '_ {
        self.packages
            .iter()
            .filter(|package| package.name.starts_with("ng-"))
            .filter_map(|package| Some((package, package.manifest_path.parent()?.join("tests"))))
            .flat_map(|(package, tests)| {
                package
                    .targets
                    .iter()
                    .filter(|target| target.kind.iter().any(|kind| kind == "test"))
                    .map(move |target| (tests.clone(), target.src_path.as_path()))
            })
    }

    /// Packages exposing test fixtures to a production or build dependency graph.
    pub(super) fn test_support_runtime_consumers(&self) -> impl Iterator<Item = &str> {
        self.packages
            .iter()
            .filter(|package| {
                package.dependencies.iter().any(|dep| {
                    dep.name == "ng-gateway-test-support" && dep.kind.as_deref() != Some("dev")
                })
            })
            .map(|package| package.name.as_str())
    }
}

#[derive(Deserialize)]
struct Package {
    name: String,
    manifest_path: PathBuf,
    dependencies: Vec<Dependency>,
    targets: Vec<Target>,
}

impl Package {
    /// Keep the approved source-artifact producer distinct from runtime engineering adapters.
    fn verify_codegen_boundary(&self, engineering_root: &Path) -> Result<()> {
        ensure!(
            self.name == "ng-gateway-opcua-codegen"
                && self.manifest_path == engineering_root.join("opcua-codegen/Cargo.toml"),
            "Generation tool {} must use its reviewed package and manifest identity",
            self.name
        );
        for dependency in self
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
                self.name,
                dependency.name
            );
        }
        ensure!(
            self.targets.iter().any(|target| target.kind == ["lib"])
                && self.targets.iter().any(|target| target.kind == ["bin"])
                && self.targets.iter().all(|target| target
                    .kind
                    .iter()
                    .all(|kind| matches!(kind.as_str(), "lib" | "bin" | "test"))
                    && target
                        .crate_types
                        .iter()
                        .all(|kind| matches!(kind.as_str(), "lib" | "rlib" | "bin"))),
            "Generation tool {} must retain its library/CLI boundary without a loadable driver or build script",
            self.name
        );
        Ok(())
    }
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    req: String,
    kind: Option<String>,
    features: Vec<String>,
    uses_default_features: bool,
}

#[derive(Deserialize)]
struct Target {
    kind: Vec<String>,
    crate_types: Vec<String>,
    src_path: PathBuf,
}

pub(super) fn check(root: &Path) -> Result<()> {
    let root = root
        .canonicalize()
        .context("Failed to resolve protocol workspace root")?;
    let metadata = Metadata::workspace(&root)?;
    let protocol_root = root.join("ng-gateway-protocols");
    let kernel_names: HashSet<_> = metadata
        .packages
        .iter()
        .filter(|package| package.manifest_path.starts_with(&protocol_root))
        .map(|package| package.name.as_str())
        .collect();
    let mut count = 0;
    for package in metadata
        .packages
        .iter()
        .filter(|package| package.manifest_path.starts_with(&protocol_root))
    {
        count += 1;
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
        println!("Protocol boundary verified: {}", package.name);
        inspect_module_boundary(package, false)?;
    }
    let southward_root = root.join("ng-gateway-southward");
    for package in metadata.packages.iter().filter(|package| {
        package.manifest_path.starts_with(&southward_root)
            && package.dependencies.iter().any(|dependency| {
                dependency.kind.is_none() && kernel_names.contains(dependency.name.as_str())
            })
    }) {
        inspect_module_boundary(package, true)?;
        println!(
            "Extracted driver module ownership verified: {}",
            package.name
        );
    }
    let engineering_root = root.join("ng-gateway-engineering");
    for package in metadata
        .packages
        .iter()
        .filter(|package| package.manifest_path.starts_with(&engineering_root))
    {
        if package.name == "ng-gateway-opcua-codegen"
            || package.manifest_path == engineering_root.join("opcua-codegen/Cargo.toml")
        {
            package.verify_codegen_boundary(&engineering_root)?;
            println!(
                "Engineering generation tool boundary verified: {}",
                package.name
            );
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
                    && matches!(
                        dependency.name.as_str(),
                        "ng-gateway-sdk" | "ng-proto-iec61850"
                    ),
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
        println!("Engineering adapter boundary verified: {}", package.name);
    }
    ensure!(count > 0, "No protocol kernel packages were inspected");
    Ok(())
}

/// Inspect authored Rust modules rather than matching comments, strings or imported SDK paths.
fn inspect_module_boundary(package: &Package, driver: bool) -> Result<()> {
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

/// This narrow source gate enforces module/export ownership, not runtime behavior or all P01 rules.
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
        syn::visit::visit_item_mod(self, item);
    }

    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        if !matches!(item.vis, Visibility::Inherited) {
            self.violations.push(
                "protocol kernels and extracted drivers cannot retain compatibility re-exports",
            );
        }
        syn::visit::visit_item_use(self, item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        env,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_BOUNDARY_FIXTURE: AtomicU64 = AtomicU64::new(0);

    /// Real Cargo metadata and authored AST enforce the exact owner/version/feature boundary.
    #[test]
    fn reviewed_iec104_fields_pass_without_admitting_runtime_or_source_escapes() -> Result<()> {
        let root = env::temp_dir().join(format!(
            "ng-protocol-field-gate-{}-{}",
            std::process::id(),
            NEXT_BOUNDARY_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root)?;
        let result: Result<()> = (|| {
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
            manifest("ng-proto-iec104", valid)?;
            check(&root)?;
            for (owner, dependencies, expected) in [
                ("ng-proto-s7", valid.to_owned(), "unreviewed production infrastructure"),
                ("ng-proto-iec104", valid.replace("default-features = false", "default-features = true"), "unreviewed production infrastructure"),
                ("ng-proto-iec104", valid.replace("default-features = false", "default-features = false, features = [\"std\"]"), "unreviewed production infrastructure"),
                ("ng-proto-iec104", format!("{valid}tokio = {{ version = \"=1.99.0\", path = \"../../tools/tokio\" }}\n"), "unreviewed production infrastructure"),
                ("ng-proto-iec104", "[build-dependencies]\nbitfield-struct = { version = \"=0.13.0\", path = \"../../tools/bitfield-struct\" }\n".to_owned(), "build script dependency"),
            ] {
                manifest(owner, &dependencies)?;
                let error = check(&root).err().context("forbidden Cargo boundary was accepted")?;
                ensure!(error.to_string().contains(expected), "{error}");
            }
            let tool_manifest = root.join("tools/bitfield-struct/Cargo.toml");
            let original = fs::read_to_string(&tool_manifest)?;
            fs::write(&tool_manifest, original.replace("0.13.0", "0.13.1"))?;
            manifest("ng-proto-iec104", &valid.replace("=0.13.0", "=0.13.1"))?;
            let error = check(&root)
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
            fs::write(protocol.join("src/lib.rs"), "pub use old::Frame;\n")?;
            let error = check(&root)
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
    fn source_artifact_generator_keeps_a_separate_closed_boundary() -> Result<()> {
        let root = Path::new("/workspace/ng-gateway-engineering");
        let fixture = serde_json::json!({
            "name": "ng-gateway-opcua-codegen",
            "manifest_path": root.join("opcua-codegen/Cargo.toml"),
            "dependencies": [
                {"name": "async-opcua-codegen", "req": "*", "kind": null,
                 "features": [], "uses_default_features": true},
                {"name": "ng-gateway-runtime", "req": "*", "kind": null,
                 "features": [], "uses_default_features": true}
            ],
            "targets": [
                {"kind": ["lib"], "crate_types": ["lib"], "src_path": "src/lib.rs"},
                {"kind": ["bin"], "crate_types": ["bin"], "src_path": "src/main.rs"}
            ]
        });
        serde_json::from_value::<Package>(fixture.clone())?.verify_codegen_boundary(root)?;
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
                "features": [], "uses_default_features": true}]),
                "forbidden dependency",
            ),
            (
                "dependencies",
                serde_json::json!([{"name": "async-opcua-codegen", "req": "*", "kind": "build",
                "features": [], "uses_default_features": true}]),
                "forbidden dependency",
            ),
            (
                "targets",
                serde_json::json!([{"kind": ["cdylib"], "crate_types": ["cdylib"], "src_path": "src/lib.rs"}]),
                "library/CLI boundary",
            ),
            (
                "targets",
                serde_json::json!([{"kind": ["custom-build"], "crate_types": ["bin"], "src_path": "build.rs"}]),
                "library/CLI boundary",
            ),
        ] {
            let mut candidate = fixture.clone();
            candidate[field] = value;
            let error = serde_json::from_value::<Package>(candidate)?
                .verify_codegen_boundary(root)
                .err()
                .context("unreviewed generation boundary was accepted")?;
            ensure!(error.to_string().contains(diagnostic), "{error}");
        }
        Ok(())
    }

    /// SDK supervision imports and documented examples are not legacy module declarations.
    #[test]
    fn native_adapter_owner_and_real_namespace_imports_pass() -> Result<()> {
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
    fn legacy_protocol_and_every_visibility_reexport_fail() -> Result<()> {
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
