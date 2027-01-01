//! One admission contract for native progress and the terminal SQL event.

use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    domain::control::{intent::Structure, ControlCapacity, ControlOperationEvent},
    error::{NGError, NGResult},
};
use ng_gateway_models::control::{phase::ControlSendPhase, state::ControlOperationState};
use ng_gateway_repository::control_operation::{CompletionReport, ControlError};
use ng_gateway_sdk::{
    control::ControlOutcome,
    error::{DriverError, DriverResult},
};
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::io::{ErrorKind as StdErrorKind, Result as StdResult, Write};
use uuid::Uuid;

/// The ceiling is calculated from the original event grammar, before admitting an operation.
#[derive(Clone, Copy)]
pub(super) struct EvidenceBudget {
    bytes: u64,
    depth: usize,
    nodes: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum Completion<'a> {
    DriverCompletion(&'a ControlOutcome),
    DriverCompletionError(Reason<'a>),
}

struct Reason<'a>(&'a DriverError);
impl Serialize for Reason<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self.0)
    }
}

const EXCESS: &str = "Native control report exceeds the registered audit budget";

/// One driver invocation owns at most one prepared report. A busy writer
/// keeps the original receipt until the write commits or its owner retires.
#[derive(Default)]
pub(super) enum CompletionWrite {
    #[default]
    Pending,
    Prepared(CompletionReport),
    Recorded,
}

impl CompletionWrite {
    /// True only when this attempt made the completion durable.
    pub(super) async fn persist(
        &mut self,
        prepare: impl FnOnce() -> Result<CompletionReport, ControlError>,
    ) -> Result<bool, ControlError> {
        if matches!(self, Self::Pending) {
            *self = Self::Prepared(prepare()?);
        }
        let Self::Prepared(report) = self else {
            return Ok(false);
        };
        report.persist().await?;
        *self = Self::Recorded;
        Ok(true)
    }
}

impl EvidenceBudget {
    pub(super) fn new(capacity: &ControlCapacity) -> NGResult<Self> {
        let state = ControlOperationState::ALL
            .iter()
            .copied()
            .max_by_key(|state| state.as_str().len())
            .ok_or(NGError::ServiceUnavailable)?;
        let header = ControlOperationEvent {
            operation_id: Uuid::from_u128(1)
                .try_into()
                .map_err(|_| NGError::ServiceUnavailable)?,
            sequence: u64::MAX,
            previous_state: Some(state),
            state,
            phase: Some(ControlSendPhase::SelectWithValue),
            cancellation: None,
            actor: None,
            completion_fingerprint: Some([0xff; 32].into()),
            reason: ControlOperationEvent::COMPLETION_REASON.into(),
            evidence: None,
            recorded_at: DateTime::<Utc>::MAX_UTC,
        };
        // The optional evidence position currently contains JSON null.
        let header_bytes = serde_json::to_vec(&header)?.len() - b"null".len();
        let budget = Self {
            bytes: capacity.max_event_bytes.saturating_sub(header_bytes as u64),
            nodes: capacity.max_json_nodes,
            depth: capacity.max_json_depth,
        };
        if !budget.accepts(&Err(Self::violation())) {
            return Err(NGError::ConfigurationError(
                "control audit cannot retain a minimal uncertainty event".into(),
            ));
        }
        Ok(budget)
    }

    fn fits(&self, document: &impl Serialize) -> bool {
        let mut probe = Probe {
            remaining: *self,
            shape: Structure::default(),
        };
        serde_json::to_writer(&mut probe, document).is_ok() && probe.shape.complete()
    }

    /// Admission of an explicit driver-supplied worst case grants no send.
    pub(super) fn preflight(&self, declared: &Value) -> DriverResult<()> {
        if !declared.is_object() || !self.fits(declared) {
            return Err(DriverError::ResourceExhausted {
                resource: EXCESS.into(),
            });
        }
        Ok(())
    }

    /// Inspect the actual report before using it to choose any terminal state.
    pub(super) fn accepts(&self, result: &DriverResult<ControlOutcome>) -> bool {
        match result {
            Ok(value) => self.fits(&Completion::DriverCompletion(value)),
            Err(error) => self.fits(&Completion::DriverCompletionError(Reason(error))),
        }
    }

    pub(super) fn violation() -> DriverError {
        DriverError::InvalidStateError(EXCESS.into())
    }
}

/// No diagnostic string or driver buffer is allocated to discover an oversized report.
struct Probe {
    remaining: EvidenceBudget,
    shape: Structure,
}
impl Write for Probe {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.remaining.bytes = self
            .remaining
            .bytes
            .checked_sub(bytes.len() as u64)
            .ok_or(StdErrorKind::InvalidData)?;
        if !self
            .shape
            .observe(bytes, self.remaining.depth, self.remaining.nodes)
        {
            return Err(StdErrorKind::InvalidData.into());
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_domain::settings::ControlSettings;
    use serde_json::json;

    #[test]
    fn escaped_payload_matches_exact_ceiling_and_refuses_each_excess() -> NGResult<()> {
        let mut budget = EvidenceBudget::new(&ControlCapacity::from(&ControlSettings::default()))?;
        let document = json!({"driverCompletion":{"evidence":["\n\0\"界",true]}});
        let size = serde_json::to_vec(&document)?.len() as u64;
        for limit in [size - 1, size, size + 1] {
            budget.bytes = limit;
            assert_eq!(budget.preflight(&document).is_ok(), limit >= size);
        }
        budget.depth = 3;
        assert!(budget.preflight(&document).is_err());
        budget.depth = 4;
        budget.nodes = 4;
        assert!(budget.preflight(&document).is_err());
        budget.nodes = 5;
        assert!(budget.preflight(&document).is_ok());
        Ok(())
    }
}
