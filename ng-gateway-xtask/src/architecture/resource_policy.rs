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
const REGISTRY: &str =
    "ng-gateway-xtask/verification/architecture/resource-contracts.runtime-owners.json";
// The reviewed input, independent of the semantic receipt or a caller-supplied
// outer digest. See the AR008 source/behavior delta in verification/README.md.
const REVIEWED_REGISTRY: &str = "9a91c0b0c8afa20335a07ab3cd4bea45d0d614df64f364337d3c2b5b343942d7";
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
    use crate::verify::abi;
    use anyhow::{Context, Result as AnyhowResult};
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::{collections::BTreeSet, fs, path::Path};

    const TEST_ISOLATION: &str =
        "ng-gateway-xtask/verification/architecture/resource-contracts.test-isolation.json";
    const REPLAY_SOURCE: &str =
        "ng-gateway-xtask/verification/architecture/resource-contracts.replay-source.json";
    const REPLAY_DIGEST: &str = "55935dbcbb954ac4a06a9fb4c36a69c92b5d245541f90358c9fdf3096e03b9f4";
    const IEC_WORKER: &str =
        "ng-gateway-xtask/verification/architecture/resource-contracts.iec-worker.json";
    const HANDOFF: &str =
        "ng-gateway-xtask/verification/architecture/resource-contracts.ingress-handoff.json";

    const SELECTION: &str =
        "ng-gateway-xtask/verification/architecture/resource-contracts.production-selection.json";
    const SOURCE_ROLES: &str =
        "ng-gateway-xtask/verification/architecture/resource-contracts.source-roles.json";
    const INGRESS_CASES: &str = "ng-gateway-core/tests/unit/southward/ingress/mod.rs";
    const HANDOFF_INGRESS: &str =
        "1ad0c330fca2cbee5302e1112982910ca473be3583748a2c8cf3d930dee585b6";

    fn isolation_contract(root: &Path) -> AnyhowResult<Value> {
        let path = root.join(TEST_ISOLATION);
        assert_eq!(
            abi::digest(&path)?,
            "72113d4df1b0b0301362bb0344dc95c6a3073fcce05be56040d5138c6b4d6869"
        );
        Ok(serde_json::from_slice(&fs::read(path)?)?)
    }

    /// Only the Window import moved. Undo the exact imports and compare all
    /// admission, cancellation and drain obligations to the reviewed registry.
    #[test]
    fn runtime_window_ownership_preserves_every_queue_contract() -> AnyhowResult<()> {
        let root = crate::workspace_root()?;
        let previous = root
            .join("ng-gateway-xtask/verification/architecture/resource-contracts.use-sites.json");
        assert_eq!(
            abi::digest(&previous)?,
            "7caf3c6ab4edb39cc4c7e0bbc3277a658de21baca5545a1610ca2ff80606fd9b"
        );
        let prior: Value = serde_json::from_slice(&fs::read(previous)?)?;
        let mut live: Value = serde_json::from_slice(&fs::read(root.join(REGISTRY))?)?;
        super::verify_inputs(&root)?;
        for (name, active, old, port, former) in [
            (
                "ng-gateway-core/src/commissioning/verification/capture.rs",
                "verification::{Fact, RunId}",
                "verification::{Fact, RunId, Window}",
                "    ports::commissioning::Window,\n",
                "",
            ),
            (
                "ng-gateway-core/src/commissioning/verification/mod.rs",
                "verification::{Fact, RunId, Start}",
                "verification::{Fact, RunId, Start, Window}",
                "ports::commissioning::{CommissioningStore, Window}",
                "ports::commissioning::CommissioningStore",
            ),
            (
                "ng-gateway-core/tests/unit/commissioning_capture.rs",
                "verification::{Fact, RunId}",
                "verification::{Fact, RunId, Window}",
                "ports::{channel_activation::Attempt, commissioning::Window}",
                "ports::channel_activation::Attempt",
            ),
        ] {
            let path = root.join(name);
            let source = fs::read_to_string(&path)?;
            assert_eq!(source.matches(active).count(), 1);
            assert_eq!(source.matches(port).count(), 1);
            let restored = source.replacen(active, old, 1).replacen(port, former, 1);
            let original = &prior["sites"][2]["source_sha256"][name];
            assert_eq!(hex::encode(Sha256::digest(restored.as_bytes())), *original);
            let selected = &mut live["sites"][2]["source_sha256"][name];
            assert_eq!(*selected, abi::digest(&path)?);
            assert_ne!(selected, original);
            *selected = original.clone();
        }
        assert_eq!(live, prior);
        Ok(())
    }

    #[test]
    fn shorter_imports_preserve_count_bytes_cancellation_and_drain() -> AnyhowResult<()> {
        let root = crate::workspace_root()?;
        let prior = isolation_contract(&root)?;
        let mut current: Value = serde_json::from_slice(&fs::read(root.join(REGISTRY))?)?;
        super::verify_inputs(&root)?;
        // Only these declarations and the two moved call spans were reviewed.
        // Undo the changes before comparing the entire document, including order.
        let pages = "ng-gateway-core/src/southward/state/pages.rs";
        let updates: [&[&str]; 3] = [
            &["ng-gateway-repository/src/writer/mod.rs"],
            &[
                "ng-gateway-core/src/southward/state/mod.rs",
                pages,
                "ng-gateway-core/src/southward/state/slots.rs",
                "ng-gateway-core/src/southward/state/snapshot.rs",
                INGRESS_CASES,
            ],
            &[
                "ng-gateway-core/src/commissioning/mailbox/mod.rs",
                "ng-gateway-core/src/commissioning/mod.rs",
                "ng-gateway-core/src/commissioning/task.rs",
                "ng-gateway-core/src/commissioning/verification/capture.rs",
                "ng-gateway-core/src/commissioning/verification/mod.rs",
                "ng-gateway-core/src/commissioning/verification/output/mod.rs",
                "ng-gateway-core/tests/unit/commissioning_capture.rs",
                pages,
            ],
        ];
        for (index, files) in updates.into_iter().enumerate() {
            for &name in files {
                let old = prior["sites"][index]["source_sha256"][name]
                    .as_str()
                    .context("Missing previous resource source")?;
                let live = &mut current["sites"][index]["source_sha256"][name];
                assert_eq!(*live, abi::digest(&root.join(name))?);
                assert_ne!(live.as_str(), Some(old));
                *live = Value::String(old.to_owned());
            }
        }
        for (index, old, next, call) in [
            (
                1,
                12439..12488,
                12445..12494,
                "ObservationQueue::new(&self.memory, count, bytes)",
            ),
            (2, 2493..2513, 2556..2576, "mpsc::channel(depth)"),
        ] {
            let site = &mut current["sites"][index];
            let source = fs::read(root.join(site["file"].as_str().context("Missing caller")?))?;
            assert_eq!(
                prior["sites"][index]["span"],
                json!({"start":old.start,"end":old.end})
            );
            assert_eq!(site["span"], json!({"start":next.start,"end":next.end}));
            assert_ne!(source.get(old), Some(call.as_bytes()));
            assert_eq!(source.get(next), Some(call.as_bytes()));
            site["span"] = prior["sites"][index]["span"].clone();
        }
        assert_eq!(current, prior);
        Ok(())
    }

    #[test]
    fn current_digests_cannot_authorize_old_queue_spans() -> AnyhowResult<()> {
        let root = crate::workspace_root()?;
        let prior = isolation_contract(&root)?;
        let document = fs::read_to_string(root.join(REGISTRY))?;
        let work = tempfile::tempdir()?;
        let local = work.path().canonicalize()?;
        let file = local.join(REGISTRY);
        fs::create_dir_all(file.parent().context("Registry directory")?)?;
        fs::copy(root.join("Cargo.lock"), local.join("Cargo.lock"))?;
        fs::write(&file, &document)?;
        Registry::open(&local)?;
        for index in [1, 2] {
            let mut expected: Value = serde_json::from_str(&document)?;
            let mut stale = document.clone();
            for bound in ["start", "end"] {
                let active = &expected["sites"][index]["span"][bound];
                let old = &prior["sites"][index]["span"][bound];
                let needle = format!("\"{bound}\": {active}");
                assert_eq!(stale.matches(&needle).count(), 1);
                stale = stale.replacen(&needle, &format!("\"{bound}\": {old}"), 1);
            }
            expected["sites"][index]["span"] = prior["sites"][index]["span"].clone();
            assert_eq!(serde_json::from_str::<Value>(&stale)?, expected);
            fs::write(&file, &stale)?;
            assert_ne!(abi::digest(&file)?, super::REVIEWED_REGISTRY);
            assert!(Registry::open(&local)
                .is_err_and(|e| e.to_string().contains("Unreviewed AR008 registry")));
        }
        work.close()?;
        Ok(())
    }

    #[test]
    fn test_isolation_preserves_queue_owners_admission_and_retirement() -> AnyhowResult<()> {
        let root = crate::workspace_root()?;
        let original = root.join(SOURCE_ROLES);
        assert_eq!(
            abi::digest(&original)?,
            "df5bb275fee772bc7582182d80b884ee8c2b3d3aab82f693840f8975b80da211"
        );
        let prior: Value = serde_json::from_slice(&fs::read(original)?)?;
        let mut candidate = isolation_contract(&root)?;
        let installed: Value = serde_json::from_slice(&fs::read(root.join(REGISTRY))?)?;
        super::verify_inputs(&root)?;
        // Revert only the reviewed file bindings. Equality below also checks every
        // previous behavior, count, byte ceiling, lifetime and cancellation rule.
        for (index, name, previous) in [
            (
                0,
                "ng-gateway-repository/src/writer/mod.rs",
                "ff4578b3cf374a794c679e907ed1ff57a90add6d81404800b320a3142633fef2",
            ),
            (
                1,
                "ng-gateway-core/src/southward/state/mod.rs",
                "d2ca76e6802bae6a346a4ada76b7b88d7e14072a9a9f845967555cff62741049",
            ),
            (1, INGRESS_CASES, HANDOFF_INGRESS),
            (
                2,
                "ng-gateway-core/src/commissioning/verification/output/mod.rs",
                "762c796013500656cc22a62d3b534ede538afa8b0271a19c4935801386f160b9",
            ),
        ] {
            let original = &prior["sites"][index]["source_sha256"][name];
            assert_eq!(original, previous);
            let current = &mut candidate["sites"][index]["source_sha256"][name];
            assert_eq!(
                installed["sites"][index]["source_sha256"][name],
                abi::digest(&root.join(name))?
            );
            assert_ne!(current, original);
            *current = original.clone();
        }
        let site = &mut candidate["sites"][1];
        assert_eq!(site["owner"], "southward::state::ChannelStateStore");
        assert_eq!(site["span"], serde_json::json!({"start":12439,"end":12488}));
        let source = fs::read_to_string(root.join("ng-gateway-core/src/southward/state/mod.rs"))?;
        let call = "ObservationQueue::new(&self.memory, count, bytes)";
        // Reconstruct the isolated version before reversing its earlier import merge.
        assert_eq!(source.get(12445..12494), Some(call));
        let source = source.replacen("    ops::Range,\n", "", 1).replacen(
            "range: Range<u32>",
            "range: std::ops::Range<u32>",
            1,
        );
        assert_eq!(
            hex::encode(Sha256::digest(source.as_bytes())),
            isolation_contract(&root)?["sites"][1]["source_sha256"]
                ["ng-gateway-core/src/southward/state/mod.rs"]
        );
        assert_eq!(source.get(12439..12488), Some(call));
        let restored = source.replacen(
            "use ng_gateway_models::{\n    identity::OperationId,\n",
            "use ng_gateway_models::identity::OperationId;\nuse ng_gateway_models::{\n",
            1,
        );
        assert_eq!(restored.get(12458..12507), Some(call));
        assert_eq!(
            hex::encode(<Sha256 as Digest>::digest(restored.as_bytes())),
            site["source_sha256"]["ng-gateway-core/src/southward/state/mod.rs"]
        );
        site["span"] = serde_json::json!({"start":12458,"end":12507});
        assert_eq!(candidate, prior);
        Ok(())
    }

    #[test]
    fn source_ownership_preserves_all_sites_and_the_locked_parser_versions() -> AnyhowResult<()> {
        let root = crate::workspace_root()?;
        let baseline = root.join(SELECTION);
        assert_eq!(
            abi::digest(&baseline)?,
            "b10ecb7dc5a5f28a015d2ca51951d7499a0fc61a5c1d46f0ecd350178837f687"
        );
        let prior: Value = serde_json::from_slice(&fs::read(baseline)?)?;
        let mut current: Value = serde_json::from_slice(&fs::read(root.join(SOURCE_ROLES))?)?;
        assert_eq!(
            current["cargo_lock_sha256"],
            "a10b7fa7cc3f00b4e40fbee1f04b988c6853d5576d94c454aa1dbc6e9eae6d7b"
        );
        // Reconstruct the original crate root exactly. Removing the sole
        // observer registration must not hide any other change to the file.
        const CORE: &str = "ng-gateway-core/src/lib.rs";
        let actual = fs::read(root.join(CORE))?;
        let mut old = b"mod allocation_observation;\n".to_vec();
        old.extend_from_slice(&actual);
        let old_digest = hex::encode(<Sha256 as Digest>::digest(&old));
        let current_digest = hex::encode(<Sha256 as Digest>::digest(&actual));
        let mut linked = BTreeSet::new();
        for site in current["sites"].as_array_mut().context("AR008 sites")? {
            if let Some(binding) = site["source_sha256"].get_mut(CORE) {
                assert_eq!(binding.as_str(), Some(current_digest.as_str()));
                *binding = Value::String(old_digest.clone());
                linked.insert(site["owner"].as_str().context("queue owner")?.to_owned());
            }
        }
        assert_eq!(
            linked,
            BTreeSet::from([
                "southward::state::ChannelStateStore".to_owned(),
                "commissioning::mailbox::Writers".to_owned()
            ])
        );
        current["cargo_lock_sha256"] = prior["cargo_lock_sha256"].clone();
        assert_eq!(current, prior);
        Ok(())
    }

    #[test]
    fn production_selection_adds_only_the_locked_build_parser_edge() -> AnyhowResult<()> {
        let root = crate::workspace_root()?;
        let history = root.join(HANDOFF);
        assert_eq!(
            abi::digest(&history)?,
            "3634d1fc3e023c6ff7cafa494b63b071b29c5e880d6af5a8044fce0d47c7ed41"
        );
        let prior: Value = serde_json::from_slice(&fs::read(history)?)?;
        let mut reviewed: Value = serde_json::from_slice(&fs::read(root.join(SELECTION))?)?;
        assert_eq!(
            reviewed["cargo_lock_sha256"],
            "1c324b606b8c098b50f768b1dc48934a95b79e42c48ac486d3f38f804416baf3"
        );
        reviewed["cargo_lock_sha256"] = prior["cargo_lock_sha256"].clone();
        assert_eq!(reviewed, prior);
        let lock = fs::read_to_string(root.join("Cargo.lock"))?;
        let (prefix, sdk) = lock
            .split_once("name = \"ng-gateway-sdk\"\n")
            .context("SDK package")?;
        let (dependencies, rest) = sdk
            .split_once("\n[[package]]")
            .context("SDK dependencies")?;
        // Reverse only the two SDK build/test edges. The full predecessor
        // digest protects all package versions, checksums and other edges.
        let mut dependencies = dependencies.to_owned();
        for edge in [" \"proc-macro2\",\n", " \"syn 3.0.9\",\n"] {
            assert_eq!(dependencies.matches(edge).count(), 1);
            dependencies = dependencies.replace(edge, "");
        }
        let selected =
            format!("{prefix}name = \"ng-gateway-sdk\"\n{dependencies}\n[[package]]{rest}");
        assert_eq!(
            hex::encode(<Sha256 as Digest>::digest(selected.as_bytes())),
            "1c324b606b8c098b50f768b1dc48934a95b79e42c48ac486d3f38f804416baf3"
        );
        let line = " \"toml_edit 0.25.17+spec-1.1.0\",\n";
        assert_eq!(dependencies.matches(line).count(), 1);
        let original = format!(
            "{prefix}name = \"ng-gateway-sdk\"\n{}\n[[package]]{rest}",
            dependencies.replace(line, "")
        );
        assert_eq!(
            hex::encode(<Sha256 as Digest>::digest(original.as_bytes())),
            prior["cargo_lock_sha256"]
        );
        Ok(())
    }

    /// Only the fixture's explicit source limits changed. No queue obligation
    /// or production source may disappear behind the new registry fingerprint.
    #[test]
    fn replay_source_budget_preserves_every_queue_contract() -> AnyhowResult<()> {
        let root = crate::workspace_root()?;
        let prior = root.join(IEC_WORKER);
        assert_eq!(
            abi::digest(&prior)?,
            "bf8e0cc0e5b437d876add4af855fbab232e5d052670e703634d15d22b71dab43"
        );
        let mut old: Value = serde_json::from_slice(&fs::read(prior)?)?;
        let source = "ng-gateway-core/tests/unit/southward/ingress/mod.rs";
        let owner = &mut old["sites"][1];
        assert_eq!(owner["owner"], "southward::state::ChannelStateStore");
        owner["source_sha256"][source] = Value::String(
            "c6dca202885e1d7c76ee10e26c0d6b12716654d5e0df3a668fd1ed04b82c8cd8".into(),
        );
        let historical = root.join(REPLAY_SOURCE);
        assert_eq!(abi::digest(&historical)?, REPLAY_DIGEST);
        let current: Value = serde_json::from_slice(&fs::read(historical)?)?;
        assert_eq!(old, current);
        Ok(())
    }

    /// The slow reader belongs to the test harness. Record its source and
    /// the reviewed allocation and fixture deltas without dropping any
    /// previous behavior, bound, callee, or cancellation obligation.
    #[test]
    fn admission_handoff_keeps_all_resource_contracts_and_only_the_reviewed_deltas(
    ) -> AnyhowResult<()> {
        let root = crate::workspace_root()?;
        let original = root.join(REPLAY_SOURCE);
        assert_eq!(abi::digest(&original)?, REPLAY_DIGEST);
        let mut old: Value = serde_json::from_slice(&fs::read(original)?)?;
        let current: Value = serde_json::from_slice(&fs::read(root.join(HANDOFF))?)?;
        const READER: &str = "ng-gateway-core/tests/unit/southward/ingress/handoff.rs";
        for (index, owner) in [
            (1, "southward::state::ChannelStateStore"),
            (2, "commissioning::mailbox::Writers"),
        ] {
            assert_eq!(old["sites"][index]["owner"], owner);
            let inputs = old["sites"][index]["source_sha256"]
                .as_object_mut()
                .context("missing ownership inputs")?;
            for name in [
                "ng-gateway-core/tests/unit/southward/ingress/collection_publication.rs",
                "ng-gateway-runtime/src/allocation/mod.rs",
                INGRESS_CASES,
            ] {
                if index == 2 && name.ends_with("ingress/mod.rs") {
                    assert!(!inputs.contains_key(name));
                    continue;
                }
                let digest = Value::String(if name == INGRESS_CASES {
                    HANDOFF_INGRESS.to_owned()
                } else {
                    abi::digest(&root.join(name))?
                });
                let prior = inputs
                    .get_mut(name)
                    .context("lost previous ownership input")?;
                assert_ne!(*prior, digest);
                *prior = digest;
            }
            assert!(inputs
                .insert(
                    READER.into(),
                    Value::String(abi::digest(&root.join(READER))?)
                )
                .is_none());
        }
        assert_eq!(old, current);
        Ok(())
    }

    /// The engine revision changes the dependency lock, validator settings
    /// and Core manifest. It cannot retire a queue contract or test.
    #[test]
    fn iec_worker_preserves_exact_resource_owners_and_behavior() -> AnyhowResult<()> {
        let root = crate::workspace_root()?;
        let prior = root.join("ng-gateway-xtask/verification/architecture/resource-contracts.json");
        assert_eq!(
            abi::digest(&prior)?,
            "2aea9258b579510742bc8b6f37ed0d4064f39214992901f3801b628f6f5a6936"
        );
        let mut old: Value = serde_json::from_slice(&fs::read(prior)?)?;
        let current: Value = serde_json::from_slice(&fs::read(root.join(IEC_WORKER))?)?;
        old["cargo_lock_sha256"] = current["cargo_lock_sha256"].clone();
        for (index, source) in [
            (0, "ng-gateway-domain/src/settings.rs"),
            (1, "ng-gateway-core/Cargo.toml"),
            (2, "ng-gateway-core/Cargo.toml"),
        ] {
            old["sites"][index]["source_sha256"][source] =
                Value::String(abi::digest(&root.join(source))?);
        }
        assert_eq!(old, current);
        Ok(())
    }

    #[test]
    fn resource_spans_still_select_the_owned_calls() -> AnyhowResult<()> {
        let root = crate::workspace_root()?;
        let registry = Registry::open(&root)?;
        for (owner, call) in [
            (
                "northward::extension::HostExtensionStoreHub",
                "mpsc::channel(ExtensionStoreSettings::MAX_PERMITS)",
            ),
            (
                "southward::state::ChannelStateStore",
                "ObservationQueue::new(&self.memory, count, bytes)",
            ),
            ("commissioning::mailbox::Writers", "mpsc::channel(depth)"),
        ] {
            let mut matches = registry.sites.iter().filter(|site| site.owner == owner);
            let site = matches.next().context("Missing bounded owner")?;
            assert!(matches.next().is_none());
            let source = fs::read(root.join(&site.file))?;
            let range = site.span.start..site.span.end;
            assert_eq!(source.get(range), Some(call.as_bytes()), "{owner}");
            assert!(site.changed_source(&root)?.is_none());
        }
        Ok(())
    }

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
        edited["cargo_lock_sha256"] = Value::String(abi::digest(&local.join("Cargo.lock"))?);
        let sites = edited["sites"].as_array_mut().context("Missing sites")?;
        let index = sites
            .iter()
            .position(|row| row["owner"] == "commissioning::mailbox::Writers")
            .context("Missing commissioning mailbox")?;
        sites.remove(index);
        fs::write(&file, serde_json::to_vec(&edited)?)?;
        let rewritten = abi::digest(&file)?;
        assert_ne!(rewritten, super::REVIEWED_REGISTRY);
        let altered: Registry = serde_json::from_slice(&fs::read(&file)?)?;
        assert_eq!(
            altered.cargo_lock_sha256,
            abi::digest(&local.join("Cargo.lock"))?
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
