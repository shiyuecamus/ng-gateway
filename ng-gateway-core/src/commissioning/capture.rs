//! Ordered result aggregation. Synthetic selections and native samples never reach live ingress.

use super::{source::Acquisition, task::Job};
use crate::southward::commissioning::{
    page::{Page, Row},
    Session,
};
use chrono::Utc;
use ng_gateway_domain::{
    domain::commissioning::{candidate::validate_entry, task::Phase, Source},
    error::{engineering::EngineeringError, NGError, NGResult},
    json_bound::owned_value_bound,
};
use ng_gateway_models::commissioning::{binding::Installed, Coverage, Entry, SourceKind};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use ng_gateway_sdk::southward::commissioning::{Command, Setup};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    mem::size_of,
    time::{Duration, Instant},
};
use tokio::time;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// One task retains only the latest observation per exact role, coordinate and path.
struct Snapshot {
    entries: Vec<Entry>,
    by_path: HashMap<(String, String, Option<i64>), usize>,
    coverage: Coverage,
    dropped: u32,
    credit: ByteLease,
    bytes: Vec<usize>,
    limit: usize,
    stage: String,
}

impl Snapshot {
    fn new(budget: &ByteBudget, limit: usize) -> Self {
        Self {
            entries: Vec::new(),
            by_path: HashMap::new(),
            coverage: Coverage::default(),
            dropped: 0,
            credit: ByteLease::new(budget.clone()),
            bytes: Vec::new(),
            limit,
            stage: String::new(),
        }
    }

    /// The budget covers strings, decoded JSON and the two independent index backings.
    fn charge(entry: &Entry) -> NGResult<usize> {
        let failure = || EngineeringError::Capacity("retained engineering entry");
        let mut bytes = 2 * size_of::<Entry>()
            + 256
            + entry.native_id.capacity() * 2
            + entry.parent.capacity() * 2
            + entry.label.capacity()
            + [&entry.key, &entry.unit, &entry.unavailable]
                .into_iter()
                .flatten()
                .map(String::capacity)
                .sum::<usize>();
        bytes = bytes
            .checked_add(
                owned_value_bound(&entry.configuration, 16384)
                    .map_err(|_| failure())?
                    .0,
            )
            .ok_or_else(failure)?;
        if let Some(sample) = &entry.sample {
            bytes = bytes
                .checked_add(
                    sample
                        .origin
                        .as_ref()
                        .map_or(Some(0), |id| id.retained_heap_bytes())
                        .ok_or_else(failure)?
                        + sample
                            .quality
                            .as_ref()
                            .and_then(|quality| quality.raw.as_ref())
                            .map_or(Some(0), |raw| raw.retained_heap_bytes())
                            .ok_or_else(failure)?
                        + sample.source_time.as_ref().map_or(0, String::capacity)
                        + owned_value_bound(&sample.value, 16384)
                            .map_err(|_| failure())?
                            .0,
                )
                .ok_or_else(failure)?;
        }
        Ok(bytes)
    }

