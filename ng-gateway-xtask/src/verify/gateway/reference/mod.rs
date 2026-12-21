//! Bind each dirty comparison to its approved frozen program before scoring.
use super::staging::catalog::PRODUCT;
use crate::verify::{
    abi::digest,
    evidence::{read_json, valid_hash},
    Comparison,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Number, Value};
use std::{collections::BTreeMap, path::Path};

pub(super) const REVISION: &str = "4a60f5659dea89761e947d323e8a271a7924fef1";
pub(super) const ORIGINAL: &str =
    "945ae12fdf8b9ec5b86669a280e51521da9d4260b908098c9dd95a5b60e93e64";
pub(super) const OBSERVED: &str =
    "079e2026862408a500e9764b23f5524ee31be86fed53627731fd6c3226681975";
pub(super) const NATIVE_WAIT_SOURCE: &str =
    "6c991deecee1a5d46a20370fc71463d718816f1227a7f43362bb0fccf7200fcd";
pub(super) const NATIVE_WAIT_PATCH: &str =
    "ng-gateway-xtask/verification/performance/archive/fixed-dirty-10000-100-native-wait.patch";
pub(super) const NATIVE_WAIT_SHA: &str =
    "4d9e5a94b1ce4c6f8ac75e0e4dd7942119b862b646cdccdc463761fd1ecdf1ff";
pub(super) const COLLECTION_REPAIR_SHA: &str =
    "3b8b90b06ce35ec3e04cc3e7f59869e04b589de3a7008ae98f963749ee040b44";
pub(super) const NATIVE_FILES: [(&str, &str, &str); 3] = [
    (
        "ng-gateway-runtime/src/cancellation.rs",
        "902612acb18202c2aaf5500c3ef78ceab8a710e2d67539c3145dc4ca01a3efd7",
        "b6773f709b342a7f1f8beb9a7ff22c203babb7d2823f124233d6dbceed0b4b2d",
    ),
    (
        "ng-gateway-sdk/src/collection.rs",
        "b1a2073376449940c5aaea7314dc9ac961ebe8545820c898d0f2110f8f078158",
        "0ceb20a68528f489c36361bc143155b5ff2e53a954f6d0c27e34ba57cc7d9e54",
    ),
    (
        "ng-gateway-sdk/src/ffi/runtime_aware.rs",
        "7d88951dda91062b31f662ea66f9d3486c58b64c11c2b999435b23305da059e8",
        "573c0cc8ee987e565fd1c8ca47cc48abf57287147da3e36f48d1c553582d1e9a",
    ),
];

const COLLECTION_POLICY: &str =
    "ng-gateway-xtask/verification/performance/collection-fixed-dirty-cancellation.json";
const COLLECTION_POLICY_SHA: &str =
    "c2ef33310e13f90bf176df7a4c558bcfc8265e420a972459df0b76c204b78ec6";
pub(super) const COLLECTION_REPAIR_PATCH: &str =
    "ng-gateway-xtask/verification/performance/archive/baseline-zero-rules-cancellation.patch";
pub(super) const COLLECTION_REPAIR_SOURCE: &str =
    "a6dd225214c9333a4f6b00fd4022047c3920c473fa6a1793ecfbad872b0ba7e7";
pub(super) const COLLECTION_REPAIR_FILES: [(&str, &str, &str); 2] = [
    (
        "ng-gateway-core/src/collector.rs",
        "8ef182b0a740c2320e90913a5b01e9eccf9922c75e71e35d536f6bb7a2f1dbb3",
        "cdd42b9bf8c2d09184f5bf13aa14194a56198aa002f1c954bdde6b2303072c21",
    ),
    (
        "ng-gateway-sdk/src/collection.rs",
        "b1a2073376449940c5aaea7314dc9ac961ebe8545820c898d0f2110f8f078158",
        "475180aa6676f21e7c7929f5fec8a6ef5e6368608f7aa9c8541b797499923d7e",
    ),
];

