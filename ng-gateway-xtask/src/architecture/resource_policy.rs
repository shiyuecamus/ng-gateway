//! Require explicit resource ownership for selected compiled execution sites.

use super::{
    semantic_receipt::{Assembly, Callee, Receipt, Span},
    workspace::Workspace,
    Severity,
};
use crate::{
    architecture::dependency_graph::Report as DependencyGraphReport,
    verify::{
        abi::digest,
        cases::foundation_sources,
        evidence::{bounded_bytes, decode},
    },
};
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
// The reviewed input, independent of the semantic receipt or a caller-supplied
// outer digest. See the AR008 source/behavior delta in verification/README.md.
const REVIEWED_REGISTRY: &str = "2b68a837b3f1fab16b45c4fbcb5b38f0f3997b8c7fa08be8bcdc32393063f45e";
const BEHAVIOR: &str = "ng-gateway-xtask/src/verify/cases/foundation.rs";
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
    suite: String,
    schema_version: u8,
    cargo_lock_sha256: String,
    sites: Vec<Descriptor>,
}

impl Registry {
    fn open(root: &Path) -> AnyhowResult<Self> {
        let bytes = bounded_bytes(&root.join(REGISTRY), 1024 * 1024)?;
        ensure!(
            hex::encode(Sha256::digest(&bytes)) == REVIEWED_REGISTRY,
            "Unreviewed AR008 registry"
        );
        let registry: Self = decode(bytes.as_slice())?;
        ensure!(
            registry.suite == "foundation"
                && registry.schema_version == 3
                && !registry.sites.is_empty(),
            "Invalid resource contract registry"
        );
        let lock = root.join("Cargo.lock");
        ensure!(
            lock.canonicalize()? == lock && registry.cargo_lock_sha256 == digest(&lock)?,
            "AR008 resource ownership inputs changed: Cargo.lock"
        );
        for site in &registry.sites {
            ensure!(
                !site.source_sha256.is_empty()
                    && !site.source_sha256.contains_key(Path::new("Cargo.lock")),
                "Conflicting or empty resource inputs for {}",
                site.file.display()
            );
        }
        Ok(registry)
    }
}

/// Both the standalone binding gate and compiled sites rely on the same full
/// workspace lock. The compiled audit additionally checks actual call sites.
pub(crate) fn verify_inputs(root: &Path) -> AnyhowResult<()> {
    for site in Registry::open(root)?.sites {
        if let Some(file) = site.changed_source(root)? {
            anyhow::bail!(
                "AR008 resource ownership inputs changed: {}",
                file.display()
            );
        }
    }
    Ok(())
}

/// Only the new mailbox obligations may extend the historical Foundation inventory.
#[cfg(test)]
pub(crate) fn mailbox_cases(root: &Path) -> AnyhowResult<BTreeSet<String>> {
    let mut sites = Registry::open(root)?
        .sites
        .into_iter()
        .filter(|site| site.owner == "commissioning::mailbox::Writers");
    let mailbox = sites
        .next()
        .context("Missing commissioning mailbox obligations")?;
    ensure!(
        sites.next().is_none(),
        "Ambiguous commissioning mailbox obligations"
    );
    let cases = mailbox
        .behavior_cases
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    ensure!(
        !cases.is_empty() && cases.len() == mailbox.behavior_cases.len(),
        "Empty or repeated commissioning mailbox obligations"
    );
    Ok(cases)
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
    severity: Severity,
    file: PathBuf,
    span: Span,
    callee: String,
    reason: &'static str,
}

