//! Controlled installation and process experiments with independent endpoint and journal reads.
pub(super) mod abort;
pub(super) mod installation;
pub(super) mod manager;
mod retention;

use self::{abort::Fault, installation::Products, manager::Manager};
use super::system::live::SystemRun;
use anyhow::Result as AnyhowResult;
use serde_json::{json, Value};

pub(super) fn exercise(job: &SystemRun<'_>, selected: Manager<'_>) -> AnyhowResult<Value> {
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
