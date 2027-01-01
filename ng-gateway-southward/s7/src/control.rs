//! Pure S7 physical byte/bit exclusion, independent from session availability.

use crate::{
    connection::{
        write_report::{WriteBatchResult, WriteReport},
        PreparedWrite,
    },
    types::{S7Action, S7Device, S7Parameter, S7Point},
    value_codec::S7Codec,
};
use bytes::BytesMut;
use ng_gateway_models::{
    control::binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    value::NGValue,
};
use ng_gateway_sdk::{
    control::{self, ControlBindingRequest, ControlOutcome},
    error::{DriverError, DriverResult},
    southward::types::AccessMode,
};
use ng_proto_s7::{
    address::Address,
    scalar::{Area, ScalarType},
    variable::Variable,
};
use serde_json::Value;

pub(crate) fn resolve(
    authority_id: PhysicalAuthorityId,
    request: ControlBindingRequest<'_>,
) -> DriverResult<ControlBinding> {
    let footprints = match request {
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
                .downcast_ref::<S7Device>()
                .ok_or_else(|| invalid("device is not S7"))?;
            let point = point
                .downcast_ref::<S7Point>()
                .ok_or_else(|| invalid("point is not S7"))?;
            if point.device_id != device.id
                || !matches!(point.access_mode, AccessMode::Write | AccessMode::ReadWrite)
            {
                return Err(invalid("point is not writable on this device"));
            }
            vec![footprint(&point.address, value)?]
        }
        ControlBindingRequest::Action {
            device,
            action,
            parameters,
        } => {
            let device = device
                .downcast_ref::<S7Device>()
                .ok_or_else(|| invalid("device is not S7"))?;
            let action = action
                .downcast_ref::<S7Action>()
                .ok_or_else(|| invalid("action is not S7"))?;
            if action.device_id != device.id || parameters.is_empty() {
                return Err(invalid("action has no complete device-local write plan"));
            }
            parameters
                .iter()
                .map(|(parameter, value)| {
                    let parameter = parameter
                        .downcast_ref::<S7Parameter>()
                        .ok_or_else(|| invalid("parameter is not S7"))?;
                    footprint(&parameter.address, value)
                })
                .collect::<DriverResult<Vec<_>>>()?
        }
    };
    Ok(ControlBinding {
        authority_id,
        footprints,
        requires_termination: false,
        requires_release: false,
    })
}

fn footprint(address: &Address, value: &NGValue) -> DriverResult<ControlFootprint> {
    let spec = Variable::try_from(address).map_err(|error| invalid(&error.to_string()))?;
    if !matches!(
        spec.area,
        Area::I
            | Area::O
            | Area::M
            | Area::DB
            | Area::DI
            | Area::L
            | Area::V
            | Area::DP
            | Area::SI200
            | Area::SF200
            | Area::AI200
            | Area::AO200
    ) {
        return Err(invalid(
            "non-byte-addressed memory requires a verified native footprint mapping",
        ));
    }
    if spec.bit_index > 7 || (spec.transport_size != ScalarType::Bit && spec.bit_index != 0) {
        return Err(invalid("invalid bit index"));
    }
    if spec.area != Area::DB && spec.area != Area::DI && spec.db_number != 0 {
        return Err(invalid("non-DB area carries a DB number"));
    }
    let typed = S7Codec::from_value(value, spec.transport_size)
        .map_err(|error| invalid(&error.to_string()))?;
    if spec.transport_size == ScalarType::Char
        && matches!(value, NGValue::String(value) if value.chars().count() != 1)
    {
        return Err(invalid("CHAR control requires exactly one character"));
    }
    let mut bytes = BytesMut::with_capacity(typed.encoded_len());
    typed
        .encode(&mut bytes)
        .map_err(|error| invalid(&error.to_string()))?;
    let start = u64::from(spec.byte_address) * 8 + u64::from(spec.bit_index);
    let length = if spec.transport_size == ScalarType::Bit {
        1
    } else {
        bytes.len() as u64 * 8
    };
    let end = start
        .checked_add(length)
        .ok_or_else(|| invalid("address range overflow"))?;
    // S7ANY carries the complete 24-bit bit address; reject a crossing footprint.
    if length == 0 || end > 0x0100_0000 {
        return Err(invalid(
            "native S7 write encoder cannot represent this address range without loss",
        ));
    }
    Ok(ControlFootprint::Range {
        space: format!("s7:area:{:02x}:db:{}:bits", spec.area as u8, spec.db_number),
        start,
        end_exclusive: end,
    })
}

