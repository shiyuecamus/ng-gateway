//! Require explicit resource ownership for selected compiled execution sites.

use super::{
    semantic_receipt::{Assembly, Callee, Receipt, Span},
    workspace::Workspace,
};
use crate::architecture::dependency_graph::Report as DependencyGraphReport;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
};

pub(super) const RULE: &str = "AR008";
const REPORT_FILE: &str = "resources.json";
const REGISTRY: &str = "ng-gateway-xtask/verification/architecture/resource-contracts.json";
const BASELINE_BEHAVIOR: &str = "ng-gateway-xtask/verification/system/system-baseline-cases.json";
const CURRENT_BEHAVIOR: &str = "ng-gateway-xtask/verification/system/system-current-cases.json";
const OBSERVATION_QUEUE: &str = "southward::observations::ObservationQueue::new";
const OBSERVATION_SOURCE: &str = "ng-gateway-core/src/southward/observations.rs";
const OBSERVATION_BACKING: &[&str] = &[
    OBSERVATION_SOURCE,
    "ng-gateway-runtime/src/allocation/mod.rs",
    "ng-gateway-runtime/src/allocation/mutable.rs",
    "ng-gateway-runtime/src/admission/mod.rs",
    "ng-gateway-core/src/southward/state/slots.rs",
];

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Query {
    ResolvedCall {
        span: Span,
        callee: Callee,
    },
    ResolvedPath {
        span: Span,
        crate_root: PathBuf,
        definition: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    phase: String,
    schema_version: u8,
    sites: Vec<Descriptor>,
}

#[derive(Deserialize)]
struct BehaviorRegistry {
    schema_version: u8,
    phase: String,
    scope: String,
    cases: Vec<BehaviorCase>,
}

#[derive(Deserialize)]
struct BehaviorCase {
    id: String,
    source: PathBuf,
}

struct CaseBinding {
    registry: &'static str,
    current_source: Option<PathBuf>,
}

struct ObservationQueueSite<'a> {
    manifest: &'a Path,
    library: &'a Path,
}

impl<'a> ObservationQueueSite<'a> {
    fn from_workspace(workspace: &'a Workspace) -> AnyhowResult<Self> {
        let mut packages = workspace
            .first_party()
            .filter(|member| member.name == "ng-gateway-core");
        let package = packages
            .next()
            .context("Observation queue Cargo owner is missing")?;
        ensure!(
            packages.next().is_none(),
            "Observation queue Cargo owner is ambiguous"
        );
        let mut libraries = package
            .targets
            .iter()
            .filter(|target| target.kind == ["lib"]);
        let library = libraries
            .next()
            .context("Observation queue library is missing")?;
        ensure!(
            libraries.next().is_none(),
            "Observation queue library is ambiguous"
        );
        Ok(Self {
            manifest: &package.manifest_path,
            library: &library.src_path,
        })
    }