impl Report {
    /// Only active diagnostics contribute to the independent family inventory.
    pub(super) fn diagnostics(&self) -> impl Iterator<Item = (&'static str, Severity)> + '_ {
        self.findings.iter().map(|row| (row.rule_id, row.severity))
    }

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
        let registry_sha256 = digest(&root.join(REGISTRY))?;
        let registry = Registry::open(root)?;
        ensure!(
            registry_sha256 == digest(&root.join(REGISTRY))?,
            "AR008 registry changed during inspection"
        );
        let cases = foundation_sources()?;
        let queue_site = ObservationQueueSite::from_workspace(workspace)?;
        let mut declared = BTreeMap::new();
        for descriptor in registry.sites {
            ensure!(
                descriptor.source_sha256.contains_key(&descriptor.file)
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
            registry_sha256,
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
                            && descriptor.changed_source(root)?.is_none() =>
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
                    severity: Severity::Hard,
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

impl Descriptor {
    fn binds_cases(&self, cases: &BTreeMap<String, PathBuf>) -> bool {
        let required: BTreeSet<_> = self.behavior_cases.iter().collect();
        !required.is_empty()
            && self.source_sha256.contains_key(Path::new(BEHAVIOR))
            && required.len() == self.behavior_cases.len()
            && required.iter().all(|id| {
                cases
                    .get(*id)
                    .is_some_and(|path| self.source_sha256.contains_key(path))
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

    fn changed_source(&self, root: &Path) -> AnyhowResult<Option<&Path>> {
        for (relative, expected) in &self.source_sha256 {
            ensure!(
                !relative.is_absolute(),
                "Resource source must be workspace-relative"
            );
            let file = root.join(relative);
            ensure!(
                file.starts_with(root) && file.canonicalize()? == file,
                "Resource source escaped the project"
            );
            if digest(&file)? != *expected {
                return Ok(Some(relative));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::{ObservationQueueSite, Registry, OBSERVATION_QUEUE, REGISTRY};
    use anyhow::{Context, Result as AnyhowResult};
    use serde_json::Value;
    use std::{fs, path::Path};

    #[test]
    fn changing_the_release_lock_invalidates_every_registered_site() -> AnyhowResult<()> {
        let source = crate::workspace_root()?;
        let originals = fs::read(source.join(REGISTRY))?;
        let work = tempfile::tempdir()?;
        let root = work.path().canonicalize()?;
        let file = root.join(REGISTRY);
        fs::create_dir_all(file.parent().context("Registry directory")?)?;
        fs::write(&file, &originals)?;
        let mut bytes = fs::read(source.join("Cargo.lock"))?;
        fs::write(root.join("Cargo.lock"), &bytes)?;
        let selected = Registry::open(&root)?;
        let mut stale: Value = serde_json::from_slice(&originals)?;
        stale["sites"][0]["source_sha256"]["Cargo.lock"] =
            Value::String(selected.cargo_lock_sha256);
        fs::write(&file, serde_json::to_vec(&stale)?)?;
        assert!(
            Registry::open(&root).is_err(),
            "Unexpected per-site version override"
        );
        fs::write(&file, &originals)?;
        bytes.push(b'\n');
        fs::write(root.join("Cargo.lock"), bytes)?;
        assert!(Registry::open(&root).is_err_and(|e| e.to_string().contains("Cargo.lock")));
        Ok(())
    }

    #[test]
    fn updated_receipt_and_rewritten_lock_cannot_remove_queue_obligations() -> AnyhowResult<()> {
        let root = crate::workspace_root()?;
        let work = tempfile::tempdir()?;
        let local = work.path().canonicalize()?;
        let file = local.join(REGISTRY);
        fs::create_dir_all(file.parent().context("Registry directory")?)?;
        fs::write(local.join("Cargo.lock"), b"alternate release")?;
        let mut edited: Value = serde_json::from_slice(&fs::read(root.join(REGISTRY))?)?;
        edited["cargo_lock_sha256"] =
            Value::String(crate::verify::abi::digest(&local.join("Cargo.lock"))?);
        let sites = edited["sites"].as_array_mut().context("Missing sites")?;
        let index = sites
            .iter()
            .position(|row| row["owner"] == "commissioning::mailbox::Writers")
            .context("Missing commissioning mailbox")?;
        sites.remove(index);
        fs::write(&file, serde_json::to_vec(&edited)?)?;
        let rewritten = crate::verify::abi::digest(&file)?;
        assert_ne!(rewritten, super::REVIEWED_REGISTRY);
        let altered: Registry = serde_json::from_slice(&fs::read(&file)?)?;
        assert_eq!(
            altered.cargo_lock_sha256,
            crate::verify::abi::digest(&local.join("Cargo.lock"))?
        );
        assert!(altered
            .sites
            .iter()
            .all(|site| site.owner != "commissioning::mailbox::Writers"));
        assert!(Registry::open(&local)
            .is_err_and(|e| e.to_string().contains("Unreviewed AR008 registry")));
        Ok(())
    }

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
