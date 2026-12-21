//! Controlled installation and process experiments with independent endpoint and journal reads.
pub(super) mod abort;
pub(super) mod installation;
pub(super) mod manager;
mod retention;

use self::{abort::Fault, installation::Products, manager::Resolved};
use super::system::live::SystemRun;
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

/// Actual SQLite lifecycle records are triples. A UUID is always present even
/// when an interrupted publisher never sealed its forwarding watermark.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(try_from = "&str")]
struct RunId(Uuid);

impl TryFrom<&str> for RunId {
    type Error = AnyhowError;
    fn try_from(value: &str) -> AnyhowResult<Self> {
        let id = Uuid::parse_str(value)?;
        ensure!(
            id.get_version_num() == 4
                && id.hyphenated().encode_lower(&mut Uuid::encode_buffer()) == value,
            "Invalid canonical service run identity"
        );
        Ok(Self(id))
    }
}

#[derive(Deserialize)]
struct Slot(u8, RunId, Option<u64>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Drain {
    captured: u64,
    broker_acknowledged: u64,
    transport_flushed: u64,
    applied_locally: u64,
    not_applicable: u64,
    rejected: u64,
    unconfirmed: u64,
}

#[derive(Deserialize)]
#[serde(variant_identifier, rename_all = "snake_case")]
enum Exit {
    Clean,
    Failed,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Retirement {
    run_id: RunId,
    outcome: Exit,
    #[serde(deserialize_with = "Option::deserialize")]
    deliveries: Option<Drain>,
}

impl Retirement {
    fn verify(&self, run: RunId) -> AnyhowResult<()> {
        ensure!(
            matches!(self.outcome, Exit::Clean) && self.run_id == run,
            "Missing clean retirement of the recovered process"
        );
        if let Some(ledger) = &self.deliveries {
            let accounted = [
                ledger.broker_acknowledged,
                ledger.transport_flushed,
                ledger.applied_locally,
                ledger.not_applicable,
            ]
            .into_iter()
            .try_fold(0u64, u64::checked_add)
            .context("Delivery count overflow")?;
            ensure!(
                ledger.captured == accounted && ledger.unconfirmed == 0 && ledger.rejected == 0,
                "Service delivery drain was incomplete"
            );
        }
        Ok(())
    }
}

pub(super) fn exercise(job: &SystemRun<'_>, selected: Resolved<'_>) -> AnyhowResult<Value> {
    let inputs = &job.inputs;
    let work = &job.work;
    let products = Products::open(&job.host.directory)?;
    let native = installation::exercise(
        &work.join("installation"),
        &products,
        &inputs.validator,
        &job.peer,
        job.scope,
    )?;
    let fault = Fault::build(job.root, work, job.scope)?;
    let recovery = abort::exercise(
        &work.join("recovery"),
        &products.host,
        &inputs.validator,
        &fault,
        &job.peer,
        job.scope,
    )?;
    let service = manager::exercise(
        job.root,
        &work.join("manager"),
        &products.host,
        inputs,
        &job.peer,
        job.scope,
        selected,
    )?;
    Ok(json!({"native_installation":native,"abort_recovery":recovery,"systemd":service}))
}
