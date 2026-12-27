//! Corroborate broker traffic with the installed app's own quota and completion counters.
pub(super) mod commissioning;
use super::mqtt::Workload;
use crate::verify::evidence::read_json;
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
use uuid::Uuid;

/// The public quota API uses canonical decimal strings for lossless quantities.
#[derive(Copy, Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(try_from = "String", into = "String")]
struct Amount(u64);

impl From<Amount> for String {
    fn from(value: Amount) -> Self {
        value.0.to_string()
    }
}

impl TryFrom<String> for Amount {
    type Error = AnyhowError;
    fn try_from(text: String) -> AnyhowResult<Self> {
        let n = text.parse::<u64>()?;
        ensure!(n.to_string() == text, "Noncanonical quota amount");
        Ok(Self(n))
    }
}

#[derive(Deserialize, Serialize)]
struct Usage {
    used: Amount,
    peak: Amount,
    limit: Amount,
    available: Amount,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Retention {
    ordinary_bytes: Usage,
    refusals: BTreeMap<String, Amount>,
    ordinary_admission_refusals: BTreeMap<String, Amount>,
}

impl Retention {
    fn check(&self) -> AnyhowResult<()> {
        self.ordinary_bytes.check()?;
        refusals(&self.refusals, &self.ordinary_admission_refusals)
    }
}

impl Usage {
    fn check(&self) -> AnyhowResult<()> {
        let bytes = self;
        ensure!(
            bytes.limit.0 > 0
                && bytes.used.0 <= bytes.peak.0
                && bytes.peak.0 <= bytes.limit.0
                && bytes.used.0.checked_add(bytes.available.0) == Some(bytes.limit.0),
            "Invalid retained-byte meter"
        );
        Ok(())
    }
}

fn refusals(
    reservations: &BTreeMap<String, Amount>,
    admission: &BTreeMap<String, Amount>,
) -> AnyhowResult<()> {
    for (row, known) in [
        (
            reservations,
            [
                "latestSlots",
                "ordinaryEvents",
                "ordinaryRetainedBytes",
                "lifecycleDevices",
                "replySlots",
                "replyRetainedBytes",
            ]
            .as_slice(),
        ),
        (
            admission,
            [
                "mailboxFull",
                "mailboxWaitElapsed",
                "disconnectedBufferFull",
            ]
            .as_slice(),
        ),
    ] {
        ensure!(
            row.len() == known.len() && known.iter().all(|key| row.get(*key) == Some(&Amount(0))),
            "Missing or nonzero queue refusal counter"
        );
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Completions {
    broker_acknowledged: Amount,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    completions: Completions,
    has_pending_work: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Delivery {
    ordinary_attempt_limit: Amount,
    latest_attempt_limit: Amount,
    payload_limit_bytes: Amount,
    timeout_ms: Amount,
    retry_ms: Amount,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    app_id: u64,
    owner_id: Uuid,
    configuration_revision: Amount,
    connected: bool,
    accepting: bool,
    retention: Retention,
    progress: Progress,
    delivery: Delivery,
}

#[derive(Deserialize)]
struct App {
    id: u64,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Queues {
    apps: Vec<App>,
    initial: Vec<Snapshot>,
    #[serde(rename = "final")]
    final_: Vec<Snapshot>,
    drained: Vec<Snapshot>,
    #[serde(rename = "drainedAckBytes")]
    drained_ack_bytes: Option<[u64; 1]>,
}

impl Queues {
    pub(super) fn open(path: &Path, workload: Workload) -> AnyhowResult<Self> {
        Self::validate(
            read_json(path)?,
            workload,
            matches!(workload, Workload::Dirty(_)),
        )
    }

    /// Only an authenticated historical trace uses all acknowledgements up to exit.
    pub(super) fn historical(path: &Path, workload: Workload) -> AnyhowResult<Self> {
        let original: Value = read_json(path)?;
        ensure!(
            original.get("drainedAckBytes").is_none() && matches!(workload, Workload::Dirty(_)),
            "Wrong historical ACK cutoff"
        );
        Self::validate(serde_json::from_value(original)?, workload, false)
    }

    fn validate(queues: Self, workload: Workload, has_cutoff: bool) -> AnyhowResult<Self> {
        let (count, _, _, _) = workload.limits()?;
        let dirty = matches!(workload, Workload::Dirty(_));
        let payload = if dirty { 32768 } else { 262144 };
        ensure!(
            queues.apps.len() == count
                && queues.initial.len() == count
                && queues.final_.len() == count
                && queues.drained.len() == count
                && queues.drained_ack_bytes.is_some() == has_cutoff
                && queues.drained_ack_bytes.is_none_or(|[size]| size > 0),
            "Incomplete physical queue snapshots or cutoff"
        );
        let mut ids = BTreeSet::new();
        let mut owners = BTreeSet::new();
        for (i, app) in queues.apps.iter().enumerate() {
            let first = &queues.initial[i];
            ensure!(
                app.name == format!("foundation-fan-out-{i}")
                    && app.id > 0
                    && ids.insert(app.id)
                    && !first.owner_id.is_nil()
                    && owners.insert(first.owner_id),
                "Repeated or unrelated MQTT application owner"
            );
            for sample in [first, &queues.final_[i], &queues.drained[i]] {
                let policy = &sample.delivery;
                ensure!(
                    sample.connected
                        && sample.accepting
                        && sample.app_id == app.id
                        && sample.owner_id == first.owner_id
                        && sample.configuration_revision == first.configuration_revision
                        && policy.ordinary_attempt_limit.0 == 16
                        && policy.latest_attempt_limit.0 == 15
                        && policy.payload_limit_bytes.0 == payload
                        && policy.timeout_ms.0 == 30000
                        && policy.retry_ms.0 == 1000,
                    "Queue owner, revision or delivery policy changed"
                );
                sample.retention.check()?;
            }
        }
        Ok(queues)
    }

    pub(super) fn apps(&self) -> Vec<u64> {
        self.apps.iter().map(|app| app.id).collect()
    }

    pub(super) fn cutoff(&self) -> AnyhowResult<u64> {
        self.drained_ack_bytes
            .map(|[n]| n)
            .context("Missing acknowledged MQTT prefix")
    }

    pub(super) fn confirm(&self, acknowledged: &[u64]) -> AnyhowResult<Vec<Value>> {
        ensure!(
            acknowledged.len() == self.apps.len(),
            "Missing delivery count"
        );
        let mut checked = Vec::new();
        for (i, &count) in acknowledged.iter().enumerate() {
            let drained = &self.drained[i];
            let snapshots = [&self.initial[i], &self.final_[i], drained];
            let completed = snapshots.map(|s| s.progress.completions.broker_acknowledged.0);
            let [first, last, after] = completed;
            ensure!(
                count > 0
                    && first > 0
                    && first < last
                    && last <= after
                    && after >= count
                    && !drained.progress.has_pending_work,
                "A destination did not progress, confirm and drain"
            );
            let retained = snapshots.map(|s| &s.retention.ordinary_bytes);
            checked.push(json!({"app":drained.app_id,"owner":drained.owner_id,"revision":drained.configuration_revision,
                "retained":retained,"broker_completions":completed,"refusals":{"refusals":drained.retention.refusals,
                "ordinaryAdmissionRefusals":drained.retention.ordinary_admission_refusals}}));
        }
        Ok(checked)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Refusals {
    refusals: BTreeMap<String, Amount>,
    ordinary_admission_refusals: BTreeMap<String, Amount>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Summary {
    app: u64,
    owner: Uuid,
    revision: Amount,
    retained: [Usage; 3],
    broker_completions: [u64; 3],
    refusals: Refusals,
}

pub(super) fn verify(row: &Value, delivered: u64) -> AnyhowResult<()> {
    let evidence = Summary::deserialize(row)?;
    let [start, end, drain] = evidence.broker_completions;
    ensure!(
        evidence.app > 0
            && !evidence.owner.is_nil()
            && evidence.revision.0 > 0
            && delivered > 0
            && start > 0
            && start < end
            && end <= drain
            && drain >= delivered,
        "Unproven app queue delivery"
    );
    for usage in evidence.retained {
        usage.check()?;
    }
    refusals(
        &evidence.refusals.refusals,
        &evidence.refusals.ordinary_admission_refusals,
    )
}
