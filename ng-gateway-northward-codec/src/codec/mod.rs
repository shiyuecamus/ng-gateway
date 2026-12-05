//! Northward envelope projection, uplink encoding, and downlink decoding.
//!
//! IMPORTANT:
//! - Write-point control JSON uses camelCase fields and mandatory `valueType` and `idempotencyKey`; untyped legacy payloads are rejected.
//! - Routing/selection is performed by `event.kind`.

use crate::mapping::MappingError;
use chrono::Utc;
use ng_gateway_models::{sample::PointSample, value::data_type::DataType};
use ng_gateway_plugin_wire::envelope::{
    EnvelopeApp, EnvelopeDevice, EnvelopeKind, EnvelopeMeta, WireEnvelope,
};
use ng_gateway_sdk::{
    error::NorthwardError,
    northward::{
        envelope::northward::{
            NorthwardEnvelope, NorthwardEnvelopePayload, NorthwardEnvelopePayloadRef,
            NorthwardEnvelopeRef,
        },
        model::PointSnapshot,
        runtime_api::NorthwardRuntimeApi,
        NorthwardData, NorthwardEvent,
    },
    sdk,
};
use serde::{ser::SerializeSeq, Serialize, Serializer};
use serde_json::{Error as JsonError, Value};
use std::{
    collections::BTreeMap,
    io::{ErrorKind as StdErrorKind, Write},
    sync::Arc,
};
use thiserror::Error;

/// Payload decoration may be omitted if the indexed lookup is temporarily unavailable.
pub(crate) fn rendering_metadata(
    runtime: &dyn NorthwardRuntimeApi,
    point_id: i32,
) -> Option<PointSnapshot> {
    match runtime.get_point_meta(point_id) {
        Ok(point) => point,
        Err(error) => {
            tracing::warn!(point_id, %error, "optional point metadata could not be rendered");
            None
        }
    }
}

/// Uplink encoding formats supported by the built-in transports.
#[derive(Debug, Clone, Copy)]
pub enum NorthwardUplinkFormat {
    /// Stable envelope json:
    /// `{ boot_contract, event:{kind}, envelope:{...}, payload:{data} }`
    EnvelopeJson,
    /// Telemetry/attributes indexed by key, retaining each complete point sample.
    Kv {
        /// Include the configured point type in addition to canonical sample metadata.
        include_meta: bool,
    },
    /// Rows array friendly for lakes / TSDB ingestion.
    TimeseriesRows {
        /// Include the configured point type in addition to canonical sample metadata.
        include_meta: bool,
    },
}

