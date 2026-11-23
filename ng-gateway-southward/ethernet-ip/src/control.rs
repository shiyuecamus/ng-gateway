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
use rust_ethernet_ip::{client::selection::TagSelection, PlcValue};
use rust_ethernet_ip_protocol::cip::CipResponse;
use rust_ethernet_ip_protocol::values::ValueCodec;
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
        preparation_status: Option<CipResponse>,
    },
    Rejected(CipResponse),
    Indeterminate {
        diagnostic: ControlDiagnostic,
        native_status: Option<CipResponse>,
        observed_write_reply: Option<CipResponse>,
    },
}

impl From<rust_ethernet_ip::client::write::WriteFailure> for WriteFailure {
    fn from(failure: rust_ethernet_ip::client::write::WriteFailure) -> Self {
        let diagnostic = ControlDiagnostic::from(format_args!("{}", failure.error));
        let native_status = match (failure.native_status, failure.error) {
            (Some(status), _) | (None, rust_ethernet_ip::EtherNetIpError::RemoteReply(status)) => {
                Some(status)
            }
            (None, _) => None,
        }
        .map(|mut status| {
            drop(std::mem::take(&mut status.data));
            status
        });
        if failure.writer_entered {
            Self::Indeterminate {
                diagnostic,
                native_status,
                observed_write_reply: failure.observed_write_reply,
            }
        } else {
            Self::NotSent {
                diagnostic,
                preparation_status: native_status,
            }
        }
    }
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
                        "service":status.service,"generalStatus":status.status,
                        "additionalStatus":status.additional_status,
                    });
                }
                if let Some(status) = observed_write_reply {
                    evidence["observedWriteReply"] = json!({ "service":status.service, "generalStatus":status.status, "additionalStatus":status.additional_status });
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
                        "service":status.service,"generalStatus":status.status,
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
                evidence["generalStatus"] = json!(status.status);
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
        "additionalStatus":vec![u16::MAX;usize::from(u8::MAX)],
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
    pub address: TagSelection,
    pub value: PlcValue,
}

