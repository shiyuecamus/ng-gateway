//! Pure scalar control preparation with verified physical PLC exclusion.

use crate::{
    types::{EthernetIpAction, EthernetIpDevice, EthernetIpParameter, EthernetIpPoint},
    value_codec,
};
use ng_gateway_sdk::{
    control::{ControlBindingRequest, ControlOutcome},
    control_binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    error::{DriverError, DriverResult},
    southward::{
        types::{AccessMode, DataType},
        RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    value::NGValue,
};
use rust_ethernet_ip::{
    request::ServiceStatus,
    scalar::{text::ScalarProfile, ScalarAddress},
    PlcValue,
};
use serde_json::{json, Value};
use std::fmt::{self, Write};

const MAX_DIAGNOSTIC_CHARACTERS: usize = 256;

/// A bounded diagnostic never substitutes for the complete native status words.
pub(crate) struct ControlDiagnostic {
    text: String,
    truncated: bool,
}

impl From<fmt::Arguments<'_>> for ControlDiagnostic {
    fn from(arguments: fmt::Arguments<'_>) -> Self {
        struct BoundedWriter {
            text: String,
            remaining: usize,
        }
        impl Write for BoundedWriter {
            fn write_str(&mut self, text: &str) -> fmt::Result {
                for character in text.chars() {
                    if self.remaining == 0 {
                        return Err(fmt::Error);
                    }
                    self.text.push(character);
                    self.remaining -= 1;
                }
                Ok(())
            }
        }
        let mut writer = BoundedWriter {
            text: String::with_capacity(MAX_DIAGNOSTIC_CHARACTERS),
            remaining: MAX_DIAGNOSTIC_CHARACTERS,
        };
        let truncated = writer.write_fmt(arguments).is_err();
        Self {
            text: writer.text,
            truncated,
        }
    }
}

pub(crate) enum WriteFailure {
    NotSent {
        diagnostic: ControlDiagnostic,
        preparation_status: Option<ServiceStatus>,
    },
    Rejected(ServiceStatus),
    Indeterminate {
        diagnostic: ControlDiagnostic,
        native_status: Option<ServiceStatus>,
        observed_write_reply: Option<ServiceStatus>,
    },
}

/// Every request after the accepted prefix has an explicit, nonoverlapping result.
pub(crate) struct FailedBatch {
    pub accepted: usize,
    pub total: usize,
    pub failure: WriteFailure,
}

impl TryFrom<FailedBatch> for ControlOutcome {
    type Error = DriverError;

    fn try_from(batch: FailedBatch) -> DriverResult<Self> {
        let pending = batch
            .total
            .checked_sub(batch.accepted)
            .filter(|pending| *pending > 0)
            .ok_or_else(|| {
                DriverError::InvalidStateError("Invalid CIP batch completion counts".into())
            })?;
        let mut evidence = json!({
            "protocol":"ethernet-ip",
            "requestIndex":batch.accepted,
            "totalRequests":batch.total,
            "acceptedRequests":batch.accepted,
            "rejectedRequests":0,
            "indeterminateRequests":0,
            "unsentRequests":pending,
            "writerBoundaryEntered":false,
        });
        Ok(match batch.failure {
            WriteFailure::Indeterminate {
                diagnostic,
                native_status,
                observed_write_reply,
            } => {
                evidence["indeterminateRequests"] = json!(1);
                evidence["unsentRequests"] = json!(pending - 1);
                evidence["writerBoundaryEntered"] = json!(true);
                evidence["reason"] = json!(diagnostic.text);
                evidence["reasonTruncated"] = json!(diagnostic.truncated);
                if let Some(status) = native_status {
                    evidence["nativeFailureStatus"] = json!({
                        "service":status.service,"generalStatus":status.general_status,
                        "additionalStatus":status.additional_status,
                    });
                }
                if let Some(status) = observed_write_reply {
                    evidence["observedWriteReply"] = json!({ "service":status.service, "generalStatus":status.general_status, "additionalStatus":status.additional_status });
                }
                Self::Indeterminate {
                    reason: diagnostic.text,
                    evidence: Some(evidence),
                }
            }
            WriteFailure::NotSent {
                diagnostic,
                preparation_status,
            } => {
                evidence["reason"] = json!(diagnostic.text);
                evidence["reasonTruncated"] = json!(diagnostic.truncated);
                if let Some(status) = preparation_status {
                    evidence["preparationStatus"] = json!({
                        "service":status.service,"generalStatus":status.general_status,
                        "additionalStatus":status.additional_status,
                    });
                }
                if batch.accepted == 0 {
                    Self::NotSent {
                        reason: diagnostic.text,
                        evidence,
                    }
                } else {
                    Self::PartialServiceAcceptance { evidence }
                }
            }
            WriteFailure::Rejected(status) => {
                evidence["rejectedRequests"] = json!(1);
                evidence["unsentRequests"] = json!(pending - 1);
                evidence["writerBoundaryEntered"] = json!(true);
                evidence["service"] = json!(status.service);
                evidence["generalStatus"] = json!(status.general_status);
                evidence["additionalStatus"] = json!(status.additional_status);
                if batch.accepted == 0 {
                    Self::ProtocolRejected { evidence }
                } else {
                    Self::PartialServiceAcceptance { evidence }
                }
            }
        })
    }
}

