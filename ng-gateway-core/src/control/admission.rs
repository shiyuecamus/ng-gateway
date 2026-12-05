//! Admission for the original control coordinator's validation and execution work.

use ng_gateway_domain::{
    domain::resource_quota::{
        control_admission::ControlAdmissionQuotaSnapshot, QuotaAmount, QuotaPolicyWitness,
        QuotaUsage,
    },
    error::{NGError, NGResult},
    settings::ControlAdmissionQuotaLimits,
};
use parking_lot::Mutex;
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    sync::Arc,
    time::SystemTime,
};
use uuid::Uuid;

/// The two original stages retire independently.
#[derive(Clone, Copy)]
pub(super) enum Stage {
    Preflight,
    Execution,
}

/// Categorical failure before the original operation factory.
pub(super) enum Refused {
    Count,
    Bytes,
}

/// One admission's logical reservations retained by its original work.
pub(crate) struct ControlAdmission {
    source: Arc<ControlAdmissionOwner>,
    stage: Stage,
    request_bytes: usize,
}

impl Debug for ControlAdmission {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("ControlAdmission")
            .field("request_bytes", &self.request_bytes)
            .finish_non_exhaustive()
    }
}

impl ControlAdmission {
    pub(crate) fn release(self) {
        drop(self);
    }
}

impl Drop for ControlAdmission {
    fn drop(&mut self) {
        let mut state = self.source.state.lock();
        let usage = state.stage_mut(self.stage);
        usage.count -= 1;
        usage.bytes -= self.request_bytes;
    }
}

#[derive(Default)]
struct StageUsage {
    count: usize,
    bytes: usize,
    peak_count: usize,
    peak_bytes: usize,
    refused_count: u64,
    refused_bytes: u64,
}

impl StageUsage {
    fn count(&self, limit: usize) -> QuotaUsage {
        QuotaUsage {
            limit: limit.into(),
            used: self.count.into(),
            peak: self.peak_count.into(),
            available: limit.saturating_sub(self.count).into(),
        }
    }

    fn bytes(&self, limit: usize) -> QuotaUsage {
        QuotaUsage {
            limit: limit.into(),
            used: self.bytes.into(),
            peak: self.peak_bytes.into(),
            available: limit.saturating_sub(self.bytes).into(),
        }
    }
}

struct State {
    revision: u64,
    task_capacity: usize,
    limits: ControlAdmissionQuotaLimits,
    preflight: StageUsage,
    execution: StageUsage,
}

impl State {
    fn stage_mut(&mut self, stage: Stage) -> &mut StageUsage {
        match stage {
            Stage::Preflight => &mut self.preflight,
            Stage::Execution => &mut self.execution,
        }
    }

    fn validate_publication(
        &self,
        owner: Uuid,
        expected: QuotaPolicyWitness,
        limits: ControlAdmissionQuotaLimits,
    ) -> NGResult<u64> {
        if expected.owner_id != owner || expected.policy_revision.0 != self.revision {
            return Err(NGError::ConfigurationConflict(
                "Control quota policy changed".into(),
            ));
        }
        if limits.max_request_bytes != self.limits.max_request_bytes {
            return Err(NGError::ConfigurationConflict(
                "Control per-request reservation changed in the startup source".into(),
            ));
        }
        self.revision
            .checked_add(1)
            .ok_or(NGError::ServiceUnavailable)
    }
}

/// Short lock guarding the two logical admission stages and their common policy revision.
pub(super) struct ControlAdmissionOwner {
    id: Uuid,
    state: Mutex<State>,
}

impl ControlAdmissionOwner {
    pub(super) fn new(limits: ControlAdmissionQuotaLimits, task_capacity: usize) -> Self {
        Self {
            id: Uuid::new_v4(),
            state: Mutex::new(State {
                revision: 1,
                task_capacity,
                limits,
                preflight: StageUsage::default(),
                execution: StageUsage::default(),
            }),
        }
    }