impl PreparedTagWrite {
    fn new(
        address: TagSelection,
        value: &NGValue,
        data_type: DataType,
        profile: ValueCodec,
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

/// Check borrowed host inputs and size the original control working lease before cloning.
pub(crate) fn working_bytes(
    request: &ControlBindingRequest<'_>,
    profile: ValueCodec,
    value_limit: usize,
    response_limit: usize,
    count_limit: usize,
) -> DriverResult<usize> {
    let invalid = || DriverError::ResourceExhausted {
        resource: "CIP original control working capacity".into(),
    };
    let input_bytes = |value: &NGValue, wire: DataType| -> DriverResult<usize> {
        if let NGValue::String(text) = value {
            let encoded = profile
                .encoded_len(text)
                .map_err(|error| DriverError::ValidationError(error.to_string()))?;
            if encoded
                .checked_add(3)
                .is_none_or(|bytes| bytes > value_limit)
            {
                return Err(invalid());
            }
            return Ok(text.len());
        }
        let wire_bytes = match wire {
            DataType::Boolean | DataType::Int8 | DataType::UInt8 => 3,
            DataType::Int16 | DataType::UInt16 => 4,
            DataType::Int32 | DataType::UInt32 | DataType::Float32 => 6,
            DataType::Int64 | DataType::UInt64 | DataType::Float64 | DataType::Timestamp => 10,
            _ => 10,
        };
        if wire_bytes > value_limit {
            return Err(invalid());
        }
        Ok(0)
    };
    let (count, input_bytes) = match request {
        ControlBindingRequest::Point { point, value, .. } => {
            let point = point
                .downcast_ref::<EthernetIpPoint>()
                .ok_or_else(|| DriverError::InvalidEntity("Point is not EtherNet/IP".into()))?;
            (1, input_bytes(value, point.wire_data_type())?)
        }
        ControlBindingRequest::Action { parameters, .. } => {
            if parameters.len() > count_limit {
                return Err(invalid());
            }
            let bytes = parameters
                .iter()
                .try_fold(0usize, |sum, (parameter, value)| {
                    let parameter =
                        parameter
                            .downcast_ref::<EthernetIpParameter>()
                            .ok_or_else(|| {
                                DriverError::InvalidEntity("Parameter is not EtherNet/IP".into())
                            })?;
                    sum.checked_add(input_bytes(value, parameter.wire_data_type())?)
                        .ok_or_else(invalid)
                })?;
            (parameters.len(), bytes)
        }
    };
    if count == 0 || count > count_limit {
        return Err(invalid());
    }
    // Borrowed inputs become native values/addresses; one active slot performs native preparation.
    let inputs = input_bytes
        .checked_mul(2)
        .and_then(|bytes| {
            bytes.checked_add(count.checked_mul(std::mem::size_of::<PreparedTagWrite>() + 2048)?)
        })
        .ok_or_else(invalid)?;
    let native = rust_ethernet_ip::client::write::WriteLimits::required_working_bytes(
        value_limit,
        response_limit,
    )
    .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
    inputs.checked_add(native).ok_or_else(invalid)
}

pub(crate) fn prepare(
    request: ControlBindingRequest<'_>,
    profile: ValueCodec,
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
        let words = vec![u16::MAX; usize::from(u8::MAX)];
        let outcome = ControlOutcome::try_from(FailedBatch {
            accepted: 0,
            total: 1,
            failure: WriteFailure::NotSent {
                diagnostic,
                preparation_status: Some(CipResponse {
                    service: 0xCC,
                    status: 1,
                    additional_status: words.clone(),
                    data: Vec::new(),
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
    fn native_remote_failure_moves_complete_status_into_exact_host_disposition(
    ) -> anyhow::Result<()> {
        for started in [false, true] {
            let words = (0u16..255).collect::<Vec<_>>();
            let original_words = words.as_ptr();
            let failure = rust_ethernet_ip::client::write::WriteFailure {
                error: rust_ethernet_ip::EtherNetIpError::RemoteReply(CipResponse {
                    service: 0x83,
                    status: 5,
                    additional_status: words,
                    data: vec![1, 2, 3],
                }),
                writer_entered: started,
                native_status: None,
                observed_write_reply: started.then(|| CipResponse {
                    service: 0xCD,
                    status: 0,
                    additional_status: vec![0x1234],
                    data: Vec::new(),
                }),
                client: None,
            };
            let failure = WriteFailure::from(failure);
            let status = match &failure {
                WriteFailure::NotSent {
                    preparation_status, ..
                } => {
                    assert!(!started);
                    preparation_status.as_ref()
                }
                WriteFailure::Indeterminate {
                    native_status,
                    observed_write_reply,
                    ..
                } => {
                    assert!(started);
                    assert_eq!(
                        observed_write_reply
                            .as_ref()
                            .map(|reply| reply.additional_status.as_slice()),
                        Some(&[0x1234][..])
                    );
                    native_status.as_ref()
                }
                WriteFailure::Rejected(_) => {
                    return Err(anyhow::anyhow!(
                        "native guard failure became protocol rejection"
                    ));
                }
            }
            .ok_or_else(|| {
                anyhow::anyhow!("native RemoteReply status was lost at host conversion")
            })?;
            assert_eq!(status.service, 0x83);
            assert_eq!(status.status, 5);
            assert_eq!(status.additional_status.len(), 255);
            assert_eq!(status.additional_status[254], 254);
            assert_eq!(status.additional_status.as_ptr(), original_words);
            assert!(status.data.is_empty());
            let outcome = ControlOutcome::try_from(FailedBatch {
                accepted: 1,
                total: 3,
                failure,
            })?;
            let evidence = match &outcome {
                ControlOutcome::PartialServiceAcceptance { evidence } if !started => evidence,
                ControlOutcome::Indeterminate {
                    evidence: Some(evidence),
                    ..
                } if started => evidence,
                _ => {
                    return Err(anyhow::anyhow!(
                        "native failure changed accepted-prefix or Unknown semantics"
                    ));
                }
            };
            let field = if started {
                "nativeFailureStatus"
            } else {
                "preparationStatus"
            };
            assert_eq!(evidence[field]["service"], 0x83);
            assert_eq!(
                evidence[field]["additionalStatus"].as_array().map(Vec::len),
                Some(255)
            );
            assert_eq!(evidence["acceptedRequests"], 1);
            assert_eq!(evidence["indeterminateRequests"], usize::from(started));
            assert_eq!(evidence["unsentRequests"], if started { 1 } else { 2 });
            let actual = serde_json::to_vec(&json!({"driverCompletion":outcome}))?;
            assert!(actual.len() <= serde_json::to_vec(&completion_envelope_bound())?.len());
        }
        Ok(())
    }

    #[test]
    fn different_tag_roots_share_plc_exclusion_but_distinct_plcs_do_not() -> anyhow::Result<()> {
        let authority = Uuid::from_u128(1)
            .try_into()
            .expect("non-nil test authority");
        let another = Uuid::from_u128(2).try_into().expect("another non-nil PLC");
        let first = binding(
            authority,
            &[PreparedTagWrite::new(
                TagSelection::try_from((
                    &rust_ethernet_ip::TagPath::parse("Motor.Speed")?,
                    rust_ethernet_ip::client::selection::AddressKind::Atomic,
                ))?,
                &NGValue::Int32(1),
                DataType::Int32,
                ValueCodec::new(rust_ethernet_ip_protocol::values::TextEncoding::Latin1, 255)?,
            )?],
        );
        let alias = binding(
            authority,
            &[PreparedTagWrite::new(
                TagSelection::try_from((
                    &rust_ethernet_ip::TagPath::parse("UnrelatedLookingAlias")?,
                    rust_ethernet_ip::client::selection::AddressKind::Atomic,
                ))?,
                &NGValue::Int32(1),
                DataType::Int32,
                ValueCodec::new(rust_ethernet_ip_protocol::values::TextEncoding::Latin1, 255)?,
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
                TagSelection::try_from((
                    &rust_ethernet_ip::TagPath::parse("Motor.Speed")?,
                    rust_ethernet_ip::client::selection::AddressKind::Atomic,
                ))?,
                &NGValue::Int32(1),
                DataType::Int32,
                ValueCodec::new(rust_ethernet_ip_protocol::values::TextEncoding::Latin1, 255)?,
            )?],
        );
        assert_ne!(first.authority_id, other_plc.authority_id);
        assert!(!first.covers(&other_plc));
        assert!(binding(authority, &[]).footprints.is_empty());
        Ok(())
    }

    #[test]
    fn nested_data_array_requires_explicit_boolean_storage_and_keeps_physical_word(
    ) -> anyhow::Result<()> {
        let tag = "Rows[2].DATA[33]";
        assert!(
            crate::types::TagTarget::try_from((json!({"tagName":tag}), DataType::Boolean)).is_err()
        );
        let packed = crate::types::TagTarget::try_from((
            json!({"tagName":tag,"addressKind":"packedBooleanElement"}),
            DataType::Boolean,
        ))?;
        assert_eq!(packed.address.name(), "Rows[2].DATA[1]");
        assert_eq!(packed.address.bit(), Some(1));
        assert_eq!(packed.read_types, [0xD3]);
        let scalar = crate::types::TagTarget::try_from((
            json!({"tagName":tag,"addressKind":"scalar"}),
            DataType::Boolean,
        ))?;
        assert_eq!(scalar.address.name(), tag);
        assert_eq!(scalar.address.bit(), None);
        assert_eq!(scalar.read_types, [0xC1]);
        let byte = crate::types::TagTarget::try_from((json!({"tagName":tag}), DataType::Int8))?;
        assert_eq!(byte.address.name(), tag);
        assert_eq!(byte.read_types, [0xC2]);
        Ok(())
    }

    #[test]
    fn invalid_native_targets_and_lossy_scalar_encoding_fail_before_io() -> anyhow::Result<()> {
        for tag in ["1Tag", "Rows.1.Member", "Matrix[1,2,3,4]"] {
            assert!(
                crate::types::TagTarget::try_from((json!({"tagName":tag}), DataType::Int32,))
                    .is_err(),
                "{tag}"
            );
        }
        for tag in ["Flags[1,2]", "Word.64", "Word.1.Member", "Tag!"] {
            assert!(
                crate::types::TagTarget::try_from((
                    json!({"tagName":tag,"addressKind":"packedBooleanElement"}),
                    DataType::Boolean
                ))
                .is_err(),
                "{tag}"
            );
        }
        assert!(PreparedTagWrite::new(
            TagSelection::try_from((
                &rust_ethernet_ip::TagPath::parse("Text")?,
                rust_ethernet_ip::client::selection::AddressKind::Atomic
            ))?,
            &NGValue::String(Arc::from("a".repeat(256))),
            DataType::String,
            ValueCodec::new(rust_ethernet_ip_protocol::values::TextEncoding::Latin1, 255)?,
        )
        .is_err());
        assert!(PreparedTagWrite::new(
            TagSelection::try_from((
                &rust_ethernet_ip::TagPath::parse("Text")?,
                rust_ethernet_ip::client::selection::AddressKind::Atomic
            ))?,
            &NGValue::String(Arc::from("a".repeat(255))),
            DataType::String,
            ValueCodec::new(rust_ethernet_ip_protocol::values::TextEncoding::Latin1, 255)?,
        )
        .is_ok());
        Ok(())
    }
}