/// A conservative superset of every final envelope, including JSON escaping.
/// The host validates this before either preparation I/O or a dispatch grant.
pub(crate) fn completion_envelope_bound() -> Value {
    let status = json!({
        "service":u8::MAX,"generalStatus":u8::MAX,
        "additionalStatus":vec![u16::MAX;ServiceStatus::MAX_ADDITIONAL_STATUS_WORDS],
    });
    let reason = "\0".repeat(MAX_DIAGNOSTIC_CHARACTERS);
    json!({"driverCompletion": {
        "kind":"partialServiceAcceptance",
        "reason":reason,
        "response":{"acceptedRequests":usize::MAX},
        "evidence": {
            "protocol":"ethernet-ip","requestIndex":usize::MAX,
            "totalRequests":usize::MAX,"acceptedRequests":usize::MAX,
            "rejectedRequests":usize::MAX,"indeterminateRequests":usize::MAX,
            "unsentRequests":usize::MAX,"writerBoundaryEntered":false,
            "reason":reason,"reasonTruncated":false,
            // A post-write guard may fail after a matching write reply. Both
            // observed statuses fit before the irreversible dispatch grant.
            "nativeFailureStatus":status,"observedWriteReply":status,"preparationStatus":null,
            "service":u8::MAX,"generalStatus":u8::MAX,
            "additionalStatus":null,
        }
    }})
}

pub(crate) struct PreparedTagWrite {
    pub address: ScalarAddress,
    pub value: PlcValue,
}

impl PreparedTagWrite {
    fn new(
        address: ScalarAddress,
        value: &NGValue,
        data_type: DataType,
        profile: ScalarProfile,
    ) -> DriverResult<Self> {
        if let NGValue::String(text) = value {
            profile
                .encoded_len(text)
                .map_err(|error| DriverError::ValidationError(error.to_string()))?;
        }
        let value = value_codec::control_value(value, data_type)?;
        if let PlcValue::String(text) = &value {
            profile
                .encoded_len(text)
                .map_err(|error| DriverError::ValidationError(error.to_string()))?;
        }
        address
            .validate_write(&value)
            .map_err(|error| DriverError::ValidationError(error.to_string()))?;
        Ok(Self { address, value })
    }
}

pub(crate) fn prepare(
    request: ControlBindingRequest<'_>,
    profile: ScalarProfile,
) -> DriverResult<Vec<PreparedTagWrite>> {
    match request {
        ControlBindingRequest::Point {
            device,
            point,
            value,
        } => {
            let device = device
                .downcast_ref::<EthernetIpDevice>()
                .ok_or_else(|| DriverError::InvalidEntity("Device is not EtherNet/IP".into()))?;
            let point = point
                .downcast_ref::<EthernetIpPoint>()
                .ok_or_else(|| DriverError::InvalidEntity("Point is not EtherNet/IP".into()))?;
            if point.device_id != device.id()
                || !matches!(point.access_mode, AccessMode::Write | AccessMode::ReadWrite)
            {
                return Err(DriverError::ValidationError(
                    "point is not writable by this device".into(),
                ));
            }
            Ok(vec![PreparedTagWrite::new(
                point.target.address.clone(),
                value,
                point.wire_data_type(),
                profile,
            )?])
        }
        ControlBindingRequest::Action {
            device,
            action,
            parameters,
        } => {
            let device = device
                .downcast_ref::<EthernetIpDevice>()
                .ok_or_else(|| DriverError::InvalidEntity("Device is not EtherNet/IP".into()))?;
            let action = action
                .downcast_ref::<EthernetIpAction>()
                .ok_or_else(|| DriverError::InvalidEntity("Action is not EtherNet/IP".into()))?;
            if action.device_id != device.id() || parameters.is_empty() {
                return Err(DriverError::ValidationError(
                    "EtherNet/IP action has no valid device-bound parameters".into(),
                ));
            }
            parameters
                .iter()
                .map(|(parameter, value)| {
                    let parameter =
                        parameter
                            .downcast_ref::<EthernetIpParameter>()
                            .ok_or_else(|| {
                                DriverError::InvalidEntity("Parameter is not EtherNet/IP".into())
                            })?;
                    PreparedTagWrite::new(
                        parameter.target.address.clone(),
                        value,
                        parameter.wire_data_type(),
                        profile,
                    )
                })
                .collect()
        }
    }
}

