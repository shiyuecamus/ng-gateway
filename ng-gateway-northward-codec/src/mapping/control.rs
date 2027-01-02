//! Original delivery/attempt control for synchronous mapping work.
use super::MappingError;
use ng_gateway_sdk::cancellation::Cancellation;
use std::{
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    time::{Duration, Instant},
};

/// Original cancellation and optional absolute deadline, copied without renewing either.
#[derive(Clone, Debug, Default)]
pub struct MappingControl {
    /// None is used only where the original caller has no deadline or in explicit fixtures.
    deadline: Option<Instant>,
    /// Canonical original authority; cloning does not create a child or fresh root.
    cancellation: Option<Cancellation>,
}
impl MappingControl {
    /// Observe one original delivery deadline and original attempt cancellation.
    pub fn for_delivery(deadline: Instant, cancellation: Cancellation) -> Self {
        Self {
            deadline: Some(deadline),
            cancellation: Some(cancellation),
        }
    }
    /// Observe an original receiver attempt which supplies no message deadline.
    pub fn for_attempt(cancellation: Cancellation) -> Self {
        Self {
            deadline: None,
            cancellation: Some(cancellation),
        }
    }
    /// Narrow an existing deadline without renewing the attempt or its cancellation authority.
    pub(super) fn limited(&self, started: Instant, timeout_ms: u64) -> Result<Self, MappingError> {
        self.check()?;
        let local = started
            .checked_add(Duration::from_millis(timeout_ms))
            .ok_or(MappingError::Limit("mapping evaluation timeout"))?;
        let bounded = Self {
            deadline: Some(self.deadline.map_or(local, |original| original.min(local))),
            cancellation: self.cancellation.clone(),
        };
        bounded.check()?;
        Ok(bounded)
    }

    /// Terminal control is checked before admitted work and before publishing its result.
    pub fn check(&self) -> Result<(), MappingError> {
        if self
            .cancellation
            .as_ref()
            .is_some_and(Cancellation::is_cancelled)
        {
            return Err(MappingError::Cancelled);
        }
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(MappingError::DeadlineElapsed);
        }
        Ok(())
    }
    /// Preserve cancellation/timeout through ordinary Serde writer error channels.
    pub(crate) fn check_io(&self) -> StdResult<()> {
        self.check().map_err(|error| match error {
            MappingError::Cancelled => StdErrorKind::ConnectionAborted.into(),
            _ => StdErrorKind::TimedOut.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        mapping::{CompiledMappedJson, MappedJsonSpec},
        payload::ControlledWriter,
    };
    use ng_gateway_sdk::error::NorthwardError;
    use serde_json::json;
    use std::{
        error::Error as StdError,
        io::{ErrorKind as StdErrorKind, Result as StdResult, Write},
        time::Duration,
    };
    use tokio_util::sync::CancellationToken;
    /// Lossy application and compilation retain terminal control categories.
    #[test]
    fn original_cancel_and_expired_deadline_are_not_lossy_nulls() -> Result<(), Box<dyn StdError>> {
        let spec: MappedJsonSpec =
            serde_json::from_value(json!({"rules":[{"outPath":"v","expr":".value"}]}))?;
        let compiled = CompiledMappedJson::compile(&spec, &MappingControl::default())?;
        let token = CancellationToken::new();
        let cancellation = Cancellation::from(&token);
        let control = MappingControl::for_delivery(
            Instant::now() + Duration::from_secs(5),
            cancellation.clone(),
        );
        token.cancel();
        assert!(matches!(
            CompiledMappedJson::compile(&spec, &control),
            Err(MappingError::Cancelled)
        ));
        assert!(matches!(
            compiled.apply(&json!({"value":7}), &control),
            Err(MappingError::Cancelled)
        ));
        assert!(matches!(
            compiled.apply_lossy(&json!({"value":7}), &control),
            Err(MappingError::Cancelled)
        ));
        let expired = MappingControl::for_delivery(
            Instant::now() - Duration::from_millis(1),
            Cancellation::from(CancellationToken::new()),
        );
        assert!(matches!(
            compiled.apply(&json!({"value":7}), &expired),
            Err(MappingError::DeadlineElapsed)
        ));
        assert!(matches!(
            NorthwardError::from(MappingError::DeadlineElapsed),
            NorthwardError::Timeout { .. }
        ));
        Ok(())
    }
    /// A writer which revokes the original token cannot publish success for a completed chunk.
    #[test]
    fn output_rechecks_original_cancellation_after_the_actual_write(
    ) -> Result<(), Box<dyn StdError>> {
        struct Revoke {
            token: CancellationToken,
            bytes: Vec<u8>,
        }
        impl Write for Revoke {
            fn write(&mut self, value: &[u8]) -> StdResult<usize> {
                self.bytes.extend_from_slice(value);
                self.token.cancel();
                Ok(value.len())
            }
            fn flush(&mut self) -> StdResult<()> {
                Ok(())
            }
        }
        let token = CancellationToken::new();
        let control = MappingControl::for_delivery(
            Instant::now() + Duration::from_secs(5),
            Cancellation::from(&token),
        );
        let mut receiver = Revoke {
            token: token.clone(),
            bytes: Vec::new(),
        };
        let mut writer = ControlledWriter {
            output: &mut receiver,
            control: &control,
        };
        assert_eq!(
            Write::write_all(&mut writer, b"encoded")
                .err()
                .map(|error| error.kind()),
            Some(StdErrorKind::ConnectionAborted)
        );
        assert_eq!(receiver.bytes, b"encoded");
        assert!(matches!(control.check(), Err(MappingError::Cancelled)));
        Ok(())
    }
}