    /// Do not equate equal values or display names with an identical business signal.
    fn push(&mut self, mut row: Row) -> NGResult<()> {
        if !row.credit.is_admitted_by(self.credit.budget()) {
            return Err(EngineeringError::Integrity("foreign candidate row credit").into());
        }
        let entry = &row.entry;
        validate_entry(entry)?;
        let bytes = Self::charge(entry)?;
        if bytes > row.credit.bytes() && !row.credit.grow(bytes - row.credit.bytes()) {
            self.dropped = self.dropped.saturating_add(1);
            return Ok(());
        }
        // A configured OPC UA alias is a different projection of the same native read.
        let alias = Installed::read(&entry.configuration)
            .map_err(|_| EngineeringError::Integrity("incomplete observation identity"))?
            .map(|id| i64::from(id.point));
        let key = (entry.parent.clone(), entry.native_id.clone(), alias);
        if let Some(&index) = self.by_path.get(&key) {
            let prior = &self.entries[index];
            if prior.purpose != entry.purpose
                || prior.data_type != entry.data_type
                || prior.configuration != entry.configuration
            {
                self.entries[index].unavailable = Some("conflicting_native_definitions".into());
                self.dropped = self.dropped.saturating_add(1);
                return Ok(());
            }
            if prior.unavailable.as_deref() == Some("conflicting_native_definitions") {
                return Ok(());
            }
            let previous = self.bytes[index];
            self.entries[index] = row.entry;
            self.bytes[index] = bytes;
            let remaining = self
                .credit
                .bytes()
                .checked_sub(previous)
                .ok_or(EngineeringError::Integrity("candidate storage underflow"))?;
            if !self.credit.shrink_to(remaining) {
                return Err(EngineeringError::Integrity("candidate replacement charge").into());
            }
        } else if self.entries.len() < self.limit {
            self.by_path.insert(key, self.entries.len());
            self.bytes.push(bytes);
            self.entries.push(row.entry);
        } else {
            self.dropped = self.dropped.saturating_add(1);
            return Ok(());
        }
        // The old entry has been destroyed. Transfer the live row out of its
        // decode allowance, returning only its no-longer-needed construction peak.
        if !row.credit.shrink_to(bytes) || !self.credit.merge(&mut row.credit) {
            return Err(EngineeringError::Integrity("candidate receiving credit").into());
        }
        Ok(())
    }

    /// Native coverage is cumulative; host retention losses are tracked separately.
    fn absorb(&mut self, page: Page, job: &Job) -> NGResult<bool> {
        let skipped = page.visit(|row| self.push(row))?;
        self.dropped = self.dropped.saturating_add(skipped);
        self.stage = page.stage;
        self.coverage = page.coverage;
        let mut progress = job.progress.lock();
        progress.entries = u32::try_from(self.entries.len())?;
        progress.gaps = self.coverage.gaps.saturating_add(self.dropped);
        progress.generation.clone_from(&self.coverage.generation);
        Ok(page.more)
    }

    /// Only a fully qualified acquisition can advance a user's draft.
    async fn save(mut self, job: &mut Job, kind: SourceKind) -> NGResult<()> {
        let version = job.progress.lock().version;
        self.coverage.gaps = self.coverage.gaps.saturating_add(self.dropped);
        if self.coverage.gaps > 0 {
            self.coverage.complete = false;
            if self.coverage.reason.is_none() {
                self.coverage.reason = Some("host_retention_gap".into());
            }
        }
        self.coverage.endpoint = match &job.setup {
            Setup::Isolated(target) => Some(target.endpoint),
            Setup::Live(_) => None,
        };
        let mut digest = Sha256::new();
        for entry in &self.entries {
            let encoded = serde_json::to_vec(entry)?;
            digest.update(encoded.len().to_be_bytes());
            digest.update(&encoded);
        }
        let source = Source {
            retired: 0,
            id: Uuid::new_v4(),
            kind,
            label: self.stage.clone(),
            digest: digest.finalize().into(),
            asset: None,
            coverage: self.coverage,
            entries: self.entries.len(),
            created_ms: Utc::now().timestamp_millis(),
        };
        let id = source.id;
        let revision = job
            .service
            .attach(
                job.access,
                version,
                Acquisition {
                    source,
                    entries: self.entries,
                },
            )
            .await?;
        let mut progress = job.progress.lock();
        progress.version = revision;
        progress.source_id = Some(id);
        progress.browsed |= self.stage == "opcua_directory";
        progress.detail = Some(self.stage);
        if progress.phase == Phase::Reading {
            progress.phase = Phase::Connected;
        }
        Ok(())
    }
}