/// The verified PLC is a known conservative upper bound for these scalar writes.
/// Native PLC alias metadata is not available, so distinct root tag strings do
/// not prove independent storage. Finer exclusion must await verified alias data.
pub(crate) fn binding(
    authority_id: PhysicalAuthorityId,
    writes: &[PreparedTagWrite],
) -> ControlBinding {
    ControlBinding {
        authority_id,
        footprints: if writes.is_empty() {
            Vec::new()
        } else {
            vec![ControlFootprint::WholeAuthority]
        },
        requires_termination: false,
        requires_release: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use uuid::Uuid;

    #[test]
    fn diagnostic_bound_preserves_utf8_and_exact_native_status_with_json_escaping(
    ) -> anyhow::Result<()> {
        let payload = "é\0🙂".repeat(MAX_DIAGNOSTIC_CHARACTERS);
        let diagnostic = ControlDiagnostic::from(format_args!("prefix:{payload}:suffix"));
        assert!(diagnostic.truncated);
        assert_eq!(diagnostic.text.chars().count(), MAX_DIAGNOSTIC_CHARACTERS);
        assert!(format!("prefix:{payload}:suffix").starts_with(&diagnostic.text));
        let complete = "\0".repeat(MAX_DIAGNOSTIC_CHARACTERS);
        let diagnostic = ControlDiagnostic::from(format_args!("{complete}"));
        assert!(!diagnostic.truncated);
        let words = vec![u16::MAX; ServiceStatus::MAX_ADDITIONAL_STATUS_WORDS];
        let outcome = ControlOutcome::try_from(FailedBatch {
            accepted: 0,
            total: 1,
            failure: WriteFailure::NotSent {
                diagnostic,
                preparation_status: Some(ServiceStatus {
                    service: 0xCC,
                    general_status: 1,
                    additional_status: words.clone(),
                }),
            },
        })?;
        let ControlOutcome::NotSent { evidence, .. } = &outcome else {
            return Err(anyhow::anyhow!("wrong known-unsent outcome: {outcome:?}"));
        };
        assert_eq!(
            evidence["preparationStatus"]["additionalStatus"],
            json!(words)
        );
        assert_eq!(evidence["reasonTruncated"], false);
        let actual = serde_json::to_vec(&json!({"driverCompletion":outcome}))?;
        let admitted = serde_json::to_vec(&completion_envelope_bound())?;
        assert!(actual.len() <= admitted.len());
        Ok(())
    }

    #[test]
    fn different_tag_roots_share_plc_exclusion_but_distinct_plcs_do_not() -> DriverResult<()> {
        let authority = Uuid::from_u128(1)
            .try_into()
            .expect("non-nil test authority");
        let another = Uuid::from_u128(2).try_into().expect("another non-nil PLC");
        let first = binding(
            authority,
            &[PreparedTagWrite::new(
                "Motor.Speed"
                    .parse()
                    .expect("valid compiled fixture target"),
                &NGValue::Int32(1),
                DataType::Int32,
                ScalarProfile::default(),
            )?],
        );
        let alias = binding(
            authority,
            &[PreparedTagWrite::new(
                "UnrelatedLookingAlias"
                    .parse()
                    .expect("valid compiled fixture target"),
                &NGValue::Int32(1),
                DataType::Int32,
                ScalarProfile::default(),
            )?],
        );
        assert_eq!(first.footprints, vec![ControlFootprint::WholeAuthority]);
        assert!(first.covers(&alias));
        assert!(first
            .footprints
            .iter()
            .any(|a| alias.footprints.iter().any(|b| a.overlaps(b))));
        let other_plc = binding(
            another,
            &[PreparedTagWrite::new(
                "Motor.Speed"
                    .parse()
                    .expect("valid compiled fixture target"),
                &NGValue::Int32(1),
                DataType::Int32,
                ScalarProfile::default(),
            )?],
        );
        assert_ne!(first.authority_id, other_plc.authority_id);
        assert!(!first.covers(&other_plc));
        assert!(binding(authority, &[]).footprints.is_empty());
        Ok(())
    }

    #[test]
    fn invalid_native_targets_and_lossy_scalar_encoding_fail_before_io() {
        for tag in ["Flags[1,2]", "Word.64", "Word.1.Member", "Tag!"] {
            assert!(
                crate::types::ScalarTarget::try_from((
                    json!({"tagName":tag,"addressKind":"packedBooleanElement"}),
                    DataType::Boolean
                ))
                .is_err(),
                "{tag}"
            );
        }
        assert!(PreparedTagWrite::new(
            "Text".parse().expect("valid compiled fixture target"),
            &NGValue::String(Arc::from("a".repeat(256))),
            DataType::String,
            ScalarProfile::default(),
        )
        .is_err());
        assert!(PreparedTagWrite::new(
            "Text".parse().expect("valid compiled fixture target"),
            &NGValue::String(Arc::from("a".repeat(255))),
            DataType::String,
            ScalarProfile::default(),
        )
        .is_ok());
    }
}