/// Uplink encoding errors.
#[derive(Debug, Error)]
pub enum EncodeError {
    /// JSON serialization failed.
    #[error("json encode failed: {0}")]
    Json(#[from] JsonError),
    /// Declarative mapping failed (mapped_json).
    #[error("mapping failed: {0}")]
    Mapping(#[from] MappingError),
}

/// Downlink decoding errors.
#[derive(Debug, Error)]
pub enum DecodeError {
    /// JSON parse failed.
    #[error("json decode failed: {0}")]
    Json(#[from] JsonError),
    /// Schema validation failed (e.g. boot_contract mismatch).
    #[error("schema error: {0}")]
    Schema(String),
    /// Payload decode failed for matched kind.
    #[error("payload decode failed: {0}")]
    Payload(String),
    /// Declarative mapping failed (mapped_json).
    #[error("mapping failed: {0}")]
    Mapping(#[from] MappingError),
}

/// Encode a `NorthwardData` into bytes for a specific uplink format.
///
/// # Notes
/// - This function is designed for **high-throughput** paths: it avoids allocations where possible
///   and uses integer timestamps (unix ms) to reduce CPU overhead.
/// - For unsupported combinations (e.g., `Kv` on `DeviceConnected`), this returns a stable
///   fallback JSON object rather than an error, to keep configs tolerant.
pub fn encode_uplink(
    format: NorthwardUplinkFormat,
    plugin_type: &Arc<str>,
    app_id: i32,
    app_name: &Arc<str>,
    data: &NorthwardData,
    runtime: &dyn NorthwardRuntimeApi,
    output: &mut impl Write,
) -> Result<(), EncodeError> {
    match format {
        NorthwardUplinkFormat::EnvelopeJson => {
            let env = NorthwardEnvelopeRef::boot(NorthwardEnvelopePayloadRef::Data(data))
                .with_meta(build_envelope_meta(plugin_type, app_id, app_name, data));
            serde_json::to_writer(output, &env)?;
        }
        NorthwardUplinkFormat::Kv { include_meta } => {
            serde_json::to_writer(output, &KvEnvelope::new(data, runtime, include_meta))?;
        }
        NorthwardUplinkFormat::TimeseriesRows { include_meta } => {
            serde_json::to_writer(
                output,
                &TimeseriesRows {
                    data,
                    runtime,
                    include_meta,
                },
            )?;
        }
    }
    Ok(())
}

impl From<EncodeError> for NorthwardError {
    /// Keep controlled output allocation refusal separate from serialization or mapping errors.
    fn from(error: EncodeError) -> Self {
        if let EncodeError::Mapping(error) = error {
            return Self::from(error);
        }
        if matches!(&error,EncodeError::Json(json) if json.io_error_kind()==Some(StdErrorKind::ConnectionAborted))
        {
            return Self::NotConnected;
        }
        if matches!(&error,EncodeError::Json(json) if json.io_error_kind()==Some(StdErrorKind::TimedOut))
        {
            return Self::Timeout {
                timeout_ms: 0,
                operation: "payload encoding".into(),
            };
        }
        if matches!(&error, EncodeError::Mapping(MappingError::Allocation))
            || matches!(&error, EncodeError::Json(json) if json.io_error_kind() == Some(StdErrorKind::OutOfMemory))
        {
            Self::out_of_memory()
        } else {
            Self::SerializationError {
                reason: error.to_string(),
            }
        }
    }
}

/// Decode downlink `envelope_json` bytes into `NorthwardEvent`.
///
/// Return semantics:
/// - Ok(Some(ev)) => successfully decoded and matched the expected kind.
/// - Ok(None)     => message is valid but does not belong to this route (ignored, NOT an error).
/// - Err(e)       => message claimed to be this kind but failed to decode (error).
pub fn decode_downlink_envelope(
    bytes: &[u8],
    includes: impl FnOnce(EnvelopeKind) -> bool,
) -> Result<Option<NorthwardEvent>, DecodeError> {
    let wire: WireEnvelope<Value> = serde_json::from_slice(bytes)?;
    if wire.boot_contract != sdk::SDK_BOOT_CONTRACT {
        return Err(DecodeError::Schema(format!(
            "unsupported boot_contract {}",
            wire.boot_contract
        )));
    }
    let kind = wire.event.kind;
    if !includes(kind) {
        return Ok(None);
    }

    // Now that kind is matched, decode the strongly-typed payload and validate shape.
    let env = NorthwardEnvelope::try_from(wire).map_err(|e| DecodeError::Payload(e.to_string()))?;

    match (kind, env.payload) {
        (
            EnvelopeKind::WritePoint,
            NorthwardEnvelopePayload::Event(ev @ NorthwardEvent::WritePoint(_)),
        ) => Ok(Some(ev)),
        (
            EnvelopeKind::CommandReceived,
            NorthwardEnvelopePayload::Event(ev @ NorthwardEvent::CommandReceived(_)),
        ) => Ok(Some(ev)),
        (
            EnvelopeKind::RpcResponseReceived,
            NorthwardEnvelopePayload::Event(ev @ NorthwardEvent::RpcResponseReceived(_)),
        ) => Ok(Some(ev)),
        (other, _) => Err(DecodeError::Schema(format!(
            "expected_kind {other:?} is not a supported downlink kind"
        ))),
    }
}

fn build_envelope_meta(
    plugin_type: &Arc<str>,
    app_id: i32,
    app_name: &Arc<str>,
    data: &NorthwardData,
) -> EnvelopeMeta {
    let (device_id, device_name, device_type) = match data {
        NorthwardData::DeviceConnected(d) => (
            d.device_id,
            Arc::<str>::from(d.device_name.as_str()),
            Some(Arc::<str>::from(d.device_type.as_str())),
        ),
        NorthwardData::DeviceDisconnected(d) => (
            d.device_id,
            Arc::<str>::from(d.device_name.as_str()),
            Some(Arc::<str>::from(d.device_type.as_str())),
        ),
        NorthwardData::Telemetry(t) => {
            (t.device_id, Arc::<str>::from(t.device_name.as_str()), None)
        }
        NorthwardData::Attributes(a) => {
            (a.device_id, Arc::<str>::from(a.device_name.as_str()), None)
        }
        NorthwardData::Alarm(a) => (a.device_id, Arc::<str>::from(a.device_name.as_str()), None),
        NorthwardData::RpcResponse(r) => {
            let name = r.device_name.as_deref().unwrap_or_default();
            (r.device_id, Arc::<str>::from(name), None)
        }
        NorthwardData::WritePointResponse(r) => (r.device_id, Arc::<str>::from(""), None),
    };

    let ts_ms = match data {
        NorthwardData::DeviceConnected(_) | NorthwardData::DeviceDisconnected(_) => {
            Utc::now().timestamp_millis()
        }
        NorthwardData::Telemetry(t) => t.timestamp.timestamp_millis(),
        NorthwardData::Attributes(a) => a.timestamp.timestamp_millis(),
        NorthwardData::Alarm(a) => a.timestamp.timestamp_millis(),
        NorthwardData::RpcResponse(r) => r.timestamp.timestamp_millis(),
        NorthwardData::WritePointResponse(r) => r.completed_at.timestamp_millis(),
    };

    EnvelopeMeta {
        ts_ms,
        app: EnvelopeApp {
            id: app_id,
            name: Arc::clone(app_name),
            plugin_type: Arc::clone(plugin_type),
        },
        device: EnvelopeDevice {
            id: device_id,
            name: device_name,
            r#type: device_type,
        },
    }
}

#[derive(Debug, Serialize)]
pub struct KvEnvelope<'a> {
    ts_ms: i64,
    values: BTreeMap<&'a Arc<str>, KvValue<'a>>,
}

impl<'a> KvEnvelope<'a> {
    fn new(data: &'a NorthwardData, runtime: &dyn NorthwardRuntimeApi, include_meta: bool) -> Self {
        let (timestamp, samples): (_, Box<dyn Iterator<Item = &PointSample> + '_>) = match data {
            NorthwardData::Telemetry(t) => (t.timestamp, Box::new(t.values.iter())),
            NorthwardData::Attributes(a) => (
                a.timestamp,
                Box::new(
                    a.client_attributes
                        .iter()
                        .chain(a.shared_attributes.iter())
                        .chain(a.server_attributes.iter()),
                ),
            ),
            _ => {
                return Self {
                    ts_ms: Utc::now().timestamp_millis(),
                    values: BTreeMap::new(),
                }
            }
        };
        let values = samples
            .map(|sample| {
                let data_type = if include_meta {
                    rendering_metadata(runtime, sample.point_id).map(|meta| meta.data_type)
                } else {
                    None
                };
                (&sample.point_key, KvValue { sample, data_type })
            })
            .collect();
        Self {
            ts_ms: timestamp.timestamp_millis(),
            values,
        }
    }
}

/// A complete point sample with optional runtime type metadata.
#[derive(Debug, Serialize)]
pub struct KvValue<'a> {
    #[serde(flatten)]
    sample: &'a PointSample,
    #[serde(skip_serializing_if = "Option::is_none")]
    data_type: Option<DataType>,
}

/// One borrowed row retains the complete original sample contract.
#[derive(Debug, Serialize)]
pub struct TimeseriesRow<'a> {
    ts_ms: Option<i64>,
    #[serde(flatten)]
    sample: &'a PointSample,
    data_type: Option<DataType>,
}

/// Serialize rows lazily: no cloned sample Vec is built before the first output write.
struct TimeseriesRows<'a> {
    data: &'a NorthwardData,
    runtime: &'a dyn NorthwardRuntimeApi,
    include_meta: bool,
}

