//! Check Cargo-resolved runtime dependencies against each package's role.

use super::Severity;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::{
    collections::{btree_map::Entry, BTreeMap, BTreeSet, VecDeque},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

const PURE_LAYERS: [&str; 4] = [
    "ng-gateway-error",
    "ng-gateway-models",
    "ng-gateway-contracts",
    "ng-gateway-plugin-wire",
];
const HOST_DOMAIN: &str = "ng-gateway-domain";
const TOOL: &str = "ng-gateway-xtask";
const PEER: &str = "ng-gateway-verification-peer";
const BENCH: &str = "ng-gateway-bench";
const DEVICE_LABEL: &str = "ng-gateway-device-label";
const PUBLIC_LAYERS: [&str; 4] = [
    "ng-gateway-error",
    "ng-gateway-models",
    "ng-gateway-plugin-wire",
    "ng-gateway-sdk",
];
pub(super) const PLATFORMS: [&str; 4] = [
    "aarch64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-gnu",
];
const STORAGE_TYPE_PACKAGES: &[&str] = &[
    "ng-gateway-repository",
    "ng-gateway-storage",
    "sea-orm",
    "sea-query",
    "sqlx",
    "sqlx-core",
    "sqlx-sqlite",
];
const RUNTIME_TYPE_PACKAGES: &[&str] = &[
    "actix-http",
    "actix-web",
    "ng-gateway-common",
    "ng-gateway-core",
    "ng-gateway-native",
    "ng-gateway-runtime",
    "ng-gateway-web",
    "tokio",
    "tokio-util",
];
pub(super) const CRATES_IO_SOURCE: &str = "registry+https://github.com/rust-lang/crates.io-index";
const RUNTIME_DEPENDENCIES: &[&str] = &[
    "actix-http",
    "actix-web",
    "ng-gateway-core",
    "ng-gateway-native",
    "ng-gateway-repository",
    "ng-gateway-runtime",
    "ng-gateway-sdk",
    "ng-gateway-storage",
    "ng-gateway-web",
    "sea-orm",
    "sea-query",
    "sqlx",
    "sqlx-core",
    "sqlx-sqlite",
    "tokio",
    "tokio-util",
];
const HOST_DOMAIN_RUNTIME: &[&str] = &[
    "ng-gateway-runtime",
    "ng-gateway-sdk",
    "tokio",
    "tokio-util",
];
const WEB_INTERNAL_DEPENDENCIES: &[&str] = &[
    "ng-gateway-core",
    "ng-gateway-native",
    "ng-gateway-repository",
    "ng-gateway-storage",
    "sea-orm",
    "sea-query",
    "sqlx",
    "sqlx-core",
    "sqlx-sqlite",
];

#[derive(Deserialize)]
struct Metadata {
    workspace_root: PathBuf,
    workspace_members: Vec<String>,
    packages: Vec<Package>,
    resolve: Resolution,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    version: String,
    manifest_path: PathBuf,
    source: Option<String>,
    publish: Option<Vec<String>>,
    features: BTreeMap<String, Vec<String>>,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Target {
    kind: Vec<String>,
    src_path: PathBuf,
}

#[derive(Deserialize)]
struct Resolution {
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
    features: Vec<String>,
    deps: Vec<Edge>,
}

#[derive(Deserialize)]
struct Edge {
    name: String,
    pkg: String,
    dep_kinds: Vec<DependencyKind>,
}

#[derive(Deserialize)]
struct DependencyKind {
    kind: Option<String>,
    target: Option<String>,
}

struct Graph {
    root: PathBuf,
    members: BTreeSet<String>,
    packages: BTreeMap<String, Package>,
    nodes: BTreeMap<String, Node>,
}

type ExternRoots = BTreeMap<PathBuf, BTreeMap<String, BTreeSet<PathBuf>>>;

#[derive(Serialize)]
pub(super) struct Report {
    host_platform: String,
    pub(super) missing_public_layers: Vec<&'static str>,
    pub(super) layers_not_enabled_for_crates_io: Vec<String>,
    platforms: Vec<PlatformReport>,
    storage_type_owners: BTreeMap<PathBuf, String>,
    runtime_type_owners: BTreeMap<PathBuf, String>,
    private_local_type_owners: BTreeMap<PathBuf, String>,
    #[serde(skip)]
    host_normal_externs: ExternRoots,
    #[serde(skip)]
    pub(super) serde_codec_roots: BTreeSet<PathBuf>,
    #[serde(skip)]
    pub(super) serde_derive_roots: BTreeSet<PathBuf>,
    #[serde(skip)]
    pub(super) vendor_packages: BTreeMap<PathBuf, (String, String)>,
}

/// One Cargo resolution and the two dependency roles exercised in it.
#[derive(Serialize)]
struct PlatformReport {
    platform: String,
    feature_selection: &'static str,
    feature_requests: Vec<String>,
    target_runtime: Vec<Finding>,
    publication_build: Vec<Finding>,
    web_transport: Vec<Finding>,
    static_tooling: Vec<Finding>,
}

#[derive(Serialize)]
struct Finding {
    rule_id: &'static str,
    severity: Severity,
    package: String,
    forbidden_dependency: String,
    dependency_path: Vec<Step>,
}

#[derive(Serialize)]
struct Step {
    from_package_id: String,
    to_package_id: String,
    to_package: String,
    extern_name: String,
    resolved_features: Vec<String>,
    dependency_kinds: Vec<SelectedKind>,
    proc_macro: bool,
}

#[derive(Ord, PartialOrd, Eq, PartialEq, Serialize)]
struct SelectedKind {
    kind: &'static str,
    target: Option<String>,
}

#[derive(Clone, Copy)]
enum Closure {
    TargetRuntime,
    PublicationBuild,
}

impl Closure {
    fn includes(self, dependency: &DependencyKind) -> bool {
        dependency.kind.is_none()
            || matches!(self, Self::PublicationBuild) && dependency.kind.as_deref() == Some("build")
    }
}

pub(super) fn is_pure_layer(package: &str) -> bool {
    PURE_LAYERS.contains(&package)
}

/// Inspect default and explicit non-benchmark Cargo feature requests on each platform.
pub(super) fn inspect(root: &Path) -> AnyhowResult<Report> {
    let host_platform = host_platform(root)?;
    let mut missing_public_layers = Vec::new();
    let mut layers_not_enabled_for_crates_io = Vec::new();
    let mut platforms = Vec::with_capacity(2 * PLATFORMS.len());
    let mut feature_requests = Vec::new();
    let mut storage_type_owners = BTreeMap::new();
    let mut runtime_type_owners = BTreeMap::new();
    let mut private_local_type_owners = BTreeMap::new();
    let mut host_normal_externs = BTreeMap::new();
    let mut serde_codec_roots = BTreeSet::new();
    let mut serde_derive_roots = BTreeSet::new();
    let mut vendor_packages = BTreeMap::new();
    for platform in PLATFORMS {
        let graph = Graph::load(root, platform, &[])?;
        graph.record_vendor_packages(&mut vendor_packages)?;
        if platform == host_platform {
            host_normal_externs = graph.normal_externs();
            serde_codec_roots = graph.registry_targets("serde_json", "lib");
            serde_derive_roots = graph.registry_targets("serde_derive", "proc-macro");
        }
        let actual = graph.public_layers();
        let missing: Vec<_> = PUBLIC_LAYERS
            .into_iter()
            .filter(|name| !actual.contains_key(name))
            .collect();
        let disabled: Vec<_> = actual
            .values()
            .filter(|package| {
                package.publish.as_ref().is_some_and(|registries| {
                    !registries.iter().any(|registry| registry == "crates-io")
                })
            })
            .map(|package| package.name.clone())
            .collect();
        if platforms.is_empty() {
            missing_public_layers = missing;
            layers_not_enabled_for_crates_io = disabled;
            feature_requests = graph.non_benchmark_features();
        } else {
            ensure!(
                missing == missing_public_layers && disabled == layers_not_enabled_for_crates_io,
                "Cargo reported different public package declarations across platforms"
            );
        }
        platforms.push(graph.report(platform, "workspace_default_metadata", &[])?);
        storage_type_owners.extend(
            graph.type_owners(|package| STORAGE_TYPE_PACKAGES.contains(&package.name.as_str())),
        );
        runtime_type_owners.extend(
            graph.type_owners(|package| RUNTIME_TYPE_PACKAGES.contains(&package.name.as_str())),
        );
        private_local_type_owners
            .extend(graph.type_owners(|package| graph.is_private_local_dependency(package)));
        let features: Vec<_> = feature_requests.iter().map(String::as_str).collect();
        let configured = Graph::load(root, platform, &features)?;
        configured.record_vendor_packages(&mut vendor_packages)?;
        storage_type_owners.extend(
            configured
                .type_owners(|package| STORAGE_TYPE_PACKAGES.contains(&package.name.as_str())),
        );
        runtime_type_owners.extend(
            configured
                .type_owners(|package| RUNTIME_TYPE_PACKAGES.contains(&package.name.as_str())),
        );
        private_local_type_owners.extend(
            configured.type_owners(|package| configured.is_private_local_dependency(package)),
        );
        platforms.push(configured.report(
            platform,
            "workspace_non_benchmark_feature_requests",
            &feature_requests,
        )?);
    }
    Ok(Report {
        host_platform,
        missing_public_layers,
        layers_not_enabled_for_crates_io,
        platforms,
        storage_type_owners,
        runtime_type_owners,
        private_local_type_owners,
        host_normal_externs,
        serde_codec_roots,
        serde_derive_roots,
        vendor_packages,
    })
}

fn host_platform(root: &Path) -> AnyhowResult<String> {
    let output = Command::new("rustc")
        .arg("-vV")
        .current_dir(root)
        .output()?;
    ensure!(
        output.status.success(),
        "Read the pinned compiler's host target"
    );
    let text = String::from_utf8(output.stdout)?;
    text.lines()
        .find_map(|line| line.strip_prefix("host: "))
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
        .context("Compiler host target is missing")
}

impl Graph {
    /// Record each locally vendored package selected by the current Cargo resolution.
    fn record_vendor_packages(
        &self,
        observed: &mut BTreeMap<PathBuf, (String, String)>,
    ) -> AnyhowResult<()> {
        let vendor = self.root.join("third-party");
        for package in self
            .packages
            .values()
            .filter(|package| self.nodes.contains_key(&package.id))
        {
            let Ok(manifest) = package.manifest_path.strip_prefix(&vendor) else {
                continue;
            };
            let directory = manifest
                .parent()
                .context("Vendor manifest has no directory")?;
            ensure!(
                package.source.is_none(),
                "Vendor package selected a remote Cargo source"
            );
            let identity = (package.name.clone(), package.version.clone());
            let old = observed.insert(directory.into(), identity.clone());
            ensure!(
                old.is_none_or(|old| old == identity),
                "Vendor Cargo identity changed across contexts: {}",
                directory.display()
            );
        }
        Ok(())
    }

    fn registry_targets(&self, package: &str, kind: &str) -> BTreeSet<PathBuf> {
        self.packages
            .values()
            .filter(|entry| {
                entry.name == package && entry.source.as_deref() == Some(CRATES_IO_SOURCE)
            })
            .flat_map(|entry| &entry.targets)
            .filter(|target| target.kind.iter().any(|target_kind| target_kind == kind))
            .map(|target| target.src_path.clone())
            .collect()
    }

    fn normal_externs(&self) -> ExternRoots {
        let mut direct = BTreeMap::new();
        for id in &self.members {
            let owner = &self.packages[id];
            let node = &self.nodes[id];
            let mut externs = BTreeMap::<String, BTreeSet<PathBuf>>::new();
            for edge in &node.deps {
                if !edge.dep_kinds.iter().any(|kind| kind.kind.is_none()) {
                    continue;
                }
                let dependency = &self.packages[&edge.pkg];
                let roots = dependency
                    .targets
                    .iter()
                    .filter(|target| {
                        target
                            .kind
                            .iter()
                            .any(|kind| matches!(kind.as_str(), "lib" | "proc-macro"))
                    })
                    .map(|target| target.src_path.clone());
                externs.entry(edge.name.clone()).or_default().extend(roots);
            }
            direct.insert(owner.manifest_path.clone(), externs);
        }
        direct
    }

    fn type_owners<'graph>(
        &'graph self,
        selected: impl Fn(&Package) -> bool + 'graph,
    ) -> impl Iterator<Item = (PathBuf, String)> + 'graph {
        self.packages
            .values()
            .filter(move |package| selected(package))
            .flat_map(|package| {
                package
                    .targets
                    .iter()
                    .filter(|target| target.kind.iter().any(|kind| kind == "lib"))
                    .map(|target| (target.src_path.clone(), package.name.clone()))
            })
    }
    fn report(
        &self,
        platform: &str,
        feature_selection: &'static str,
        requested: &[String],
    ) -> AnyhowResult<PlatformReport> {
        let public_layers = self.public_layers();
        let public: Vec<_> = public_layers.keys().copied().collect();
        let mut target_runtime =
            self.findings("AR001", &PURE_LAYERS, Closure::TargetRuntime, |package| {
                RUNTIME_DEPENDENCIES.contains(&package.name.as_str())
            })?;
        // The private host domain defines application ports and trusted ownership.
        // Their compiled namespaces are inspected separately from its Cargo graph.
        target_runtime.extend(self.findings(
            "AR001",
            &[HOST_DOMAIN],
            Closure::TargetRuntime,
            |package| {
                let name = package.name.as_str();
                RUNTIME_DEPENDENCIES.contains(&name) && !HOST_DOMAIN_RUNTIME.contains(&name)
            },
        )?);
        Ok(PlatformReport {
            platform: platform.to_owned(),
            feature_selection,
            feature_requests: requested.to_vec(),
            target_runtime,
            publication_build: self.findings(
                "AR001",
                &public,
                Closure::PublicationBuild,
                |package| self.is_private_local_dependency(package),
            )?,
            web_transport: self.findings(
                "AR003",
                &["ng-gateway-web"],
                Closure::TargetRuntime,
                |package| WEB_INTERNAL_DEPENDENCIES.contains(&package.name.as_str()),
            )?,
            static_tooling: self.tooling()?,
        })
    }

    /// Resolve static validation and measured execution as separate owners.
    fn tooling(&self) -> AnyhowResult<Vec<Finding>> {
        let mut findings =
            self.findings("AR001", &[TOOL], Closure::PublicationBuild, |package| {
                RUNTIME_DEPENDENCIES.contains(&package.name.as_str())
                    || matches!(package.name.as_str(), BENCH | PEER | DEVICE_LABEL)
            })?;
        let authored = |p: &Package| {
            p.manifest_path
                .strip_prefix(&self.root)
                .is_ok_and(|relative| !relative.starts_with("third-party"))
        };
        let members = self
            .members
            .iter()
            .map(|id| &self.packages[id])
            .filter(|p| authored(p));
        let mut independent = vec![PEER];
        let mut product = Vec::new();
        for package in members {
            match package.name.as_str() {
                TOOL | PEER => {}
                DEVICE_LABEL => independent.push(DEVICE_LABEL),
                name if name.starts_with("ng-") => product.push(name),
                _ => {}
            }
        }
        // A network peer may use an independent runtime, but never the implementation being tested.
        findings.extend(
            self.findings("AR001", &independent, Closure::PublicationBuild, |p| {
                authored(p)
                    || p.name.starts_with("ng-gateway-")
                    || p.name.starts_with("ng-driver-")
                    || p.name.starts_with("ng-plugin-")
                    || p.name.starts_with("ng-proto-")
            })?,
        );
        findings.extend(
            self.findings("AR001", &product, Closure::PublicationBuild, |p| {
                matches!(p.name.as_str(), PEER | TOOL | DEVICE_LABEL | BENCH)
            })?,
        );
        Ok(findings)
    }

    fn non_benchmark_features(&self) -> Vec<String> {
        let mut features: Vec<_> = self
            .members
            .iter()
            .map(|identity| &self.packages[identity])
            .filter(|package| package.name != BENCH)
            .flat_map(|package| {
                package
                    .features
                    .keys()
                    .map(|feature| format!("{}/{feature}", package.name))
            })
            .collect();
        features.sort_unstable();
        features
    }

    fn load(root: &Path, platform: &str, features: &[&str]) -> AnyhowResult<Self> {
        let mut command = Command::new("cargo");
        command.args([
            "metadata",
            "--locked",
            "--offline",
            "--format-version",
            "1",
            "--filter-platform",
            platform,
        ]);
        if !features.is_empty() {
            command.arg("--features").arg(features.join(","));
        }
        let output = command
            .current_dir(root)
            .output()
            .context("Resolve the actual dependency graph")?;
        ensure!(
            output.status.success(),
            "Cargo dependency resolution failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let metadata: Metadata =
            serde_json::from_slice(&output.stdout).context("Decode Cargo dependency resolution")?;
        ensure!(
            metadata.workspace_root == root,
            "Resolved a different Cargo workspace"
        );
        let mut packages = BTreeMap::new();
        for package in metadata.packages {
            ensure!(
                packages.insert(package.id.clone(), package).is_none(),
                "Duplicate resolved Cargo package identity"
            );
        }
        let mut nodes = BTreeMap::new();
        for mut node in metadata.resolve.nodes {
            ensure!(
                packages.contains_key(&node.id),
                "Resolved dependency has no package identity"
            );
            node.features.sort_unstable();
            node.deps
                .sort_unstable_by(|a, b| (&a.pkg, &a.name).cmp(&(&b.pkg, &b.name)));
            ensure!(
                nodes.insert(node.id.clone(), node).is_none(),
                "Duplicate Cargo resolver node"
            );
        }
        let count = metadata.workspace_members.len();
        let members: BTreeSet<_> = metadata.workspace_members.into_iter().collect();
        ensure!(
            count != 0 && members.len() == count && members.iter().all(|id| nodes.contains_key(id)),
            "Cargo resolution omitted or repeated a workspace member"
        );
        for node in nodes.values() {
            ensure!(
                node.deps.iter().all(|edge| {
                    !edge.dep_kinds.is_empty()
                        && nodes.contains_key(&edge.pkg)
                        && edge.dep_kinds.iter().all(|kind| {
                            matches!(kind.kind.as_deref(), None | Some("dev" | "build"))
                        })
                }),
                "Cargo resolution omitted a dependency or returned an unknown dependency kind"
            );
        }
        Ok(Self {
            root: root.to_path_buf(),
            members,
            packages,
            nodes,
        })
    }

    fn public_layers(&self) -> BTreeMap<&str, &Package> {
        self.members
            .iter()
            .filter_map(|id| {
                let package = &self.packages[id];
                PUBLIC_LAYERS
                    .contains(&package.name.as_str())
                    .then_some((package.name.as_str(), package))
            })
            .collect()
    }

    fn is_private_local_dependency(&self, package: &Package) -> bool {
        package
            .manifest_path
            .strip_prefix(&self.root)
            .is_ok_and(|path| !path.starts_with("third-party"))
            && !(PUBLIC_LAYERS.contains(&package.name.as_str())
                && self.members.contains(&package.id))
    }

    fn findings(
        &self,
        rule_id: &'static str,
        layers: &[&str],
        closure: Closure,
        forbidden: impl Fn(&Package) -> bool,
    ) -> AnyhowResult<Vec<Finding>> {
        let mut findings = Vec::new();
        for layer in layers {
            let mut roots = self
                .members
                .iter()
                .filter(|id| self.packages[*id].name == *layer);
            let start = roots
                .next()
                .with_context(|| format!("Required layer {layer} is missing"))?;
            ensure!(
                roots.next().is_none(),
                "Layer {layer} has multiple Cargo identities"
            );
            // Visit each resolved identity once. A shortest deterministic witness per
            // denied package keeps the report bounded even on heavily shared graphs.
            let mut prior = BTreeMap::from([(start.as_str(), None)]);
            let mut pending = VecDeque::from([start.as_str()]);
            while let Some(id) = pending.pop_front() {
                let node = &self.nodes[id];
                for edge in &node.deps {
                    if !edge.dep_kinds.iter().any(|kind| closure.includes(kind))
                        || matches!(closure, Closure::TargetRuntime)
                            && self.packages[&edge.pkg].is_proc_macro()
                    {
                        continue;
                    }
                    if let Entry::Vacant(entry) = prior.entry(edge.pkg.as_str()) {
                        entry.insert(Some((id, edge)));
                        pending.push_back(&edge.pkg);
                    }
                }
            }
            for id in prior.keys().copied().filter(|id| *id != start.as_str()) {
                let package = &self.packages[id];
                if !forbidden(package) {
                    continue;
                }
                let mut cursor = id;
                let mut dependency_path = Vec::new();
                while let Some((from, edge)) = prior[cursor] {
                    let mut targets: Vec<_> = edge
                        .dep_kinds
                        .iter()
                        .filter(|kind| closure.includes(kind))
                        .map(|kind| SelectedKind {
                            kind: if kind.kind.is_none() {
                                "normal"
                            } else {
                                "build"
                            },
                            target: kind.target.clone(),
                        })
                        .collect();
                    targets.sort_unstable();
                    targets.dedup();
                    dependency_path.push(Step {
                        from_package_id: from.to_owned(),
                        to_package_id: cursor.to_owned(),
                        to_package: self.packages[cursor].name.clone(),
                        extern_name: edge.name.clone(),
                        resolved_features: self.nodes[cursor].features.clone(),
                        dependency_kinds: targets,
                        proc_macro: self.packages[cursor].is_proc_macro(),
                    });
                    cursor = from;
                }
                dependency_path.reverse();
                findings.push(Finding {
                    rule_id,
                    severity: Severity::Hard,
                    package: (*layer).to_owned(),
                    forbidden_dependency: package.name.clone(),
                    dependency_path,
                });
            }
        }
        Ok(findings)
    }
}

impl Package {
    fn is_proc_macro(&self) -> bool {
        self.targets
            .iter()
            .any(|target| target.kind.iter().any(|kind| kind == "proc-macro"))
    }
}

impl Report {
    /// Only active diagnostics contribute to the independent family inventory.
    pub(super) fn diagnostics(&self) -> impl Iterator<Item = (&'static str, Severity)> + '_ {
        self.platforms
            .iter()
            .flat_map(|p| {
                [
                    &p.target_runtime,
                    &p.publication_build,
                    &p.web_transport,
                    &p.static_tooling,
                ]
                .into_iter()
                .flatten()
            })
            .map(|row| (row.rule_id, row.severity))
    }

    pub(super) fn is_direct_normal_extern(
        &self,
        manifest: &Path,
        name: &str,
        crate_root: &Path,
    ) -> AnyhowResult<bool> {
        let externs = self
            .host_normal_externs
            .get(manifest)
            .context("Macro consumer has no default host Cargo dependency context")?;
        Ok(externs
            .get(name)
            .is_some_and(|roots| roots.contains(crate_root)))
    }

    pub(super) fn storage_owner(&self, crate_root: &Path) -> Option<&str> {
        self.storage_type_owners.get(crate_root).map(String::as_str)
    }

    pub(super) fn runtime_owner(&self, crate_root: &Path) -> Option<&str> {
        self.runtime_type_owners.get(crate_root).map(String::as_str)
    }

    pub(super) fn private_local_owner(&self, crate_root: &Path) -> Option<&str> {
        self.private_local_type_owners
            .get(crate_root)
            .map(String::as_str)
    }

    pub(super) fn write_text(&self, output: &mut impl Write) -> AnyhowResult<()> {
        for platform in &self.platforms {
            for (scope, findings) in [
                ("target_runtime", &platform.target_runtime),
                ("publication_build", &platform.publication_build),
                ("web_transport", &platform.web_transport),
                ("static_tooling", &platform.static_tooling),
            ] {
                for finding in findings {
                    write!(
                        output,
                        "{} {} {} {scope} {}",
                        platform.platform,
                        platform.feature_selection,
                        finding.rule_id,
                        finding.package
                    )?;
                    for step in &finding.dependency_path {
                        write!(output, " -> {}", step.to_package)?;
                    }
                    writeln!(output)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        host_platform, inspect, Closure, Graph, Severity, PLATFORMS, WEB_INTERNAL_DEPENDENCIES,
    };
    use anyhow::{ensure, Context, Result as AnyhowResult};
    use serde_json::{json, Value};
    use std::{fs, path::Path, process::Command};

    /// Check real build and normal dependency paths on all four delivery targets.
    #[test]
    fn static_tools_and_verification_peers_remain_separate_on_each_target() -> AnyhowResult<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .context("Missing workspace")?;
        let report = inspect(root)?;
        assert_eq!(report.platforms.len(), 2 * PLATFORMS.len());
        for platform in report.platforms {
            ensure!(
                platform.static_tooling.is_empty(),
                "{} {}: {}",
                platform.platform,
                platform.feature_selection,
                serde_json::to_string(&platform.static_tooling)?
            );
        }
        Ok(())
    }

    #[test]
    fn web_storage_edge() -> AnyhowResult<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/policy/AR003/web_storage_graph");
        for path in [
            "Cargo.toml",
            "transport/Cargo.toml",
            "transport/src/lib.rs",
            "helper/Cargo.toml",
            "helper/src/lib.rs",
            "orm/Cargo.toml",
            "orm/src/lib.rs",
        ] {
            let destination = root.join(path);
            fs::create_dir_all(destination.parent().context("fixture parent is missing")?)?;
            fs::copy(fixture.join(path), destination)?;
        }
        let lock = Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(&root)
            .output()?;
        ensure!(
            lock.status.success(),
            "Web fixture did not lock: {}",
            String::from_utf8_lossy(&lock.stderr)
        );
        let platform = host_platform(&root)?;
        for features in [&[][..], &["fixture-transport/stored"][..]] {
            let mut command = Command::new("cargo");
            command
                .args(["check", "--locked", "--offline", "-p", "fixture-transport"])
                .current_dir(&root)
                .env("CARGO_TARGET_DIR", root.join("target"));
            if !features.is_empty() {
                command.args(["--features", &features.join(",")]);
            }
            let output = command.output()?;
            ensure!(
                output.status.success(),
                "Web fixture did not compile: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let graph = Graph::load(&root, &platform, features)?;
            let rows = graph.findings(
                "AR003",
                &["fixture-transport"],
                Closure::TargetRuntime,
                |package| WEB_INTERNAL_DEPENDENCIES.contains(&package.name.as_str()),
            )?;
            if features.is_empty() {
                assert!(
                    rows.is_empty(),
                    "The transport-only Cargo profile must be accepted"
                );
                continue;
            }
            let [row] = rows.as_slice() else {
                anyhow::bail!("Expected one forbidden transport dependency");
            };
            assert_eq!(
                (row.rule_id, row.severity, row.forbidden_dependency.as_str()),
                ("AR003", Severity::Hard, "sea-orm")
            );
            assert!(row
                .dependency_path
                .iter()
                .map(|step| (step.to_package.as_str(), step.extern_name.as_str()))
                .eq([("fixture-helper", "helper"), ("sea-orm", "database")]));
        }
        Ok(())
    }

    #[test]
    fn renamed_transitive_runtime_edge_follows_feature_and_target() -> AnyhowResult<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/policy/AR001/graph");
        for path in [
            "Cargo.toml",
            "model/Cargo.toml",
            "model/build.rs",
            "model/src/lib.rs",
            "helper/Cargo.toml",
            "helper/src/lib.rs",
            "runtime/Cargo.toml",
            "runtime/src/lib.rs",
            "macro/Cargo.toml",
            "macro/src/lib.rs",
            "host/Cargo.toml",
            "host/src/lib.rs",
            "tool/Cargo.toml",
            "tool/build.rs",
            "tool/src/main.rs",
            "peer/Cargo.toml",
            "peer/src/lib.rs",
            "peer/src/main.rs",
            "bench/Cargo.toml",
            "bench/src/lib.rs",
            "product/Cargo.toml",
            "product/src/lib.rs",
        ] {
            let destination = root.join(path);
            fs::create_dir_all(destination.parent().context("fixture parent is missing")?)?;
            fs::copy(fixture.join(path), destination)?;
        }
        for args in [
            &["generate-lockfile", "--offline"][..],
            &[
                "check",
                "--locked",
                "--offline",
                "--workspace",
                "--all-targets",
            ][..],
            &[
                "check",
                "--locked",
                "--offline",
                "--workspace",
                "--all-targets",
                "--features",
                "fixture-model/connect",
            ][..],
        ] {
            let output = Command::new("cargo")
                .args(args)
                .current_dir(&root)
                .env("CARGO_TARGET_DIR", root.join("target"))
                .output()?;
            ensure!(
                output.status.success(),
                "Dependency fixture did not compile: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let host = host_platform(&root)?;
        let feature = ["fixture-model/connect"];
        let expected: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/policy/AR001/graph/expected.json"
        ))?;
        for (label, platform, features) in [
            ("default", host.as_str(), &[][..]),
            (
                "feature_inactive_platform",
                "x86_64-pc-windows-msvc",
                &feature[..],
            ),
            ("feature_active", "aarch64-unknown-linux-gnu", &feature[..]),
        ] {
            let graph = Graph::load(&root, platform, features)?;
            let actual: Vec<_> = graph.findings("AR001", &["fixture-model"], Closure::TargetRuntime, |package| package.name == "fixture-runtime")?
                .into_iter().map(|finding| {
                    let witness: Vec<_> = finding.dependency_path.iter().map(|step| {
                        let conditions: Vec<_> = step.dependency_kinds.iter().map(|kind| kind.target.as_deref()).collect();
                        json!([step.to_package, step.extern_name, conditions])
                    }).collect();
                    json!({"rule_id": finding.rule_id, "severity": finding.severity, "package": finding.package,
                        "forbidden_dependency": finding.forbidden_dependency, "witness": witness})
                }).collect();
            assert_eq!(json!(actual), expected[label], "{label}");
        }
        let graph = Graph::load(&root, &host, &[])?;
        let published = graph.findings(
            "AR001",
            &["fixture-model"],
            Closure::PublicationBuild,
            |package| {
                matches!(
                    package.name.as_str(),
                    "fixture-runtime" | "fixture-host-tool"
                ) && graph.is_private_local_dependency(package)
            },
        )?;
        let actual: Vec<_> = published
            .iter()
            .map(|finding| {
                json!([
                    finding.forbidden_dependency,
                    finding
                        .dependency_path
                        .iter()
                        .map(|step| {
                            json!([
                                step.to_package,
                                step.extern_name,
                                step.proc_macro,
                                step.dependency_kinds
                            ])
                        })
                        .collect::<Vec<_>>()
                ])
            })
            .collect();
        assert_eq!(json!(actual), expected["publication_default"]);
        assert!(graph.tooling()?.is_empty());
        let target = root.join("target");
        let compiled = Command::new("cargo")
            .args([
                "build",
                "--locked",
                "--offline",
                "-j",
                "2",
                "-p",
                "ng-gateway-xtask",
                "-p",
                "ng-gateway-verification-peer",
            ])
            .current_dir(&root)
            .env("CARGO_TARGET_DIR", &target)
            .output()?;
        ensure!(
            compiled.status.success(),
            "Compile independent invocation: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let response = Command::new(target.join("debug/ng-gateway-xtask"))
            .arg(target.join("debug/ng-gateway-verification-peer"))
            .current_dir(&root)
            .status()?;
        ensure!(response.success(), "Independent program invocation failed");
        for case in expected["tooling"]
            .as_array()
            .context("Missing tooling cases")?
        {
            let selection = case[0].as_str().context("Missing feature")?;
            let output = Command::new("cargo")
                .args([
                    "check",
                    "--locked",
                    "--offline",
                    "-j",
                    "2",
                    "--workspace",
                    "--all-targets",
                    "--features",
                    selection,
                ])
                .current_dir(&root)
                .env("CARGO_TARGET_DIR", &target)
                .output()?;
            ensure!(
                output.status.success(),
                "Compile {selection}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let selected = Graph::load(&root, &host, &[selection])?;
            let denied = selected.tooling()?;
            let [finding] = denied.as_slice() else {
                anyhow::bail!(
                    "Expected one AR001 violation for {selection}, found {}",
                    denied.len()
                )
            };
            assert_eq!(
                (finding.rule_id, finding.severity),
                ("AR001", Severity::Hard)
            );
            assert_eq!(finding.package, case[1]);
            assert_eq!(finding.forbidden_dependency, case[2]);
            let route: Vec<_> = finding
                .dependency_path
                .iter()
                .map(|step| json!([step.extern_name, step.dependency_kinds[0].kind]))
                .collect();
            assert_eq!(json!(route), case[3], "{selection}");
        }
        Ok(())
    }
}
