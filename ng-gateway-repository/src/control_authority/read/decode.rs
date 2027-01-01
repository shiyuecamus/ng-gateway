//! Original six-field authority and twelve-field route decoding with admitted backing.

use crate::{
    control_operation::{positive, ControlError},
    native_text::{self, TextError},
    persistence::control_verification::ControlVerificationState as ControlVerificationControlVerificationState,
};
use chrono::{DateTime, Utc};
#[cfg(test)]
use ng_gateway_domain::domain::control::ControlAuthorityEvent;
use ng_gateway_domain::{
    domain::control::{ControlAuthority, ControlRouteBinding, ControlVerificationState},
    json_copy,
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::Shared,
};
use sea_orm::{DbErr, QueryResult};

/// A temporary sink outlives partial values; only complete results transfer to the caller.
pub(in crate::control_authority) struct Receiving<'a> {
    output: &'a mut ByteLease,
    receiving: &'a Shared<DataLease>,
}

impl<'a> Receiving<'a> {
    /// Borrow the local result receipt and original final diagnostic owner.
    pub(in crate::control_authority) fn new(
        output: &'a mut ByteLease,
        receiving: &'a Shared<DataLease>,
    ) -> Self {
        Self { output, receiving }
    }

    /// Preserve the original authority initializer order without changing ID validation.
    pub(in crate::control_authority) fn authority(
        &mut self,
        row: &QueryResult,
    ) -> Result<ControlAuthority, ControlError> {
        Ok(ControlAuthority {
            authority_id: self.text(row, "authority_id")?.parse()?,
            label: self.string(self.text(row, "label")?)?,
            state: self.state(row)?,
            revision: self
                .positive(row.try_get("", "revision")?)?
                .try_into()
                .map_err(|_| self.invalid_route("invalid route revision"))?,
            created_at: self.date(row, "created_at")?,
            updated_at: self.date(row, "updated_at")?,
        })
    }

    /// Preserve device-before-channel and the original nullable/JSON/date field order.
    pub(in crate::control_authority) fn route(
        &mut self,
        row: &QueryResult,
    ) -> Result<ControlRouteBinding, ControlError> {
        Ok(ControlRouteBinding {
            authority_id: self.text(row, "authority_id")?.parse()?,
            device_id: row
                .try_get::<i32>("", "device_id")?
                .try_into()
                .map_err(|_| self.invalid_route("invalid route device_id"))?,
            channel_id: row
                .try_get::<i32>("", "channel_id")?
                .try_into()
                .map_err(|_| self.invalid_route("invalid route channel_id"))?,
            revision: self
                .positive(row.try_get("", "revision")?)?
                .try_into()
                .map_err(|_| self.invalid_route("invalid route revision"))?,
            authority_revision: row
                .try_get::<Option<i64>>("", "authority_revision")?
                .map(|value| {
                    self.positive(value)?
                        .try_into()
                        .map_err(|_| self.invalid_route("invalid authority revision"))
                })
                .transpose()?,
            state: self.state(row)?,
            route_snapshot: json_copy::parse_into(
                self.receiving,
                self.text(row, "route_snapshot")?,
                self.output,
            )?,
            configuration_fingerprint: self
                .text(row, "configuration_fingerprint")?
                .parse()
                .map_err(|_| self.invalid_route("invalid route configuration fingerprint"))?,
            verified_by: self.optional_string(self.optional_text(row, "verified_by")?)?,
            verified_at: self.optional_date(row, "verified_at")?,
            verification_evidence: self
                .optional_text(row, "verification_evidence")?
                .map(|text| json_copy::parse_into(self.receiving, text, self.output))
                .transpose()?,
            updated_at: self.date(row, "updated_at")?,
        })
    }

    /// Complete every original event field in append-order history before publishing it.
    #[cfg(test)]
    pub(in crate::control_authority) fn event(
        &mut self,
        row: &QueryResult,
    ) -> Result<ControlAuthorityEvent, ControlError> {
        Ok(ControlAuthorityEvent {
            id: self.positive(row.try_get("", "id")?)?,
            authority_id: self.text(row, "authority_id")?.parse()?,
            device_id: row
                .try_get::<Option<i32>>("", "device_id")?
                .map(TryInto::try_into)
                .transpose()
                .map_err(|_| self.invalid_route("invalid route device_id"))?,
            kind: self.string(self.text(row, "kind")?)?,
            principal: self.string(self.text(row, "principal")?)?,
            reason: self.string(self.text(row, "reason")?)?,
            snapshot: json_copy::parse_into(
                self.receiving,
                self.text(row, "snapshot")?,
                self.output,
            )?,
            evidence: self
                .optional_text(row, "evidence")?
                .map(|text| json_copy::parse_into(self.receiving, text, self.output))
                .transpose()?,
            recorded_at: self.date(row, "recorded_at")?,
        })
    }

    /// Acquire actual string backing before the copy; accumulated result data stays local.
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

