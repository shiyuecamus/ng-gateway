//! Pure MC exclusion from the same device, head and encoded point count as native writes.

use crate::{
    connection::write_report::{WriteFrameResult, WriteReport},
    types::{McAction, McChannelConfig, McDevice, McParameter, McPoint},
    value_codec::McCodec,
};
use ng_gateway_models::{
    control::binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    control::{ControlBindingRequest, ControlOutcome},
    error::{DriverError, DriverResult},
    southward::{types::AccessMode, RuntimeParameter, RuntimePoint},
};
use ng_proto_mc::{
    device::{Address, Unit},
    planner::{WriteFrame, WritePlan, WriteSpec},
    transaction::Prepared,
};

pub(crate) fn resolve(
    config: &McChannelConfig,
    authority_id: PhysicalAuthorityId,
    request: ControlBindingRequest<'_>,
) -> DriverResult<ControlBinding> {
    let entries = match request {
        ControlBindingRequest::Method { .. } => {
            return Err(DriverError::CapabilityNotSupported {
                capability_id: "control.method".into(),
            })
        }
        ControlBindingRequest::Point {
            device,
            point,
            value,
        } => {
            let device = device
                .downcast_ref::<McDevice>()
                .ok_or_else(|| invalid("device is not MC"))?;
            let point = point
                .downcast_ref::<McPoint>()
                .ok_or_else(|| invalid("point is not MC"))?;
            if point.device_id != device.id
                || !matches!(point.access_mode, AccessMode::Write | AccessMode::ReadWrite)
            {
                return Err(invalid("point is not writable on this device"));
            }
            vec![prepare(
                config,
                point.address.logical.as_ref(),
                point.wire_data_type(),
                point.string_len_bytes,
                value,
            )?]
        }
        ControlBindingRequest::Action {
            device,
            action,
            parameters,
        } => {
            let device = device
                .downcast_ref::<McDevice>()
                .ok_or_else(|| invalid("device is not MC"))?;
            let action = action
                .downcast_ref::<McAction>()
                .ok_or_else(|| invalid("action is not MC"))?;
            if action.device_id != device.id || parameters.is_empty() {
                return Err(invalid("action has no complete device-local writes"));
            }
            parameters
                .iter()
                .map(|(parameter, value)| {
                    let parameter = parameter
                        .downcast_ref::<McParameter>()
                        .ok_or_else(|| invalid("parameter is not MC"))?;
                    prepare(
                        config,
                        parameter.address.logical.as_ref(),
                        parameter.wire_data_type(),
                        parameter.string_len_bytes,
                        value,
                    )
                })
                .collect::<DriverResult<Vec<_>>>()?
        }
    };
    let limits = config.limits()?;
    let plan = WritePlan::new(limits, &entries).map_err(|error| invalid(&error.to_string()))?;
    for frame in plan.frames() {
        let maximum_accesses = if matches!(frame, WriteFrame::BitRandom(_)) {
            config.random_bit_limit()
        } else {
            config.random_write_limit()
        };
        Prepared::write(
            frame,
            limits.format,
            config.route.into(),
            config.monitoring_timer,
            maximum_accesses,
            limits.frame_bytes,
        )
        .map_err(|error| invalid(&error.to_string()))?;
    }
    let footprints = entries
        .iter()
        .map(|entry| footprint(config, entry))
        .collect::<DriverResult<Vec<_>>>()?;
    Ok(ControlBinding {
        authority_id,
        footprints,
        requires_termination: false,
        requires_release: false,
    })
}

/// Qualify gateway scalar bytes and canonicalize aliases with the actual target schema.
pub(crate) fn prepare(
    config: &McChannelConfig,
    address: Option<&Address>,
    data_type: DataType,
    string_len: Option<u16>,
    value: &NGValue,
) -> DriverResult<WriteSpec> {
    let address = *address.ok_or_else(|| invalid("logical address is unresolved"))?;
    if address.bit.is_some() {
        return Err(invalid(
            "word-bit writes have no admitted atomic native service",
        ));
    }
    let value = McCodec::encode(address, data_type, string_len, value)?;
    let count = match address.device.unit() {
        Unit::Bit | Unit::DoubleWord => 1,
        Unit::Word => {
            u32::try_from(value.len() / 2).map_err(|_| invalid("native word span exceeds u32"))?
        }
    };
    let address = address
        .qualify(config.limits()?.addressing, count)
        .map_err(|error| invalid(&error.to_string()))?;
    Ok(WriteSpec { address, value })
}

/// Physical memory units use semantic device identity, independent of 1E/3E/4E code width.
fn footprint(config: &McChannelConfig, entry: &WriteSpec) -> DriverResult<ControlFootprint> {
    let address = entry
        .address
        .qualify(config.limits()?.addressing, 1)
        .map_err(|error| invalid(&error.to_string()))?;
    let unit_bits = match address.device.unit() {
        Unit::Bit => 1,
        Unit::Word => 16,
        Unit::DoubleWord => 32,
    };
    let width = if address.device.unit() == Unit::Bit {
        1
    } else {
        entry.value.len() as u64 * 8
    };
    let start = u64::from(address.head) * unit_bits;
    Ok(ControlFootprint::Range {
        space: format!("mc:device:{}:bits", address.device),
        start,
        end_exclusive: start + width,
    })
}

fn invalid(message: &str) -> DriverError {
    DriverError::ValidationError(format!("MC control: {message}"))
}

/// Preserve the wire frame boundary when reporting partial MC service acceptance.
pub(crate) fn outcome(report: WriteReport) -> DriverResult<ControlOutcome> {
    if report.frames.is_empty() {
        return Err(invalid("native write report contains no frames"));
    }
    let mut accepted = 0usize;
    let mut rejected = 0usize;
    let mut uncertain = 0usize;
    let mut not_attempted = 0usize;
    for frame in &report.frames {
        match frame {
            WriteFrameResult::Acknowledged => accepted += 1,
            WriteFrameResult::Rejected { .. } => rejected += 1,
            WriteFrameResult::Indeterminate { .. } => uncertain += 1,
            WriteFrameResult::NotAttempted => not_attempted += 1,
        }
    }
    let evidence = serde_json::json!({"protocol":"mc", "acceptedRequests":accepted, "rejectedRequests":rejected,
        "indeterminateRequests":uncertain, "notAttemptedRequests":not_attempted, "frames":report.frames});
    if uncertain > 0 {
        Ok(ControlOutcome::Indeterminate {
            reason: "MC write lacks a complete correlated response".into(),
            evidence: Some(evidence),
        })
    } else if accepted > 0 && (rejected > 0 || not_attempted > 0) {
        Ok(ControlOutcome::PartialServiceAcceptance { evidence })
    } else if rejected > 0 {
        Ok(ControlOutcome::ProtocolRejected { evidence })
    } else if accepted > 0 {
        Ok(ControlOutcome::ServiceAccepted {
            response: Some(evidence),
        })
    } else {
        Ok(ControlOutcome::NotSent {
            reason: "MC native owner proved no write request was dispatched".into(),
            evidence,
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/control.rs"]
mod tests;