impl Job {
    /// Drain only local records until a stop or a fixed lease boundary.
    pub(super) async fn observe(&mut self, session: &Session) -> NGResult<()> {
        let mut snapshot = Snapshot::new(&self.budget, self.service.limits.max_candidates);
        // A local drain can already have consumed its page when Stop arrives.
        // Finish that bounded operation before detaching, even on revocation.
        let drain = CancellationToken::new();
        let mut more = false;
        loop {
            if self.stop.is_cancelled() || Instant::now() >= self.until {
                break;
            }
            if !more {
                tokio::select! {
                    biased;
                    _=self.stop.cancelled()=>break,
                    _=time::sleep_until(self.until.into())=>break,
                    _=time::sleep(Duration::from_millis(100))=>{}
                }
            }
            if self.stop.is_cancelled() || Instant::now() >= self.until {
                break;
            }
            let deadline = Instant::now() + self.service.timeout;
            let page = session.execute(Command::Next, deadline, &drain).await?;
            more = snapshot.absorb(page, self)?;
        }
        self.progress.lock().phase = Phase::Stopping;
        // The cleanup budget authorizes no new network actions. Stop first freezes
        // the producer boundary; the remaining pages can only drain the old window.
        let deadline = Instant::now() + self.service.timeout;
        let frozen = session.execute(Command::Stop, deadline, &drain).await?;
        let mut remaining = snapshot.absorb(frozen, self)?;
        while remaining {
            let page = session.execute(Command::Next, deadline, &drain).await?;
            remaining = snapshot.absorb(page, self)?;
        }
        session.check()?;
        self.access.deadline = Some(deadline);
        snapshot.save(self, SourceKind::Observation).await
    }

    /// A continuation belongs to this one explicit request, never a background traversal.
    pub(super) async fn directory(
        &mut self,
        session: &Session,
        first: Page,
        deadline: Instant,
    ) -> NGResult<()> {
        let mut snapshot = Snapshot::new(&self.budget, self.service.limits.max_candidates);
        let mut more = snapshot.absorb(first, self)?;
        let mut pages = 1usize;
        while more {
            if pages >= self.service.limits.max_candidates || self.stop.is_cancelled() {
                return Err(NGError::ConfigurationConflict(
                    "interrupted native directory".into(),
                ));
            }
            self.route()?;
            let page = session.execute(Command::Next, deadline, &self.stop).await?;
            more = snapshot.absorb(page, self)?;
            pages += 1;
        }
        self.route()?;
        session.check()?;
        snapshot.save(self, SourceKind::Isolated).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_models::commissioning::EntryKind;
    use serde_json::json;
    use std::error::Error;

    fn pending(budget: &ByteBudget, label: String) -> Result<Row, Box<dyn Error>> {
        Ok(Row {
            entry: Entry {
                parent: "4660".into(),
                native_id: "4660:1:1".into(),
                label,
                purpose: EntryKind::Point,
                key: None,
                data_type: None,
                unit: None,
                readable: true,
                writable: false,
                configuration: json!({"ioa":1,"typeId":1}),
                sample: None,
                unavailable: None,
            },
            credit: budget
                .reserve(64 * 1024)
                .ok_or("insufficient temporary allowance")?,
        })
    }

    #[test]
    fn replacement_transfers_existing_allowance_without_a_second_reservation(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(128 * 1024)?;
        let baseline = budget.used_bytes();
        let mut snapshot = Snapshot::new(&budget, 1);
        let foreign = ByteBudget::try_new(128 * 1024)?;
        assert!(matches!(
            snapshot.push(pending(&foreign, "foreign".into())?),
            Err(NGError::Engineering(EngineeringError::Integrity(_)))
        ));
        assert!(snapshot.entries.is_empty());
        for name in ["short".to_string(), "X".repeat(1024), "restored".into()] {
            let next = pending(&budget, name.clone())?;
            let remaining = budget.limit() - budget.used_bytes();
            let guard = budget.reserve(remaining).ok_or("missing pressure lease")?;
            snapshot.push(next)?;
            assert_eq!(snapshot.entries.len(), 1);
            assert_eq!(snapshot.entries[0].label, name);
            assert_eq!(snapshot.dropped, 0);
            assert_eq!(
                snapshot.credit.bytes(),
                Snapshot::charge(&snapshot.entries[0])?
            );
            assert_eq!(
                budget.used_bytes(),
                baseline + remaining + snapshot.credit.bytes()
            );
            drop(guard);
        }
        drop(snapshot);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }
}
