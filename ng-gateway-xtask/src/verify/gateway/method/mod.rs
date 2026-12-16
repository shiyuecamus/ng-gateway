//! Keep zero-rule historical evidence and the lifecycle-only denominator guard at the owning suite.
use super::{
    reference::{COLLECTION_REPAIR_PATCH, COLLECTION_REPAIR_SHA},
    staging::Overlay,
};
use crate::{
    build_artifacts,
    verify::{abi::digest, evidence::decode, Comparison},
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};

const METHOD: &str =
    "ng-gateway-xtask/verification/performance/lifecycle-zero-rule-cancellation.json";
const ORIGINAL: &[u8] =
    include_bytes!("../../../../verification/performance/lifecycle-zero-rule-cancellation.json");
const SHA: &str = "e9a42828ebcfde73a4794893c4146027ae17ad774f353eda5283c6f46b0e6fa3";

impl Comparison {
    pub(in crate::verify) fn name(self) -> &'static str {
        match self {
            Self::Foundation => "foundation",
            Self::Lifecycle => "lifecycle",
            Self::Collection => "collection",
            Self::Delivery => "delivery",
        }
    }
}

impl TryFrom<&str> for Comparison {
    type Error = AnyhowError;
    fn try_from(value: &str) -> AnyhowResult<Self> {
        [
            Self::Foundation,
            Self::Lifecycle,
            Self::Collection,
            Self::Delivery,
        ]
        .into_iter()
        .find(|suite| suite.name() == value)
        .context("Unregistered Gateway comparison")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InputMode {
    Current,
    Historical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ZeroRole {
    Original,
    Repaired,
}

impl ZeroRole {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Original => "baseline",
            Self::Repaired => "baseline-repaired",
        }
    }

    pub(super) fn overlay(self) -> Overlay {
        match self {
            Self::Original => Overlay::Zero,
            Self::Repaired => Overlay::ZeroRepair,
        }
    }
}

/// The rates and all six distinct source hashes are independent of the submitted measurement.
fn original(data: &Value) -> AnyhowResult<()> {
    ensure!(
        data == &decode::<Value>(ORIGINAL)?
            && data["id"] == "lifecycle-zero-rules-10000-cancellation-v2"
            && data["points"] == 10000
            && data["reference_statistic"] == "maximum_of_original_cohort_medians",
        "Invalid lifecycle historical method or original windows"
    );
    let mut identities = BTreeSet::new();
    for (name, windows, receipts) in [
        ("foundation-cancellation-evaluation", 5, 5),
        ("lifecycle-registered-preflight", 4, 1),
    ] {
        let cohort = &data["original_cohorts"][name];
        ensure!(
            cohort["scheduled_pairs"] == 5
                && cohort["original_points_per_second"]
                    .as_array()
                    .is_some_and(|values| values.len() == windows
                        && values.iter().all(|n| n.as_u64().is_some_and(|v| v > 0)))
                && cohort["receipt_sha256"]
                    .as_array()
                    .is_some_and(|hashes| hashes.len() == receipts
                        && hashes.iter().all(|hash| hash.as_str().is_some_and(|s| {
                            build_artifacts::is_sha256(s) && identities.insert(s)
                        }))),
            "Invalid lifecycle historical observations"
        );
    }
    Ok(())
}

pub(super) fn verify_guard(method: &Value) -> AnyhowResult<()> {
    let mut evidence = method.clone();
    let patch = evidence
        .as_object_mut()
        .context("No lifecycle methodology")?
        .remove("patch_sha256");
    ensure!(
        patch == Some(json!(COLLECTION_REPAIR_SHA)),
        "Wrong lifecycle correction"
    );
    original(&evidence)
}

pub(super) struct Method {
    lifecycle: Option<Value>,
}

impl Method {
    pub(super) fn load(root: &Path, suite: Comparison) -> AnyhowResult<Self> {
        let lifecycle = if suite == Comparison::Lifecycle {
            let path = root.join(METHOD);
            ensure!(
                path.canonicalize()? == path && path.is_file() && digest(&path)? == SHA,
                "Changed lifecycle policy file"
            );
            let mut method: Value = decode(ORIGINAL)?;
            original(&method)?;
            method["patch_sha256"] = json!(COLLECTION_REPAIR_SHA);
            Some(method)
        } else {
            None
        };
        Ok(Self { lifecycle })
    }

    pub(super) fn inputs(&self) -> BTreeSet<&'static str> {
        let mut files = BTreeSet::from([COLLECTION_REPAIR_PATCH]);
        if self.lifecycle.is_some() {
            files.insert(METHOD);
        }
        files
    }

    pub(super) fn guarded(&self, points: u64) -> bool {
        self.lifecycle.is_some() && points == 10_000
    }

    pub(super) fn select(&self, points: u64) -> AnyhowResult<ZeroRole> {
        match points {
            100000 => Ok(ZeroRole::Repaired),
            10000 if self.guarded(points) => Ok(ZeroRole::Repaired),
            1000 | 10000 => Ok(ZeroRole::Original),
            _ => anyhow::bail!("Unknown zero-rule scale"),
        }
    }

    pub(super) fn header(&self) -> AnyhowResult<Value> {
        if let Some(guard) = &self.lifecycle {
            verify_guard(guard)?;
            Ok(json!({"schema_version":5,"baseline_method":guard}))
        } else {
            Ok(json!({"schema_version":3}))
        }
    }

    pub(super) fn check(&self, index: &Value, mode: InputMode) -> AnyhowResult<()> {
        let version = match (mode, &self.lifecycle) {
            (InputMode::Historical, None) => 2,
            (InputMode::Historical, Some(_)) => {
                anyhow::bail!("Archived measurement cannot claim lifecycle guard")
            }
            (InputMode::Current, _) => self.header()?["schema_version"]
                .as_u64()
                .context("Missing zero-rule version")?,
        };
        ensure!(
            index["schema_version"] == version
                && index.get("baseline_method") == self.lifecycle.as_ref(),
            "Zero-rule receipt used an unregistered baseline method"
        );
        Ok(())
    }

    pub(super) fn selection(&self, scale: &Value) -> AnyhowResult<()> {
        let points = scale["points"].as_u64().context("Missing physical scale")?;
        let role = self.select(points)?;
        ensure!(
            scale["baseline_role"] == role.name()
                && scale["baseline_observed_source_sha256"] == role.overlay().hash()
                && scale.get("original_rate_guard").is_some() == self.guarded(points),
            "Wrong zero-rule role, observation source or lifecycle guard at {points}"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/lifecycle_reference.rs"]
mod tests;