impl Serialize for TimeseriesRows<'_> {
    /// Preserve input scope order, per-point time, optional type metadata and empty fallback.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut output = serializer.serialize_seq(None)?;
        let mut row = |sample: &PointSample| {
            let data_type = if self.include_meta {
                rendering_metadata(self.runtime, sample.point_id).map(|meta| meta.data_type)
            } else {
                None
            };
            output.serialize_element(&TimeseriesRow {
                ts_ms: sample.data_time().map(|time| time.time.timestamp_millis()),
                sample,
                data_type,
            })
        };
        match self.data {
            NorthwardData::Telemetry(data) => data.values.iter().try_for_each(&mut row)?,
            NorthwardData::Attributes(data) => data
                .client_attributes
                .iter()
                .chain(data.shared_attributes.iter())
                .chain(data.server_attributes.iter())
                .try_for_each(&mut row)?,
            _ => {}
        }
        output.end()
    }
}

#[cfg(test)]
mod control_schema_tests {
    use super::*;
    use ng_gateway_error::control::WritePointErrorKind;
    use ng_gateway_models::value::NGValue;
    use ng_gateway_sdk::{
        admission::{ByteBudget, ByteLease, DataLease},
        allocation::Shared,
        northward::{
            model::{
                Command, WritePoint, WritePointError, WritePointResponse, WritePointResponseTarget,
            },
            types::TargetType,
        },
    };
    use std::{alloc::Layout, error::Error as StdError, time::Instant};