    /// Preserve nullable strings without manufacturing an empty backing.
    fn optional_string(&mut self, value: Option<&str>) -> Result<Option<String>, ControlError> {
        value.map(|text| self.string(text)).transpose()
    }

    /// Preserve String-compatible SQL type and required-column errors.
    pub(in crate::control_authority) fn text<'r>(
        &self,
        row: &'r QueryResult,
        column: &'static str,
    ) -> Result<&'r str, ControlError> {
        native_text::text(row, column)
            .map_err(text_error)?
            .ok_or_else(|| self.null(column))
    }

    /// SeaORM Option<T> also maps native ColumnNotFound to None; required reads do not.
    fn optional_text<'r>(
        &self,
        row: &'r QueryResult,
        column: &'static str,
    ) -> Result<Option<&'r str>, ControlError> {
        match native_text::text(row, column) {
            Err(error) if error.is_column_missing() => Ok(None),
            result => result.map_err(text_error),
        }
    }

    /// Keep native date decoding and its admitted input-bearing diagnostics.
    fn date(&self, row: &QueryResult, column: &'static str) -> Result<DateTime<Utc>, ControlError> {
        native_text::date(row, column, self.receiving)
            .map_err(text_error)?
            .ok_or_else(|| self.null(column))
    }

    /// Match the original Option<DateTime> missing-column and SQL NULL behavior.
    fn optional_date(
        &self,
        row: &QueryResult,
        column: &'static str,
    ) -> Result<Option<DateTime<Utc>>, ControlError> {
        match native_text::date(row, column, self.receiving) {
            Err(error) if error.is_column_missing() => Ok(None),
            result => result.map_err(text_error),
        }
    }

    /// Admit the same required-NULL DbErr::Type message before constructing its String.
    fn invalid_route(&self, message: &str) -> ControlError {
        self.receiving
            .format(format_args!("{message}"))
            .map(ControlError::InvalidInput)
            .unwrap_or(ControlError::ReceivingCapacity)
    }

    fn null(&self, column: &'static str) -> ControlError {
        match self.receiving.format(format_args!(
            "A null value was encountered while decoding {column:?}"
        )) {
            Ok(text) => ControlError::Database(DbErr::Type(text)),
            Err(_) => ControlError::ReceivingCapacity,
        }
    }

    /// Call the original counter validator under its closed fixed-message allowance.
    fn positive(&self, value: i64) -> Result<u64, ControlError> {
        let maximum = "negative persisted control counter"
            .len()
            .max("zero persisted control counter".len());
        let mut work = self
            .receiving
            .budget()
            .reserve(maximum)
            .ok_or(ControlError::ReceivingCapacity)?;
        match positive(value) {
            Ok(value) => Ok(value),
            Err(error) => {
                let retained = match &error {
                    ControlError::InvalidInput(text) => text.capacity(),
                    _ => 0,
                };
                if !work.shrink_to(retained) || self.receiving.merge(&mut work).is_err() {
                    drop(error);
                    return Err(ControlError::ReceivingCapacity);
                }
                Err(error)
            }
        }
    }

    /// Admit N plus H(prefix+N), then execute the original ActiveEnum TryGetable.
    /// The temporary native String retires before only the surviving Type text is merged.
    fn state(&self, row: &QueryResult) -> Result<ControlVerificationState, ControlError> {
        let text = self.text(row, "state")?;
        let message = text
            .len()
            .checked_add("unexpected value for ControlVerificationState enum: ".len())
            .ok_or(ControlError::ReceivingCapacity)?;
        let peak = text_peak(message)?
            .checked_add(text.len())
            .ok_or(ControlError::ReceivingCapacity)?;
        let mut work = self
            .receiving
            .budget()
            .reserve(peak)
            .ok_or(ControlError::ReceivingCapacity)?;
        match row.try_get::<ControlVerificationControlVerificationState>("", "state") {
            Ok(value) => Ok(value.into()),
            Err(error) => {
                let retained = match &error {
                    DbErr::Type(text) => text.capacity(),
                    _ => 0,
                };
                if !work.shrink_to(retained) || self.receiving.merge(&mut work).is_err() {
                    drop(error);
                    return Err(ControlError::ReceivingCapacity);
                }
                Err(error.into())
            }
        }
    }

    /// Grow the local result lease before any new result allocation.
    fn grow(&mut self, bytes: usize) -> Result<(), ControlError> {
        if self.output.grow(bytes) {
            Ok(())
        } else {
            Err(ControlError::ReceivingCapacity)
        }
    }
}

/// Bound original String formatting growth and its old/new allocation overlap.
fn text_peak(bytes: usize) -> Result<usize, ControlError> {
    bytes
        .checked_mul(2)
        .and_then(|replacement| bytes.checked_add(replacement.max(8)))
        .ok_or(ControlError::ReceivingCapacity)
}
/// Preserve native storage failures; only the selected receiver's admission has a new unit error.
fn text_error(error: TextError) -> ControlError {
    match error {
        TextError::Database(error) => error.into(),
        TextError::Capacity => ControlError::ReceivingCapacity,
    }
}