/// A frozen measurement is a diagnostic input only, even when its original blobs still exist.
pub(super) fn active(data: &Value) -> AnyhowResult<()> {
    ensure!(
        data.get("retained_100000").is_none() && data.get("retained_fixed").is_none(),
        "Archived observations cannot supply an active window after the product changed"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(variant_identifier, rename_all = "snake_case")]
pub(super) enum Scope {
    SparseDirty,
    FixedDirty,
}

impl Serialize for Scope {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl Scope {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::SparseDirty => "sparse_dirty",
            Self::FixedDirty => "fixed_dirty",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Shape {
    pub(super) scope: Scope,
    pub(super) points: u32,
    pub(super) changed: u32,
}

impl Shape {
    pub(super) fn label(self) -> String {
        format!("{}-{}-{}", self.scope.name(), self.points, self.changed)
    }
}

/// Original comparisons are frozen observations, not current throughput targets.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approvals {
    original_baseline_commit: String,
    frozen_candidate_commit: String,
    coordinates: Vec<Limit>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Limit {
    pub(super) points: u32,
    pub(super) changed: u32,
    pub(super) original_valid_pairs: usize,
    pub(super) original_pair_subset: Rates,
    pub(super) original_failure: String,
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Rates {
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) throughput_ratio: Option<Number>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) confirmed_throughput_ratio: Option<Number>,
}

impl Approvals {
    fn verify(self) -> AnyhowResult<BTreeMap<Shape, Limit>> {
        ensure!(
            self.original_baseline_commit == REVISION && self.frozen_candidate_commit == PRODUCT,
            "Foreign historical fixed-change sources"
        );
        let mut limits = BTreeMap::new();
        for item in self.coordinates {
            let shape = Shape {
                scope: Scope::FixedDirty,
                points: item.points,
                changed: item.changed,
            };
            let rates = &item.original_pair_subset;
            let supported = item.original_valid_pairs != 0;
            ensure!(
                !item.original_failure.trim().is_empty()
                    && rates.throughput_ratio.is_some() == supported
                    && rates.confirmed_throughput_ratio.is_some() == supported
                    && limits.insert(shape, item).is_none(),
                "Missing or duplicate original limitation for {}",
                shape.label()
            );
        }
        let expected = [(10000, 1, 3), (100000, 1, 1), (100000, 100, 0)];
        ensure!(
            limits
                .values()
                .map(|row| (row.points, row.changed, row.original_valid_pairs))
                .eq(expected),
            "Unexpected historical fixed-change subset"
        );
        Ok(limits)
    }
}

pub(super) struct DirtyMethod {
    limits: BTreeMap<Shape, Limit>,
    suite: Comparison,
    shapes: Vec<Shape>,
    collection: Option<Value>,
}

impl DirtyMethod {
    pub(super) fn load(root: &Path, suite: Comparison, registry: &Value) -> AnyhowResult<Self> {
        ensure!(
            suite != Comparison::Delivery,
            "Delivery has no dirty inputs"
        );
        let workloads = &registry["workloads"];
        let fixed = &workloads["fixed_dirty"];
        ensure!(
            workloads["sparse_dirty"]["changed_points_per_batch"] == json!([1])
                && workloads["zero_rules"]["baseline_topology"]["points"] == 1000
                && fixed["configured_points"] == json!([1000, 10000, 100000])
                && fixed["changed_points_per_batch"] == json!([1, 100]),
            "Changed dirty coordinate registration"
        );
        let mut shapes = vec![Shape {
            scope: Scope::SparseDirty,
            points: 1000,
            changed: 1,
        }];
        for points in [1000, 10000, 100000] {
            for changed in [1, 100] {
                shapes.push(Shape {
                    scope: Scope::FixedDirty,
                    points,
                    changed,
                });
            }
        }
        let collection = if suite == Comparison::Collection {
            let path = root.join(COLLECTION_POLICY);
            ensure!(
                path.canonicalize()? == path
                    && path.is_file()
                    && digest(&path)? == COLLECTION_POLICY_SHA,
                "Changed collection cancellation decision"
            );
            let mut policy: Value = read_json(&path)?;
            let selection = shapes
                .iter()
                .map(|shape| {
                    Ok((
                        shape.label(),
                        DirtyBaseline::for_shape(suite, *shape)?
                            .context("No collection role")?
                            .name(),
                    ))
                })
                .collect::<AnyhowResult<BTreeMap<_, _>>>()?;
            ensure!(
                policy["id"] == "collection-fixed-dirty-100000-cancellation"
                    && policy["baseline_commit"] == REVISION
                    && policy["patch_sha256"] == COLLECTION_REPAIR_SHA
                    && policy["coordinates"]
                        == json!([1, 100].map(|changed| Shape {
                            scope: Scope::FixedDirty,
                            points: 100000,
                            changed
                        })),
                "Unregistered collection repair"
            );
            policy["policy_sha256"] = json!(COLLECTION_POLICY_SHA);
            policy["selection"] = json!(selection);
            Some(policy)
        } else {
            None
        };
        let limits = if suite.sdk_profile() {
            Approvals::deserialize(&registry["fixed_dirty_baseline_limits"])?.verify()?
        } else {
            BTreeMap::new()
        };
        Ok(Self {
            limits,
            suite,
            shapes,
            collection,
        })
    }
    pub(super) fn shapes(&self) -> &[Shape] {
        &self.shapes
    }
    pub(super) fn role(&self, shape: &Shape) -> AnyhowResult<Option<DirtyBaseline>> {
        ensure!(self.shapes.contains(shape), "Unregistered dirty coordinate");
        DirtyBaseline::for_shape(self.suite, *shape)
    }
    /// A paired or foreign shape may never use the candidate-only calculation.
    pub(super) fn limited(&self, shape: Shape) -> AnyhowResult<&Limit> {
        ensure!(self.role(&shape)?.is_none(), "Unexpected historical limit");
        self.limits
            .get(&shape)
            .context("Missing approved historical limitation")
    }

    fn version(&self) -> u8 {
        if self.collection.is_some() {
            3
        } else {
            2
        }
    }
    pub(super) fn header(&self) -> AnyhowResult<Value> {
        let mut data = json!({"schema_version":self.version(),"suite":self.suite});
        if let Some(method) = &self.collection {
            data["baseline_method"] = method.clone();
        }
        Ok(data)
    }
    pub(super) fn check(&self, data: &Value) -> AnyhowResult<()> {
        ensure!(
            Comparison::deserialize(&data["suite"])? == self.suite
                && u8::deserialize(&data["schema_version"])? == self.version()
                && data.get("baseline_method") == self.collection.as_ref(),
            "Dirty receipt substituted a baseline method or assigned it to another coordinate"
        );
        Ok(())
    }
}

/// Distinguish the single original observation from the two disjoint corrections.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Ord, PartialOrd, Deserialize, Serialize)]
pub(super) enum DirtyBaseline {
    #[serde(rename = "baseline")]
    Original,
    #[serde(rename = "baseline-native-wait")]
    NativeWait,
    #[serde(rename = "baseline-repaired")]
    CollectionRepair,
}

impl DirtyBaseline {
    /// A local wait changes no sampling schedule, release threshold or retry policy.
    pub(super) fn for_shape(suite: Comparison, shape: Shape) -> AnyhowResult<Option<Self>> {
        ensure!(
            suite != Comparison::Delivery,
            "No dirty baseline for this suite"
        );
        match (shape.scope, shape.points, shape.changed) {
            (Scope::FixedDirty, 10000, 100) => Ok(Some(Self::NativeWait)),
            (Scope::FixedDirty, 100000, 1 | 100) => {
                Ok((suite == Comparison::Collection).then_some(Self::CollectionRepair))
            }
            (Scope::FixedDirty, 10000, 1) => {
                Ok((suite == Comparison::Collection).then_some(Self::Original))
            }
            (Scope::FixedDirty, 1000, 1 | 100) | (Scope::SparseDirty, 1000, 1) => {
                Ok(Some(Self::Original))
            }
            _ => anyhow::bail!("Unregistered dirty coordinate"),
        }
    }

    /// These are product identities. The two roles still share one physical input.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Original => "baseline",
            Self::NativeWait => "baseline-native-wait",
            Self::CollectionRepair => "baseline-repaired",
        }
    }

    /// Verify selected artifacts against the exact build, then bind every
    /// baseline side to that selection before the general paired calculation.
    pub(super) fn verify(self, root: &Path, dirty: &Value, row: &Value) -> AnyhowResult<()> {
        let name = self.name();
        ensure!(
            DirtyBaseline::deserialize(&row["baseline_variant"])? == self,
            "Incorrect dirty baseline for {}/{}",
            row["points"],
            row["changed"]
        );
        let proof = &dirty["baseline_variants"][name];
        let artifacts = &dirty["products"][name];
        ensure!(
            dirty["baseline_commit"] == REVISION
                && dirty["baseline_source_sha256"] == ORIGINAL
                && dirty["baseline_overlay_sha256"] == OBSERVED,
            "Unexpected frozen dirty source"
        );
        let events = &dirty["cargo_events_sha256"][name];
        ensure!(
            valid_hash(events)
                && proof["cargo_events_sha256"] == *events
                && proof["artifacts"] == *artifacts
                && artifacts
                    .as_object()
                    .is_some_and(|entries| entries.len() == 3)
                && ["host", "image", "thingsboard"]
                    .iter()
                    .all(|key| valid_hash(&artifacts[key]))
                && artifacts["host"] != artifacts["image"]
                && artifacts["thingsboard"] != artifacts["host"]
                && artifacts["thingsboard"] != artifacts["image"],
            "Unbound dirty reference artifacts for {name}"
        );
        let source = &proof["effective_source_sha256"];
        match self {
            Self::Original => ensure!(
                source == OBSERVED && proof.get("cancellation_patch_sha256") == Some(&Value::Null),
                "Original dirty baseline has an unapproved change"
            ),
            Self::NativeWait => {
                let patch = root.join(NATIVE_WAIT_PATCH);
                ensure!(
                    patch.symlink_metadata()?.is_file()
                        && patch.canonicalize()? == patch
                        && digest(&patch)? == NATIVE_WAIT_SHA
                        && source == NATIVE_WAIT_SOURCE
                        && proof["cancellation_patch_sha256"] == NATIVE_WAIT_SHA
                        && proof["changed_files"] == json!(NATIVE_FILES),
                    "Wrong 10000/100 native wait correction"
                );
            }
            Self::CollectionRepair => {
                let patch = root.join(COLLECTION_REPAIR_PATCH);
                let rule = root.join(COLLECTION_POLICY);
                ensure!(
                    patch.symlink_metadata()?.is_file()
                        && patch.canonicalize()? == patch
                        && digest(&patch)? == COLLECTION_REPAIR_SHA
                        && rule.symlink_metadata()?.is_file()
                        && rule.canonicalize()? == rule
                        && digest(&rule)? == COLLECTION_POLICY_SHA
                        && proof["cancellation_patch_sha256"] == COLLECTION_REPAIR_SHA
                        && source == COLLECTION_REPAIR_SOURCE
                        && proof["changed_files"] == json!(COLLECTION_REPAIR_FILES),
                    "Wrong collection 100000 cancellation repair"
                );
            }
        }
        let pairs = row["pairs"]
            .as_array()
            .context("No dirty comparison pairs")?;
        ensure!(
            !pairs.is_empty()
                && pairs.iter().all(|pair| {
                    let baseline = &pair["results"]["baseline"];
                    baseline["source_sha256"] == *source
                        && baseline["products"] == *artifacts
                        && baseline["cargo_events_sha256"] == *events
                }),
            "Dirty baseline side changed for {name}"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Comparison, DirtyBaseline, Shape, NATIVE_FILES, NATIVE_WAIT_SHA, NATIVE_WAIT_SOURCE,
        OBSERVED, ORIGINAL, REVISION,
    };
    use anyhow::{Context, Result as AnyhowResult};
    use serde::Deserialize;
    use serde_json::{json, Value};
    use std::path::Path;

    /// The cancellation patch is ineffective as an override for every adjacent shape.
    #[test]
    fn only_three_exact_10000_100_comparisons_use_native_wait() -> AnyhowResult<()> {
        let mut matched = Vec::new();
        for suite in [
            Comparison::Foundation,
            Comparison::Lifecycle,
            Comparison::Collection,
            Comparison::Delivery,
        ] {
            for scope in ["fixed_dirty", "sparse_dirty", "zero_rules"] {
                for points in [1000, 10000, 100000] {
                    for changed in [1, 100] {
                        let row = json!({"scope":scope,"points":points,"changed":changed});
                        let Ok(shape) = Shape::deserialize(&row) else {
                            assert_eq!(scope, "zero_rules");
                            continue;
                        };
                        let selected = DirtyBaseline::for_shape(suite, shape);
                        if matches!(selected, Ok(Some(DirtyBaseline::NativeWait))) {
                            assert_eq!((scope, points, changed), ("fixed_dirty", 10000, 100));
                            matched.push(suite);
                        }
                        if suite == Comparison::Collection
                            && scope == "fixed_dirty"
                            && points == 100000
                        {
                            assert_eq!(selected?, Some(DirtyBaseline::CollectionRepair));
                        }
                    }
                }
            }
        }
        assert_eq!(
            matched,
            [
                Comparison::Foundation,
                Comparison::Lifecycle,
                Comparison::Collection
            ]
        );
        Ok(())
    }

    /// Replacing a side, the effective bytes or the overlay identity is always visible.
    #[test]
    fn native_wait_requires_the_three_postimages_and_real_product_binding() -> AnyhowResult<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .context("Missing workspace")?;
        let key = DirtyBaseline::NativeWait.name();
        let artifacts =
            json!({"image":"a".repeat(64),"host":"b".repeat(64),"thingsboard":"c".repeat(64)});
        let events = "d".repeat(64);
        let proof = json!({"cargo_events_sha256":events,"artifacts":artifacts,"changed_files":NATIVE_FILES,
            "cancellation_patch_sha256":NATIVE_WAIT_SHA,"effective_source_sha256":NATIVE_WAIT_SOURCE});
        let data = json!({"baseline_commit":REVISION,"baseline_source_sha256":ORIGINAL,"baseline_overlay_sha256":OBSERVED,
            "baseline_variants":{(key):proof},"products":{(key):artifacts},"cargo_events_sha256":{(key):events}});
        let baseline = json!({"source_sha256":NATIVE_WAIT_SOURCE,"products":artifacts,"cargo_events_sha256":events});
        let mut row = json!({"scope":"fixed_dirty","points":10000,"changed":100,"baseline_variant":key,
            "pairs":[{"results":{"baseline":baseline}}]});
        for suite in [
            Comparison::Foundation,
            Comparison::Lifecycle,
            Comparison::Collection,
        ] {
            let selected = DirtyBaseline::for_shape(suite, Shape::deserialize(&row)?)?
                .context("No native wait role")?;
            selected.verify(root, &data, &row)?;
            for field in [
                "cargo_events_sha256",
                "artifacts",
                "changed_files",
                "cancellation_patch_sha256",
                "effective_source_sha256",
            ] {
                let mut changed = data.clone();
                changed["baseline_variants"][key][field] = Value::Null;
                assert!(selected.verify(root, &changed, &row).is_err(), "{field}");
            }
        }
        row["pairs"][0]["results"]["baseline"]["products"]["image"] = json!("e".repeat(64));
        assert!(DirtyBaseline::NativeWait.verify(root, &data, &row).is_err());
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/dirty_reference.rs"]
mod repair_tests;