fn invalid(message: &str) -> DriverError {
    DriverError::ValidationError(format!("S7 control: {message}"))
}

/// Cover every per-item return code and one possible failing batch. Transmission
/// stops on the first failure, so a single extra diagnostic dominates the suffix.
pub(crate) fn completion_bound(writes: &[PreparedWrite]) -> Value {
    let total: usize = writes.iter().map(|batch| batch.expected_items).sum();
    let mut batches = Vec::with_capacity(writes.len() + 1);
    batches.extend(writes.iter().map(|batch| WriteBatchResult::Acknowledged {
        return_codes: vec![u8::MAX; batch.expected_items],
    }));
    batches.push(WriteBatchResult::Indeterminate {
        item_count: total,
        reason: "x".repeat(control::DIAGNOSTIC_BYTES),
    });
    serde_json::json!({"protocol":"s7","acceptedItems":total,"rejectedItems":total,
        "indeterminateItems":total,"notAttemptedItems":total,"batches":batches})
}

/// Convert exact native batch evidence without upgrading service acceptance to execution.
pub(crate) fn outcome(report: WriteReport) -> DriverResult<ControlOutcome> {
    let mut accepted = 0usize;
    let mut rejected = 0usize;
    let mut uncertain = 0usize;
    let mut not_attempted = 0usize;
    let mut original_items = 0usize;
    for batch in &report.batches {
        let items = match batch {
            WriteBatchResult::Acknowledged { return_codes } => return_codes.len(),
            WriteBatchResult::Rejected { item_count, .. }
            | WriteBatchResult::Indeterminate { item_count, .. }
            | WriteBatchResult::NotAttempted { item_count } => *item_count,
        };
        if items == 0 {
            return Err(DriverError::InvalidStateError(
                "S7 native write report contains an empty batch".into(),
            ));
        }
        original_items = original_items.checked_add(items).ok_or_else(|| {
            DriverError::InvalidStateError("S7 native write report item count overflow".into())
        })?;
        match batch {
            WriteBatchResult::Acknowledged { return_codes } => {
                accepted += return_codes.iter().filter(|code| **code == 0xff).count();
                rejected += return_codes.iter().filter(|code| **code != 0xff).count();
            }
            WriteBatchResult::Rejected { item_count, .. } => rejected += item_count,
            WriteBatchResult::Indeterminate { item_count, .. } => uncertain += item_count,
            WriteBatchResult::NotAttempted { item_count } => not_attempted += item_count,
        }
    }
    if original_items == 0 {
        return Err(DriverError::InvalidStateError(
            "S7 native write report contains no original items".into(),
        ));
    }
    let evidence = serde_json::json!({"protocol":"s7", "acceptedItems":accepted, "rejectedItems":rejected,
        "indeterminateItems":uncertain, "notAttemptedItems":not_attempted, "batches":report.batches});
    if uncertain > 0 {
        Ok(ControlOutcome::Indeterminate {
            reason: "S7 write lacks a complete correlated response".into(),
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
            reason: "S7 native owner proved no write item was dispatched".into(),
            evidence,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_proto_s7::address::Address;

    #[test]
    fn bit_word_and_dword_aliases_share_one_bit_coordinate_space() -> DriverResult<()> {
        let address = |value: &str| {
            value
                .parse::<Address>()
                .map_err(|error| invalid(&error.to_string()))
        };
        let bit = footprint(&address("DB1.X10.3")?, &NGValue::Boolean(true))?;
        let word = footprint(&address("DB1.WORD10")?, &NGValue::UInt16(1))?;
        let dword = footprint(&address("DB1.DWORD8")?, &NGValue::UInt32(1))?;
        assert!(bit.overlaps(&word));
        assert!(word.overlaps(&dword));
        assert!(!word.overlaps(&footprint(&address("DB2.WORD10")?, &NGValue::UInt16(1))?));
        assert!(footprint(&address("DB1.BYTE65536")?, &NGValue::UInt8(1)).is_ok());
        assert!("DB1.BYTE2097152".parse::<Address>().is_err());
        assert!("DB1.WORD2097151".parse::<Address>().is_err());
        Ok(())
    }

    #[test]
    fn strings_reserve_encoded_headers_and_reject_silent_truncation() -> DriverResult<()> {
        let address = "DB1.STRING0"
            .parse::<Address>()
            .map_err(|error| invalid(&error.to_string()))?;
        assert!(matches!(
            footprint(&address, &NGValue::String("abc".into()))?,
            ControlFootprint::Range {
                start: 0,
                end_exclusive: 40,
                ..
            }
        ));
        assert!(footprint(&address, &NGValue::String("x".repeat(255).into())).is_err());
        Ok(())
    }

    #[test]
    fn native_proof_of_an_unsent_tail_preserves_partial_service_acceptance() -> DriverResult<()> {
        let report = WriteReport {
            batches: vec![
                WriteBatchResult::Acknowledged {
                    return_codes: vec![0xff],
                },
                WriteBatchResult::NotAttempted { item_count: 1 },
            ],
        };
        assert!(matches!(
            outcome(report)?,
            ControlOutcome::PartialServiceAcceptance { .. }
        ));
        Ok(())
    }

    #[test]
    fn entirely_unsent_native_report_is_not_timeout_or_unknown() -> DriverResult<()> {
        for counts in [vec![1usize], vec![3usize, 2]] {
            let total: usize = counts.iter().sum();
            let report = WriteReport {
                batches: counts
                    .into_iter()
                    .map(|item_count| WriteBatchResult::NotAttempted { item_count })
                    .collect(),
            };
            let ControlOutcome::NotSent { reason, evidence } = outcome(report)? else {
                return Err(DriverError::InvalidStateError(
                    "native zero-send proof lost its SDK outcome".into(),
                ));
            };
            assert!(!reason.is_empty());
            assert_eq!(evidence["acceptedItems"], 0);
            assert_eq!(evidence["rejectedItems"], 0);
            assert_eq!(evidence["indeterminateItems"], 0);
            assert_eq!(evidence["notAttemptedItems"], total);
        }
        Ok(())
    }

    #[test]
    fn malformed_native_reports_cannot_fabricate_a_zero_send_proof() {
        for batches in [
            vec![],
            vec![WriteBatchResult::Acknowledged {
                return_codes: vec![],
            }],
            vec![WriteBatchResult::Rejected {
                header_code: 1,
                item_count: 0,
            }],
            vec![WriteBatchResult::Indeterminate {
                item_count: 0,
                reason: "invalid fixture".into(),
            }],
            vec![WriteBatchResult::NotAttempted { item_count: 0 }],
            vec![
                WriteBatchResult::NotAttempted { item_count: 1 },
                WriteBatchResult::Acknowledged {
                    return_codes: vec![],
                },
            ],
            vec![
                WriteBatchResult::NotAttempted {
                    item_count: usize::MAX,
                },
                WriteBatchResult::NotAttempted { item_count: 1 },
            ],
        ] {
            assert!(matches!(
                outcome(WriteReport { batches }),
                Err(DriverError::InvalidStateError(_))
            ));
        }
    }
}