    fn matches(&self, caller: &Path, callee: &Path, definition: &str, call: bool) -> bool {
        call && caller == self.manifest && callee == self.library && definition == OBSERVATION_QUEUE
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Descriptor {
    file: PathBuf,
    span: Span,
    callee: String,
    owner: String,
    count_limit: String,
    byte_limit: String,
    reserve: String,
    release: String,
    cancellation: String,
    drain: String,
    behavior_cases: Vec<String>,
    source_sha256: BTreeMap<PathBuf, String>,
}

#[derive(Serialize)]
pub(super) struct Report {
    scope: &'static str,
    receipt_sha256: String,
    registry_sha256: String,
    resource_sites_checked: usize,
    behavior_pending: Vec<DeclaredSite>,
    findings: Vec<Finding>,
}

#[derive(Serialize)]
struct DeclaredSite {
    file: PathBuf,
    span: Span,
    owner: String,
    behavior_cases: Vec<String>,
}

#[derive(Serialize)]
struct Finding {
    rule_id: &'static str,
    severity: &'static str,
    file: PathBuf,
    span: Span,
    callee: String,
    reason: &'static str,
}

impl Report {
    /// Validate declared owners against exact compiled sites and current source.
    pub(super) fn read(
        root: &Path,
        workspace: &Workspace,
        graph: &DependencyGraphReport,
        assembly: &mut Assembly,
    ) -> AnyhowResult<Option<Self>> {
        let Some(semantic) = Receipt::<Query>::read(root, REPORT_FILE, assembly)? else {
            return Ok(None);
        };
        let raw = fs::read(root.join(REGISTRY))?;
        let registry: Registry = serde_json::from_slice(&raw)?;
        ensure!(
            registry.phase == "P01" && registry.schema_version == 2,
            "Invalid resource contract registry"
        );
        let cases = behavior_cases(root)?;
        let queue_site = ObservationQueueSite::from_workspace(workspace)?;
        let mut declared = BTreeMap::new();
        for descriptor in registry.sites {
            ensure!(
                descriptor.source_sha256.contains_key(&descriptor.file)
                    && descriptor
                        .source_sha256
                        .contains_key(Path::new("Cargo.lock"))
                    && descriptor.binds_cases(&cases)
                    && descriptor.details_present(),
                "Incomplete resource contract for {}",
                descriptor.file.display()
            );
            let key = (descriptor.file.clone(), descriptor.span);
            ensure!(
                declared.insert(key, descriptor).is_none(),
                "Repeated resource contract site"
            );
        }
        let mut result = Self {
            scope: "selected_default_resource_sites",
            receipt_sha256: semantic.sha256.clone(),
            registry_sha256: hex::encode(Sha256::digest(raw)),
            resource_sites_checked: 0,
            behavior_pending: Vec::new(),
            findings: Vec::new(),
        };
        for file in &semantic.files {
            let absolute = root.join(&file.file);
            let package = workspace
                .source_owner(&absolute)
                .context("Resource site has no Cargo owner")?;
            let source = fs::read_to_string(absolute)?;
            let mut seen = BTreeSet::new();
            for site in &file.results {
                let (span, resolved, direct_call) = match site {
                    Query::ResolvedCall {
                        span,
                        callee:
                            Callee::Function {
                                crate_root,
                                definition,
                            },
                    } => (
                        *span,
                        Some((crate_root.as_path(), definition.as_str())),
                        true,
                    ),
                    Query::ResolvedPath {
                        span,
                        crate_root,
                        definition,
                    } => (
                        *span,
                        Some((crate_root.as_path(), definition.as_str())),
                        false,
                    ),
                    Query::ResolvedCall { span, .. } => (*span, None, true),
                };
                ensure!(
                    span.start < span.end
                        && source.get(span.start..span.end).is_some()
                        && seen.insert(span),
                    "Invalid semantic resource site"
                );
                let descriptor = declared.remove(&(file.file.clone(), span));
                let (is_observation_queue, is_tokio) = match resolved {
                    Some((crate_root, definition)) => (
                        queue_site.matches(
                            &package.manifest_path,
                            crate_root,
                            definition,
                            direct_call,
                        ),
                        is_tokio_resource(definition)
                            && graph.is_direct_normal_extern(
                                &package.manifest_path,
                                "tokio",
                                crate_root,
                            )?,
                    ),
                    None => (false, false),
                };
                let recognized = is_observation_queue || is_tokio;
                if !recognized && descriptor.is_none() {
                    continue;
                }
                if is_observation_queue {
                    semantic.require_source(queue_site.library.strip_prefix(root)?)?;
                    for input in OBSERVATION_BACKING {
                        semantic.require_source(Path::new(input))?;
                    }
                }
                result.resource_sites_checked += 1;
                let definition =
                    resolved.map_or("<non-function call>", |(_, definition)| definition);
                let reason = match descriptor {
                    Some(descriptor)
                        if recognized
                            && descriptor.callee == definition
                            && (!is_observation_queue || descriptor.binds_backing())
                            && descriptor.is_current(root)? =>
                    {
                        result.behavior_pending.push(DeclaredSite {
                            file: file.file.clone(),
                            span,
                            owner: descriptor.owner.clone(),
                            behavior_cases: descriptor.behavior_cases.clone(),
                        });
                        continue;
                    }
                    Some(_) => "Resource ownership evidence is stale",
                    None => "Resource site has no count, byte and lifetime ownership contract",
                };
                result.findings.push(Finding {
                    rule_id: RULE,
                    severity: "hard",
                    file: file.file.clone(),
                    span,
                    callee: definition.to_owned(),
                    reason,
                });
            }
        }
        ensure!(
            declared.is_empty(),
            "Registered resource lacks a compiled call site"
        );
        ensure!(
            result.resource_sites_checked > 0,
            "Compiled resource scope contains zero matching sites"
        );
        result
            .findings
            .sort_unstable_by(|a, b| (&a.file, a.span).cmp(&(&b.file, b.span)));
        Ok(Some(result))
    }

    pub(super) fn write_text(&self, mut output: impl Write) -> AnyhowResult<()> {
        for row in &self.findings {
            writeln!(
                output,
                "{} {} {} bytes {}..{} {}",
                row.rule_id,
                row.severity,
                row.file.display(),
                row.span.start,
                row.span.end,
                row.reason
            )?;
        }
        Ok(())
    }
}

fn is_tokio_resource(definition: &str) -> bool {
    let bounded_channel =
        definition.starts_with("sync::mpsc::") && definition.ends_with("::channel");
    let blocking = definition.ends_with("::spawn_blocking") && definition.contains("::blocking::");
    bounded_channel || blocking
}

fn behavior_cases(root: &Path) -> AnyhowResult<BTreeMap<String, CaseBinding>> {
    let mut selected = BTreeMap::new();
    for (catalog, scope) in [
        (BASELINE_BEHAVIOR, "p00_archived_rust_behavior"),
        (CURRENT_BEHAVIOR, "p01_current_rust_behavior"),
    ] {
        let behavior: BehaviorRegistry = serde_json::from_slice(&fs::read(root.join(catalog))?)?;
        ensure!(
            behavior.phase == "P01" && behavior.schema_version == 1 && behavior.scope == scope,
            "Wrong resource behavior registry: {catalog}"
        );
        for case in behavior.cases {
            let binding = CaseBinding {
                registry: catalog,
                current_source: (catalog == CURRENT_BEHAVIOR).then_some(case.source),
            };
            ensure!(
                !case.id.is_empty() && selected.insert(case.id, binding).is_none(),
                "Repeated or empty resource behavior case"
            );
        }
    }
    Ok(selected)
}

impl Descriptor {
    fn binds_cases(&self, cases: &BTreeMap<String, CaseBinding>) -> bool {
        let required: BTreeSet<_> = self.behavior_cases.iter().collect();
        !required.is_empty()
            && required.len() == self.behavior_cases.len()
            && required.iter().all(|id| {
                cases.get(*id).is_some_and(|case| {
                    self.source_sha256.contains_key(Path::new(case.registry))
                        && case
                            .current_source
                            .as_ref()
                            .is_none_or(|path| self.source_sha256.contains_key(path))
                })
            })
    }

    fn binds_backing(&self) -> bool {
        OBSERVATION_BACKING
            .iter()
            .all(|path| self.source_sha256.contains_key(Path::new(path)))
    }

    fn details_present(&self) -> bool {
        [
            &self.owner,
            &self.count_limit,
            &self.byte_limit,
            &self.reserve,
            &self.release,
            &self.cancellation,
            &self.drain,
        ]
        .into_iter()
        .all(|value| !value.trim().is_empty())
    }

    fn is_current(&self, root: &Path) -> AnyhowResult<bool> {
        for (relative, digest) in &self.source_sha256 {
            ensure!(
                !relative.is_absolute(),
                "Resource source must be workspace-relative"
            );
            let file = root.join(relative);
            ensure!(
                file.starts_with(root) && file.canonicalize()? == file,
                "Resource source escaped the project"
            );
            if hex::encode(Sha256::digest(fs::read(file)?)) != *digest {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::{ObservationQueueSite, OBSERVATION_QUEUE};
    use std::path::Path;

    #[test]
    fn queue_identity_is_exact() {
        let manifest = Path::new("core/Cargo.toml");
        let library = Path::new("core/src/lib.rs");
        let owner = ObservationQueueSite { manifest, library };
        assert!(owner.matches(manifest, library, OBSERVATION_QUEUE, true));
        assert!(!owner.matches(
            manifest,
            Path::new("foreign/src/lib.rs"),
            OBSERVATION_QUEUE,
            true
        ));
        assert!(!owner.matches(
            Path::new("foreign/Cargo.toml"),
            library,
            OBSERVATION_QUEUE,
            true
        ));
        assert!(!owner.matches(manifest, library, "foreign::ObservationQueue::new", true));
        assert!(!owner.matches(manifest, library, OBSERVATION_QUEUE, false));
    }
}
