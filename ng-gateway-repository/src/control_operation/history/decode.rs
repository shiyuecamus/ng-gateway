//! Original immediate field order for complete history records.
//!
//! SQL strings retain String's original compatibility checks. Value and typed
//! JSON decoding remain native; only successful result backing joins the local
//! output lease. Native backend errors remain their existing SQLx boundary.

use super::typed::HistoryJson;
use crate::{
    control_operation::{self, snapshot, ControlError},
    native_text::{self, TextError},
};
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    domain::control::{intent::OriginalIntent, ControlOperation, ControlOperationEvent},
    json_copy,
};
use ng_gateway_models::{
    control::{phase::ControlSendPhase, state::ControlOperationState},
    identity::OperationId,
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use sea_orm::{DbErr, QueryResult};
use serde::de::value::Error as ValueError;
use std::{alloc::Layout, str::FromStr};

/// One local result lease survives every partial operation/event value.
/// Its owner is declared before all output values and merges only after history succeeds.
pub(in crate::control_operation) struct Receiving<'a> {
    output: &'a mut ByteLease,
    receiving: &'a Shared<DataLease>,
}
impl<'a> Receiving<'a> {
    /// Borrow the caller's temporary result sink and final diagnostic owner.
    pub(in crate::control_operation) fn new(
        output: &'a mut ByteLease,
        receiving: &'a Shared<DataLease>,
    ) -> Self {
        Self { output, receiving }
    }

    /// Decode all21 public fields, binding limits at their original position,
    /// and all six trailing StoredOperation limits before publishing any value.
    pub(in crate::control_operation) fn operation(
        &mut self,
        row: &QueryResult,
    ) -> Result<ControlOperation, ControlError> {
        let operation = ControlOperation {
            operation_id: self.uuid(self.text(row, "operation_id")?)?,
            principal: self.string(self.text(row, "principal")?)?,
            scope: self.string(self.text(row, "scope")?)?,
            idempotency_key: {
                let key = self.text(row, "idempotency_key")?;
                let size = (key.len().min(256) + 2 * size_of::<usize>())
                    .next_multiple_of(align_of::<usize>());
                if !self.output.grow(size) {
                    return Err(ControlError::ReceivingCapacity);
                }
                key.parse()
                    .map_err(|_| self.invalid("invalid control business key"))?
            },
            client_request: {
                let raw = self.text(row, "client_request")?;
                let mut receipt = self
                    .receiving
                    .budget()
                    .reserve(
                        raw.len()
                            .checked_mul(3)
                            .and_then(|n| n.checked_add(512))
                            .ok_or(ControlError::ReceivingCapacity)?,
                    )
                    .ok_or(ControlError::ReceivingCapacity)?;
                let intent: OriginalIntent = serde_json::from_str(raw)?;
                if !receipt.shrink_to(intent.backing()) || !self.output.merge(&mut receipt) {
                    return Err(ControlError::ReceivingCapacity);
                }
                intent
            },
            fingerprint: self
                .text(row, "fingerprint")?
                .parse()
                .map_err(|_| self.invalid("invalid intent fingerprint"))?,
            completion_fingerprint: self
                .optional_text(row, "completion_fingerprint")?
                .map(str::parse)
                .transpose()
                .map_err(|_| self.invalid("invalid completion fingerprint"))?,
            cancellation: match self.optional_text(row, "cancellation_json")? {
                Some(text) => {
                    Some(HistoryJson::new(text, self.receiving).cancellation(self.output)?)
                }
                None => None,
            },
            target_snapshot: snapshot::read(
                self.text(row, "target_snapshot")?,
                self.output,
                self.receiving.budget(),
            )?,
            channel_id: row
                .try_get::<i32>("", "channel_id")?
                .try_into()
                .map_err(|_| self.invalid("invalid stored channel_id"))?,
            device_id: row
                .try_get::<i32>("", "device_id")?
                .try_into()
                .map_err(|_| self.invalid("invalid stored device_id"))?,
            authority_binding_revision: row
                .try_get::<i64>("", "authority_binding_revision")?
                .try_into()
                .map_err(|_| self.invalid("invalid stored authority_binding_revision"))?,
            binding: {
                // Do not read either limit before native binding JSON succeeds.
                let parsed =
                    HistoryJson::new(self.text(row, "binding_json")?, self.receiving).binding()?;
                let max_footprints =
                    usize::try_from(self.positive(row.try_get("", "max_footprints")?)?)
                        .map_err(|_| self.invalid("invalid stored footprint limit"))?;
                let max_binding_bytes =
                    usize::try_from(self.positive(row.try_get("", "max_binding_bytes")?)?)
                        .map_err(|_| self.invalid("invalid stored binding limit"))?;
                parsed.normalize(max_footprints, max_binding_bytes, self.output)?
            },
            configuration_revision: row
                .try_get::<i64>("", "configuration_revision")?
                .try_into()
                .map_err(|_| self.invalid("invalid stored configuration_revision"))?,
            deadline: self.date(row, "deadline")?,
            state: self.state(self.text(row, "state")?)?,
            phase: self.optional_phase(self.optional_text(row, "phase")?)?,
            phase_mask: u8::try_from(row.try_get::<i32>("", "phase_mask")?)
                .map_err(|_| self.invalid("invalid stored phase mask"))?,
            event_count: self.nonnegative(row.try_get("", "event_count")?)?,
            created_at: self.date(row, "created_at")?,
            updated_at: self.date(row, "updated_at")?,
        };
        // Their values are not public history fields, but the original load
        // requires these six checks in precisely this initializer order.
        let _max_events = self.positive(row.try_get("", "max_events")?)?;
        let _max_event_bytes = self.positive(row.try_get("", "max_event_bytes")?)?;
        let _remaining_bytes = self.nonnegative(row.try_get("", "remaining_bytes")?)?;
        let _max_request_bytes = self.positive(row.try_get("", "max_request_bytes")?)?;
        let _max_json_depth = usize::try_from(self.positive(row.try_get("", "max_json_depth")?)?)
            .map_err(|_| self.invalid("invalid stored JSON depth"))?;
        let _max_json_nodes = usize::try_from(self.positive(row.try_get("", "max_json_nodes")?)?)
            .map_err(|_| self.invalid("invalid stored JSON nodes"))?;
        control_operation::validate_resolution(&operation)?;
        Ok(operation)
    }

