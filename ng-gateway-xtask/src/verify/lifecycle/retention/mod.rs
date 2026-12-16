//! Verify a retained native runtime across a refused upload and one clean restart.
use super::{
    installation::{Step, Terminal},
    manager::RunId,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{de::Error as _, Deserialize, Deserializer};
use serde_json::Value;
use uuid::Uuid;

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Role {
    Driver,
    Plugin,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sizes {
    driver: u64,
    plugin: u64,
}

impl Sizes {
    fn bytes(&self, role: Role) -> u64 {
        match role {
            Role::Driver => self.driver,
            Role::Plugin => self.plugin,
        }
    }
}

// The management API encodes quotas as canonical decimal strings. Native
// installation observations use JSON integers and never take this path.
fn amount<'de, D: Deserializer<'de>>(input: D) -> Result<u64, D::Error> {
    let text = <&str>::deserialize(input)?;
    if !text.bytes().all(|b| b.is_ascii_digit()) || (text.starts_with('0') && text.len() > 1) {
        return Err(D::Error::custom("Noncanonical quota"));
    }
    text.parse().map_err(D::Error::custom)
}

#[derive(Deserialize)]
struct Usage {
    #[serde(deserialize_with = "amount")]
    used: u64,
    #[serde(deserialize_with = "amount")]
    limit: u64,
    #[serde(deserialize_with = "amount")]
    peak: u64,
    #[serde(deserialize_with = "amount")]
    available: u64,
}

impl Usage {
    fn consistent(&self) -> bool {
        self.used <= self.peak
            && self.peak <= self.limit
            && self.used.checked_add(self.available) == Some(self.limit)
    }
}

// The HTTP responses are projections of extensible public APIs.
#[derive(Deserialize)]
struct Previous<'a> {
    run_id: RunId,
    outcome: &'a str,
}

#[derive(Deserialize)]
struct Lifecycle<'a> {
    live: bool,
    management_ready: bool,
    persistence_ready: bool,
    #[serde(deserialize_with = "amount")]
    managed_bytes_used: u64,
    #[serde(deserialize_with = "amount")]
    managed_bytes_limit: u64,
    #[serde(deserialize_with = "amount")]
    runtime_bytes_used: u64,
    #[serde(deserialize_with = "amount")]
    runtime_bytes_limit: u64,
    run_id: RunId,
    #[serde(borrow, deserialize_with = "Option::deserialize")]
    previous_run: Option<Previous<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Native {
    owner_id: Uuid,
    accepting: bool,
    images: Usage,
    bytes: Usage,
    runtimes: Usage,
    plugin_worker_threads: u16,
    plugin_max_blocking_threads: u16,
    #[serde(deserialize_with = "amount")]
    refused_runtimes: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Http {
    owner_id: Uuid,
    requests: Usage,
}

#[derive(Deserialize)]
struct Rss {
    #[serde(deserialize_with = "amount")]
    bytes: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample<'a> {
    #[serde(borrow)]
    lifecycle: Lifecycle<'a>,
    native: Native,
    http: Http,
    #[serde(deserialize_with = "Option::deserialize")]
    rss: Option<Rss>,
}

impl Sample<'_> {
    fn verify(&self, capacity: u64, phase: &str) -> AnyhowResult<()> {
        let life = &self.lifecycle;
        let native = &self.native;
        ensure!(
            life.live
                && life.management_ready
                && life.persistence_ready
                && life.managed_bytes_limit == capacity
                && (1..=capacity).contains(&life.managed_bytes_used)
                && (1..=life.runtime_bytes_limit).contains(&life.runtime_bytes_used)
                && native.accepting
                && native.runtimes.limit == 1
                && native.plugin_worker_threads == 1
                && native.plugin_max_blocking_threads == 2
                && !native.owner_id.is_nil()
                && !self.http.owner_id.is_nil()
                && native.runtimes.consistent()
                && native.bytes.consistent()
                && native.images.consistent()
                && self.http.requests.consistent(),
            "Invalid runtime state at {phase}"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Installed<'a> {
    id: i64,
    path: &'a str,
    sha256: &'a str,
}

#[derive(Deserialize)]
struct Problem<'a> {
    error: &'a str,
    message: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Refusal<'a> {
    status: u16,
    #[serde(borrow)]
    body: Problem<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation<'a> {
    managed_mib: u16,
    terminal: Terminal,
    old_role: Role,
    next_role: Role,
    old_image: &'a str,
    next_image: &'a str,
    sizes: Sizes,
    pending_upload_bytes: Sizes,
    #[serde(borrow)]
    registered: Installed<'a>,
    #[serde(borrow)]
    initial: Sample<'a>,
    #[serde(borrow)]
    retained: Sample<'a>,
    #[serde(borrow)]
    overlap: Sample<'a>,
    #[serde(borrow)]
    blocked: Sample<'a>,
    #[serde(borrow)]
    capacity_refusal: Refusal<'a>,
    #[serde(borrow)]
    after_restart: Sample<'a>,
}

impl Observation<'_> {
    fn verify(&self) -> AnyhowResult<()> {
        let terminal = &self.terminal;
        let driver = terminal.products.image.as_str();
        let plugin = terminal.products.thingsboard.as_str();
        let (old, next, prior, new) = match self.managed_mib {
            64 => (Role::Driver, Role::Plugin, driver, plugin),
            512 => (Role::Plugin, Role::Driver, plugin, driver),
            _ => anyhow::bail!("Unknown managed memory profile"),
        };
        let registered = &self.registered;
        ensure!(
            terminal.managed_mib == Some(self.managed_mib)
                && (self.old_role, self.next_role) == (old, next)
                && self.old_image == prior
                && self.next_image == new
                && registered.sha256 == new
                && registered.id > 0
                && !registered.path.is_empty(),
            "Wrong runtime profile or image order"
        );
        let capacity = u64::from(self.managed_mib) * 1024 * 1024;
        let first = &self.initial;
        for (phase, sample) in [
            ("initial", first),
            ("retained", &self.retained),
            ("overlap", &self.overlap),
            ("blocked", &self.blocked),
        ] {
            sample.verify(capacity, phase)?;
            ensure!(
                sample.lifecycle.run_id == first.lifecycle.run_id
                    && sample.lifecycle.previous_run.is_none()
                    && sample.native.owner_id == first.native.owner_id
                    && sample.http.owner_id == first.http.owner_id,
                "Different current installation at {phase}"
            );
        }
        ensure!(
            first.rss.as_ref().is_some_and(|rss| rss.bytes > 0)
                && first.native.runtimes.used == 0
                && first.native.images.used == 0
                && first.native.bytes.used == 0,
            "Missing initial runtime state"
        );
        let old_size = self.sizes.bytes(old);
        let next_size = self.sizes.bytes(next);
        let before = &self.retained.native;
        ensure!(
            [before, &self.overlap.native]
                .into_iter()
                .all(|s| s.runtimes.used == 1
                    && s.images.used == 1
                    && s.bytes.used == old_size
                    && s.refused_runtimes == first.native.refused_runtimes)
                && self.overlap.http.requests.used >= 2
                && (1..=old_size).contains(&self.pending_upload_bytes.bytes(old))
                && (1..=next_size).contains(&self.pending_upload_bytes.bytes(next)),
            "Unverified upload overlap"
        );
        let blocked = &self.blocked.native;
        let refusal = &self.capacity_refusal;
        ensure!(refusal.status == 503 && refusal.body.error == "Service Unavailable"
            && refusal.body.message == format!("all {} plugin runtime slots are bound; restart with a larger runtime profile", blocked.runtimes.limit)
            && blocked.runtimes.used == 1 && blocked.images.used == 2
            && old_size.checked_add(next_size) == Some(blocked.bytes.used)
            && before.refused_runtimes.checked_add(1) == Some(blocked.refused_runtimes),
            "Missing retained runtime refusal");
        let after = &self.after_restart;
        after.verify(capacity, "after_restart")?;
        ensure!(
            after.lifecycle.run_id != first.lifecycle.run_id
                && after
                    .lifecycle
                    .previous_run
                    .as_ref()
                    .is_some_and(|previous| previous.run_id == first.lifecycle.run_id
                        && previous.outcome == "clean")
                && after.native.owner_id != first.native.owner_id
                && after.http.owner_id != first.http.owner_id
                && after.native.runtimes.used == 1
                && after.native.images.used == 1
                && after.native.refused_runtimes == 0
                && after.native.bytes.used == next_size,
            "Unverified recovered runtime"
        );
        Ok(())
    }
}

pub(super) fn verify(record: &Value) -> AnyhowResult<()> {
    let observation =
        Observation::deserialize(record).context("Invalid installation observation")?;
    observation.terminal.verify(&[Step::Retain, Step::Reopen])?;
    observation.verify()
}

#[cfg(test)]
#[path = "../../../../tests/unit/runtime_retention.rs"]
mod tests;