    pub(super) fn reserve(self: &Arc<Self>, stage: Stage) -> Result<ControlAdmission, Refused> {
        let mut state = self.state.lock();
        let limits = state.limits;
        let request_bytes = limits.max_request_bytes as usize;
        let (max_count, max_bytes) = match stage {
            Stage::Preflight => (limits.max_preflight, limits.max_preflight_bytes),
            Stage::Execution => (limits.max_pending, limits.max_pending_bytes),
        };
        let cell = state.stage_mut(stage);
        if cell.count >= max_count {
            cell.refused_count = cell.refused_count.saturating_add(1);
            return Err(Refused::Count);
        }
        let Some(bytes) = cell
            .bytes
            .checked_add(request_bytes)
            .filter(|next| *next <= max_bytes)
        else {
            cell.refused_bytes = cell.refused_bytes.saturating_add(1);
            return Err(Refused::Bytes);
        };
        cell.count += 1;
        cell.bytes = bytes;
        cell.peak_count = cell.peak_count.max(cell.count);
        cell.peak_bytes = cell.peak_bytes.max(cell.bytes);
        Ok(ControlAdmission {
            source: Arc::clone(self),
            stage,
            request_bytes,
        })
    }

    pub(super) fn snapshot(&self, accepting: bool) -> ControlAdmissionQuotaSnapshot {
        let state = self.state.lock();
        let limit = state.limits;
        let preflight = state.preflight.count(limit.max_preflight);
        let preflight_bytes = state.preflight.bytes(limit.max_preflight_bytes);
        let pending = state.execution.count(limit.max_pending);
        let bytes = state.execution.bytes(limit.max_pending_bytes);
        ControlAdmissionQuotaSnapshot {
            owner_id: self.id,
            policy_revision: QuotaAmount(state.revision),
            sampled_at: SystemTime::now().into(),
            accepting,
            preflight,
            preflight_bytes,
            pending,
            bytes,
            max_request_bytes: QuotaAmount(limit.max_request_bytes),
            refused_preflight_count: QuotaAmount(state.preflight.refused_count),
            refused_preflight_bytes: QuotaAmount(state.preflight.refused_bytes),
            refused_execution_count: QuotaAmount(state.execution.refused_count),
            refused_execution_bytes: QuotaAmount(state.execution.refused_bytes),
            draining: preflight.used.0 > preflight.limit.0
                || preflight_bytes.used.0 > preflight_bytes.limit.0
                || pending.used.0 > pending.limit.0
                || bytes.used.0 > bytes.limit.0,
        }
    }

    pub(super) fn registry_capacity(&self) -> usize {
        self.state.lock().task_capacity
    }

    /// Track allocated slots even when a later authority check prevents policy publication.
    pub(super) fn observe_task_capacity(&self, physical: usize) {
        let mut state = self.state.lock();
        state.task_capacity = state.task_capacity.max(physical);
    }

    pub(super) fn execution_counts(&self) -> (usize, usize) {
        let state = self.state.lock();
        (state.execution.count, state.limits.max_pending)
    }

    pub(super) fn validate(
        &self,
        expected: QuotaPolicyWitness,
        limits: ControlAdmissionQuotaLimits,
    ) -> NGResult<usize> {
        limits.validate()?;
        let state = self.state.lock();
        state.validate_publication(self.id, expected, limits)?;
        Ok(state.task_capacity)
    }

    pub(super) fn publish(
        &self,
        expected: QuotaPolicyWitness,
        limits: ControlAdmissionQuotaLimits,
        task_capacity: usize,
        allow: impl FnOnce() -> NGResult<()>,
    ) -> NGResult<u64> {
        let mut state = self.state.lock();
        let revision = state.validate_publication(self.id, expected, limits)?;
        if limits.task_capacity()? > task_capacity {
            return Err(NGError::ServiceUnavailable);
        }
        allow()?;
        state.task_capacity = state.task_capacity.max(task_capacity);
        state.revision = revision;
        state.limits = limits;
        Ok(revision)
    }
}