    #[test]
    fn boot_control_envelopes_keep_exact_values_and_reject_other_contracts(
    ) -> Result<(), Box<dyn StdError>> {
        let request = WritePoint {
            received_at: Instant::now(),
            request_id: "business-1".into(),
            idempotency_key: "intent-1".into(),
            point_id: 7,
            value: NGValue::UInt64(u64::MAX),
            timestamp: Utc::now(),
            timeout_ms: Some(5000),
        };
        let event = NorthwardEvent::WritePoint(request);
        let envelope = NorthwardEnvelopeRef::boot(NorthwardEnvelopePayloadRef::Event(&event));
        let bytes = serde_json::to_vec(&envelope)?;
        let json: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(json["boot_contract"], "boot");
        assert_eq!(json["payload"]["data"]["requestId"], "business-1");
        assert_eq!(json["payload"]["data"]["value"], u64::MAX.to_string());
        let Some(NorthwardEvent::WritePoint(decoded)) =
            decode_downlink_envelope(&bytes, |kind| kind == EnvelopeKind::WritePoint)?
        else {
            return Err("missing typed control".into());
        };
        assert_eq!(decoded.value, NGValue::UInt64(u64::MAX));
        for contract in ["", "pre-boot", "future"] {
            let mut invalid = json.clone();
            invalid["boot_contract"] = serde_json::json!(contract);
            assert!(
                decode_downlink_envelope(&serde_json::to_vec(&invalid)?, |kind| kind
                    == EnvelopeKind::WritePoint)
                .is_err()
            );
            assert!(serde_json::from_value::<NorthwardEnvelope>(invalid).is_err());
        }
        let mut invalid = envelope.clone();
        invalid.boot_contract = "pre-boot";
        assert!(serde_json::to_vec(&invalid).is_err());
        let mut numeric = json.clone();
        numeric["boot_contract"] = serde_json::json!(2);
        assert!(
            decode_downlink_envelope(&serde_json::to_vec(&numeric)?, |kind| kind
                == EnvelopeKind::WritePoint)
            .is_err()
        );
        let mut extra = json.clone();
        extra["schema_version"] = serde_json::json!(2);
        assert!(
            decode_downlink_envelope(&serde_json::to_vec(&extra)?, |kind| kind
                == EnvelopeKind::WritePoint)
            .is_err()
        );
        let mut legacy = json.clone();
        let body = legacy["payload"]["data"]
            .as_object_mut()
            .ok_or("control body")?;
        let request_id = body.remove("requestId").ok_or("request identity")?;
        body.insert("request_id".into(), request_id);
        assert!(
            decode_downlink_envelope(&serde_json::to_vec(&legacy)?, |kind| kind
                == EnvelopeKind::WritePoint)
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn boot_command_carries_distinct_reply_and_business_identity() -> Result<(), Box<dyn StdError>>
    {
        let command = Command::new(
            "1".into(),
            Some("operator-intent-1".into()),
            "operate".into(),
            TargetType::SubDevice,
            7,
            "device".into(),
            serde_json::json!({"value":"9223372036854775807"}),
        );
        let event = NorthwardEvent::CommandReceived(command);
        let envelope = NorthwardEnvelopeRef::boot(NorthwardEnvelopePayloadRef::Event(&event));
        let json = serde_json::to_value(&envelope)?;
        assert_eq!(json["payload"]["data"]["correlationId"], "1");
        assert_eq!(
            json["payload"]["data"]["idempotencyKey"],
            "operator-intent-1"
        );
        let Some(NorthwardEvent::CommandReceived(decoded)) =
            decode_downlink_envelope(&serde_json::to_vec(&json)?, |kind| {
                kind == EnvelopeKind::CommandReceived
            })?
        else {
            return Err("missing command event".into());
        };
        assert_eq!(decoded.correlation_id, "1");
        assert_eq!(
            decoded.idempotency_key.as_deref(),
            Some("operator-intent-1")
        );
        for old_field in ["command_id", "commandId", "correlation_id"] {
            let mut invalid = json.clone();
            invalid["payload"]["data"]
                .as_object_mut()
                .ok_or("command body")?
                .remove("correlationId");
            invalid["payload"]["data"][old_field] = serde_json::json!("1");
            assert!(
                decode_downlink_envelope(&serde_json::to_vec(&invalid)?, |kind| kind
                    == EnvelopeKind::CommandReceived)
                .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn write_point_response_uses_one_camel_case_contract_without_success_booleans(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let labels = ["device", "point"]
            .into_iter()
            .try_fold(0usize, |total, label| {
                let layout = Layout::new::<[usize; 2]>()
                    .extend(Layout::array::<u8>(label.len()).ok()?)
                    .ok()?
                    .0
                    .pad_to_align();
                total.checked_add(layout.size())
            })
            .ok_or("label layout")?;
        receiving.grow(labels)?;
        let response = WritePointResponse::rejected(
            WritePointResponseTarget {
                request_id: receiving.format(format_args!("business-1"))?,
                point_id: 7,
                device_id: 10,
                device_name: Arc::from("device"),
                point_key: Arc::from("point"),
            },
            WritePointError::new(
                WritePointErrorKind::InvalidRequest,
                receiving.format(format_args!("invalid request"))?,
            ),
            Utc::now(),
            receiving,
        );
        let json = serde_json::to_value(&response)?;
        assert_eq!(json["requestId"], "business-1");
        assert_eq!(json["pointId"], 7);
        assert_eq!(json["result"]["kind"], "rejected");
        assert!(json.get("request_id").is_none());
        assert!(json.get("success").is_none());
        let restored: WritePointResponse = serde_json::from_value(json)?;
        assert_eq!(restored.request_id, "business-1");
        assert!(restored.receiving().is_none());
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/codec/uplink_writer.rs"]
mod uplink_writer_tests;