    /// Receive event rows only after their complete native result stream has drained.
    pub(super) fn events(
        &mut self,
        mut rows: Buffer<Option<QueryResult>>,
    ) -> Result<Vec<ControlOperationEvent>, ControlError> {
        let count = rows.len();
        let bytes = Layout::array::<ControlOperationEvent>(count)
            .map_err(|_| ControlError::ReceivingCapacity)?
            .size();
        self.grow(bytes)?;
        let mut events = Vec::new();
        events
            .try_reserve_exact(count)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        if events.capacity() != count {
            return Err(ControlError::ReceivingCapacity);
        }
        for selected in rows.iter_mut() {
            let row = selected
                .take()
                .ok_or_else(|| self.invalid("control history unexpectedly lacks an event row"))?;
            events.push(self.event(&row)?);
        }
        Ok(events)
    }

    fn event(&mut self, row: &QueryResult) -> Result<ControlOperationEvent, ControlError> {
        Ok(ControlOperationEvent {
            operation_id: self.uuid(self.text(row, "operation_id")?)?,
            sequence: self.positive(row.try_get("", "sequence")?)?,
            completion_fingerprint: self
                .optional_text(row, "completion_fingerprint")?
                .map(str::parse)
                .transpose()
                .map_err(|_| self.invalid("invalid completion fingerprint"))?,
            cancellation: match self.optional_text(row, "cancellation_json")? {
                Some(text) => {
                    Some(HistoryJson::new(text, self.receiving).cancellation(self.output)?)
                }
                None => None,
            },
            previous_state: self.optional_state(self.optional_text(row, "previous_state")?)?,
            state: self.state(self.text(row, "state")?)?,
            phase: self.optional_phase(self.optional_text(row, "phase")?)?,
            actor: self.optional_string(self.optional_text(row, "actor")?)?,
            reason: self.string(self.text(row, "reason")?)?,
            evidence: match self.optional_text(row, "evidence")? {
                Some(text) => Some(json_copy::parse_into(self.receiving, text, self.output)?),
                None => None,
            },
            recorded_at: self.date(row, "recorded_at")?,
        })
    }

    fn grow(&mut self, bytes: usize) -> Result<(), ControlError> {
        if self.output.grow(bytes) {
            Ok(())
        } else {
            Err(ControlError::ReceivingCapacity)
        }
    }

    fn string(&mut self, value: &str) -> Result<String, ControlError> {
        self.grow(value.len())?;
        let mut text = String::new();
        text.try_reserve_exact(value.len())
            .map_err(|_| ControlError::ReceivingCapacity)?;
        if text.capacity() != value.len() {
            return Err(ControlError::ReceivingCapacity);
        }
        text.push_str(value);
        Ok(text)
    }

    fn optional_string(&mut self, value: Option<&str>) -> Result<Option<String>, ControlError> {
        value.map(|value| self.string(value)).transpose()
    }

    fn text_error(error: TextError) -> ControlError {
        match error {
            TextError::Database(error) => error.into(),
            TextError::Capacity => ControlError::ReceivingCapacity,
        }
    }

