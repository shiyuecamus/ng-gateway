//! Replay one verified, immutable native MMS archive.

use super::{mms_capture::Archive, mms_replay};
use crate::mms_replay::Error as MmsReplayError;
use ng_gateway_sdk::{
    engineering::{
        model_input::{ModelBounds, ModelInput},
        CompileContext, Provenance,
    },
    error::{DriverError, DriverResult},
};
use ng_proto_iec61850::{engineering::Model, error::ProtocolError};
use serde::de::IgnoredAny;
use std::time::{Duration, Instant};

/// Replay the original records under the admitted parser budget and CPU authority.
pub fn compile(input: &ModelInput, context: &CompileContext<'_>) -> DriverResult<Model> {
    context.check()?;
    let (
        ModelBounds::Mms { max_bytes },
        Provenance::DraftMms {
            configuration_epoch,
            association_epoch,
            ..
        }
        | Provenance::Mms {
            configuration_epoch,
            association_epoch,
            ..
        },
    ) = (input.bounds, input.source.provenance())
    else {
        return Err(DriverError::ValidationError(
            "source is not a committed MMS capture".into(),
        ));
    };
    if max_bytes > context.max_bytes {
        return Err(DriverError::ResourceExhausted {
            resource: "MMS replay construction bytes".into(),
        });
    }
    let original = &input.source.bytes;
    let remaining = mms_replay::archive_scratch(max_bytes, original.len()).map_err(replay_error)?;
    // The installed host verified the entire archive header and issued its captured contract.
    let archive: Archive<'_, IgnoredAny, IgnoredAny> = serde_json::from_slice(original)
        .map_err(|_| DriverError::ValidationError("invalid captured source archive".into()))?;
    if archive.records.len() > 65536 {
        return Err(DriverError::ValidationError(
            "observed source record count exceeds its limit".into(),
        ));
    }
    mms_replay::replay(
        &archive.records,
        &configuration_epoch.to_string(),
        &association_epoch.to_string(),
        max_bytes,
        remaining,
        &mut || {
            if context.is_cancelled() {
                Err(ProtocolError::Cancelled)
            } else if Instant::now() >= context.deadline {
                Err(ProtocolError::DeadlineExceeded)
            } else {
                Ok(())
            }
        },
    )
    .map_err(replay_error)
}

fn replay_error(error: MmsReplayError) -> DriverError {
    match error {
        MmsReplayError::Capacity(resource) => DriverError::ResourceExhausted {
            resource: resource.into(),
        },
        MmsReplayError::Integrity(message) => DriverError::ValidationError(message.into()),
        MmsReplayError::InvalidInput(message) => DriverError::ValidationError(message),
        MmsReplayError::Stopping => DriverError::ServiceUnavailable,
        MmsReplayError::Deadline => DriverError::Timeout(Duration::ZERO),
    }
}
