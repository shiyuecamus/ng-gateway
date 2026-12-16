//! A comparison owns a fixed set of products. It cannot borrow a more favorable historical role.
use super::{
    assembly::{Assembly, Graph},
    matrix::{Coordinate, Group, Matrix},
    method::ZeroRole,
    reference::{self, DirtyBaseline},
    staging::{Frozen, Overlay, Prepared},
    Role,
};
use crate::verify::{abi::digest, execution::RunContext};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, path::Path};

pub(super) struct Cohort {
    candidates: BTreeMap<Graph, Assembly>,
    controls: BTreeMap<Overlay, (Prepared, Assembly)>,
    source: String,
    pub(super) approval: String,
}

impl Cohort {
    pub(super) fn build(
        root: &Path,
        base: &Path,
        source: &str,
        matrix: &Matrix,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        fs::create_dir(base)?;
        let historical = Frozen::open(root, base, run)?;
        ensure!(
            historical.contract.registry == matrix.policy
                && historical.original.get("rust-toolchain.toml")
                    == Some(&digest(&root.join("rust-toolchain.toml"))?),
            "Different compiler policy or registration"
        );
        let mut candidates = BTreeMap::new();
        let mut controls = BTreeMap::new();
        let cache = base.join("baseline-build-cache");
        fs::create_dir(&cache)?;
        let mut sdk = None;
        for &graph in &matrix.graphs {
            let dir = base.join(format!("candidate-{}", graph.name()));
            let product = Assembly::capture(root, &root.join("target"), &dir, graph, None, run)?;
            let identity = product.sdk_identity(root)?;
            ensure!(
                sdk.as_ref().is_none_or(|previous| previous == &identity),
                "Candidate SDK changed between graph selections"
            );
            sdk = Some(identity);
            candidates.insert(graph, product);
        }
        for overlay in Overlay::ALL
            .into_iter()
            .filter(|key| matrix.overlays.contains(key))
        {
            let dir = base.join(overlay.name());
            fs::create_dir(&dir)?;
            let staged = historical.materialize(&dir.join("sources"), overlay)?;
            let built = Assembly::capture(
                root,
                &cache,
                &dir.join("compiler"),
                overlay.into(),
                Some(&staged),
                run,
            )?;
            controls.insert(overlay, (staged, built));
        }
        Ok(Self {
            candidates,
            controls,
            source: source.into(),
            approval: historical.contract.approval_sha256,
        })
    }

    pub(super) fn retained(
        root: &Path,
        base: &Path,
        matrix: &Matrix,
        approved: &Value,
    ) -> AnyhowResult<Self> {
        let mut candidates = BTreeMap::new();
        let mut controls = BTreeMap::new();
        for &graph in &matrix.graphs {
            let products = base.join(format!("candidate-{}", graph.name()));
            candidates.insert(graph, Assembly::retained(root, &products, graph, None)?);
        }
        for &overlay in &matrix.overlays {
            let owner = base.join(overlay.name());
            let original = Prepared::retained(owner.join("sources"), overlay)?;
            let binary = Assembly::retained(
                root,
                &owner.join("compiler"),
                overlay.into(),
                Some(&original),
            )?;
            controls.insert(overlay, (original, binary));
        }
        let source = approved["candidate_source_sha256"]
            .as_str()
            .context("No retained candidate")?
            .to_owned();
        let cohort = Self {
            source,
            candidates,
            controls,
            approval: super::staging::catalog::APPROVAL_SHA.into(),
        };
        ensure!(
            cohort.proof()? == *approved,
            "Changed original comparison programs"
        );
        Ok(cohort)
    }

    pub(super) fn candidate(&self, graph: Graph) -> AnyhowResult<&Assembly> {
        self.candidates
            .get(&graph)
            .context("Unselected candidate graph")
    }

    fn control(&self, overlay: Overlay) -> AnyhowResult<&Assembly> {
        let (files, programs) = self
            .controls
            .get(&overlay)
            .context("Missing registered historical products")?;
        ensure!(files.sha256 == overlay.hash(), "Changed reference overlay");
        Ok(programs)
    }