    fn optional_text<'r>(
        &self,
        row: &'r QueryResult,
        column: &'static str,
    ) -> Result<Option<&'r str>, ControlError> {
        // This deliberately is String-compatible SQL TEXT, not Json<T>'s wider
        // TEXT/BLOB compatibility. Original from_str runs after this check.
        match native_text::text(row, column) {
            Err(error) if error.is_column_missing() => Ok(None),
            result => result.map_err(Self::text_error),
        }
    }

    fn text<'r>(
        &self,
        row: &'r QueryResult,
        column: &'static str,
    ) -> Result<&'r str, ControlError> {
        // Required fields must preserve ColumnNotFound instead of converting it to NULL.
        native_text::text(row, column)
            .map_err(Self::text_error)?
            .ok_or_else(|| self.null(column))
    }

    fn null(&self, column: &'static str) -> ControlError {
        match self.receiving.format(format_args!(
            "A null value was encountered while decoding {column:?}"
        )) {
            Ok(text) => ControlError::Database(DbErr::Type(text)),
            Err(_) => ControlError::ReceivingCapacity,
        }
    }

    fn date(&self, row: &QueryResult, column: &'static str) -> Result<DateTime<Utc>, ControlError> {
        native_text::date(row, column, self.receiving)
            .map_err(Self::text_error)?
            .ok_or_else(|| self.null(column))
    }

    fn invalid(&self, reason: &'static str) -> ControlError {
        match self.receiving.format(format_args!("{reason}")) {
            Ok(text) => ControlError::InvalidInput(text),
            Err(_) => ControlError::ReceivingCapacity,
        }
    }

    fn uuid(&self, text: &str) -> Result<OperationId, ControlError> {
        OperationId::from_str(text).map_err(|_| self.invalid("invalid stored operation UUID"))
    }

    fn nonnegative(&self, value: i64) -> Result<u64, ControlError> {
        u64::try_from(value).map_err(|_| self.invalid("negative persisted control counter"))
    }

    fn positive(&self, value: i64) -> Result<u64, ControlError> {
        let number = self.nonnegative(value)?;
        if number == 0 {
            Err(self.invalid("zero persisted control counter"))
        } else {
            Ok(number)
        }
    }

    fn enum_work(&self, text: &str, variants: &[&str]) -> Result<ByteLease, ControlError> {
        let mut bytes = "unknown variant `"
            .len()
            .checked_add(text.len())
            .and_then(|n| n.checked_add("`, expected one of ".len()))
            .ok_or(ControlError::ReceivingCapacity)?;
        for (index, variant) in variants.iter().enumerate() {
            bytes = bytes
                .checked_add(variant.len())
                .and_then(|n| n.checked_add(2))
                .and_then(|n| n.checked_add(if index == 0 { 0 } else { 2 }))
                .ok_or(ControlError::ReceivingCapacity)?;
        }
        self.receiving
            .budget()
            .reserve(text_peak(bytes)?)
            .ok_or(ControlError::ReceivingCapacity)
    }

    fn enum_error(&self, error: ValueError) -> ControlError {
        match self.receiving.format(format_args!("{error}")) {
            Ok(text) => ControlError::Database(DbErr::Type(text)),
            Err(_) => ControlError::ReceivingCapacity,
        }
    }

    fn state(&self, text: &str) -> Result<ControlOperationState, ControlError> {
        const STATES: [&str; 16] = [
            "registered",
            "dispatching",
            "selected",
            "releasePending",
            "releasePendingLate",
            "awaitingTermination",
            "serviceAccepted",
            "partialServiceAccepted",
            "partialProtocolCompleted",
            "protocolSucceeded",
            "protocolRejected",
            "failedBeforeDispatch",
            "cancelled",
            "expired",
            "indeterminate",
            "resolvedByOperator",
        ];
        let _work = self.enum_work(text, &STATES)?;
        text.parse().map_err(|error| self.enum_error(error))
    }

    fn optional_state(
        &self,
        text: Option<&str>,
    ) -> Result<Option<ControlOperationState>, ControlError> {
        text.map(|text| self.state(text)).transpose()
    }

    fn optional_phase(&self, text: Option<&str>) -> Result<Option<ControlSendPhase>, ControlError> {
        text.map(|text| {
            const PHASES: [&str; 6] = [
                "parameterWrite",
                "action",
                "select",
                "selectWithValue",
                "operate",
                "cancel",
            ];
            let _work = self.enum_work(text, &PHASES)?;
            text.parse().map_err(|error| self.enum_error(error))
        })
        .transpose()
    }
}

fn text_peak(bytes: usize) -> Result<usize, ControlError> {
    bytes
        .checked_mul(2)
        .and_then(|replacement| bytes.checked_add(replacement.max(8)))
        .ok_or(ControlError::ReceivingCapacity)
}