    pub(super) fn select(
        &self,
        matrix: &Matrix,
        key: Coordinate,
        role: Role,
    ) -> AnyhowResult<(&Assembly, &str)> {
        match role {
            Role::Candidate => Ok((self.candidate(key.graph())?, &self.source)),
            Role::Baseline => {
                let overlay = matrix
                    .overlay(key)?
                    .context("Candidate-only comparison has no frozen role")?;
                let origin = match overlay {
                    Overlay::Zero | Overlay::ZeroRepair | Overlay::Dirty(_) => overlay.hash(),
                    _ => reference::ORIGINAL,
                };
                Ok((self.control(overlay)?, origin))
            }
        }
    }

    pub(super) fn proof(&self) -> AnyhowResult<Value> {
        let mut active = json!({});
        for (&graph, binary) in &self.candidates {
            active[graph.name()] = binary.proof()?;
        }
        let mut historical = json!({});
        for (&overlay, (source, binary)) in &self.controls {
            source.verify()?;
            let mut proof = binary.proof()?;
            proof["source_sha256"] = json!(overlay.hash());
            historical[overlay.name()] = proof;
        }
        Ok(
            json!({"candidate":active,"baseline":historical,"baseline_commit":reference::REVISION,
              "baseline_source_sha256":reference::ORIGINAL,"profile":"release","candidate_source_sha256":self.source,"approval_sha256":self.approval}),
        )
    }

    pub(super) fn header(&self, matrix: &Matrix, group: Group) -> AnyhowResult<Value> {
        let points = matrix.coordinates(group)?;
        let first = *points.first().context("Missing workload coordinate")?;
        let mut result = match group {
            Group::Zero => matrix.zero.header()?,
            Group::Changes => matrix.changes()?.header()?,
            _ => json!({"schema_version":1}),
        };
        result["suite"] = json!(matrix.suite.name());
        result["scope"] = json!(group.key());
        result["baseline_commit"] = json!(reference::REVISION);
        result["baseline_source_sha256"] = json!(reference::ORIGINAL);
        result["source_sha256"] = json!(self.source);
        result["profile"] = matrix.policy["host_profile"].clone();
        let mut bind = |name: &str, product: &Assembly| -> AnyhowResult<()> {
            let proof = product.proof()?;
            result["products"][name] = proof["products"].clone();
            result["cargo_events_sha256"][name] = proof["events_sha256"].clone();
            Ok(())
        };
        bind(Role::Candidate.name(), self.candidate(first.graph())?)?;
        if group == Group::Zero {
            for role in [ZeroRole::Original, ZeroRole::Repaired] {
                bind(role.name(), self.control(role.overlay())?)?;
            }
        } else if group == Group::Changes {
            let mut variants = json!({});
            for role in [
                DirtyBaseline::Original,
                DirtyBaseline::NativeWait,
                DirtyBaseline::CollectionRepair,
            ] {
                let overlay = Overlay::Dirty(role);
                if !matrix.overlays.contains(&overlay) {
                    continue;
                }
                let program = self.control(overlay)?;
                bind(role.name(), program)?;
                variants[role.name()] = role.observation(&program.proof()?);
            }
            result["baseline_overlay_sha256"] = json!(reference::OBSERVED);
            result["baseline_variants"] = variants;
        } else {
            let overlay = matrix.overlay(first)?.context("Missing baseline side")?;
            bind(Role::Baseline.name(), self.control(overlay)?)?;
            result["baseline_overlay_sha256"] = json!(overlay.hash());
        }
        Ok(result)
    }
}

impl Graph {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Collector => "collector",
            Self::Mqtt => "mqtt",
            Self::Mapping => "mapping",
        }
    }
}

impl DirtyBaseline {
    fn observation(self, build: &Value) -> Value {
        let mut result = json!({"cargo_events_sha256":build["events_sha256"],"artifacts":build["products"],
            "effective_source_sha256":Overlay::Dirty(self).hash(),"cancellation_patch_sha256":null});
        match self {
            Self::Original => {}
            Self::NativeWait => {
                result["changed_files"] = json!(reference::NATIVE_FILES);
                result["cancellation_patch_sha256"] = json!(reference::NATIVE_WAIT_SHA);
            }
            Self::CollectionRepair => {
                result["changed_files"] = json!(reference::COLLECTION_REPAIR_FILES);
                result["cancellation_patch_sha256"] = json!(reference::COLLECTION_REPAIR_SHA);
            }
        }
        result
    }
}
