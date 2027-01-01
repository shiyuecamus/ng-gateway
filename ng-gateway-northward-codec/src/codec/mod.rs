//! Northward envelope projection, zero-allocation borrowed uplink encoding, and downlink decoding.
//!
//! IMPORTANT:
//! - Write-point control JSON uses camelCase fields and mandatory `valueType` and `idempotencyKey`; untyped legacy payloads are rejected.
//! - Routing/selection is performed by `event.kind`.
//! - Uplink encoders (`EnvelopeJson`, `Kv`, `TimeseriesRows`) borrow directly from
//!   [`DeliveryView`] with zero `BTreeMap`, zero `Box<dyn Iterator>`, and zero `#[serde(flatten)]`
//!   intermediate buffering.

use crate::mapping::MappingError;
use chrono::Utc;
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_plugin_wire::envelope::{
    BorrowedWireEnvelope, EnvelopeAppRef, EnvelopeDeviceRef, EnvelopeEvent, EnvelopeKind,
    EnvelopeMetaRef, WireEnvelope, WirePayload,
};
use ng_gateway_sdk::{
    delivery_view::{BorrowedPointSample, DeliveryView},
    error::NorthwardError,
    northward::{
        envelope::northward::{NorthwardEnvelope, NorthwardEnvelopePayload},
        model::PointSnapshot,
        runtime_api::NorthwardRuntimeApi,
        NorthwardEvent,
    },
    sdk,
};
use serde::{
    ser::{SerializeMap, SerializeSeq, SerializeStruct},
    Serialize, Serializer,
};
use serde_json::{Error as JsonError, Value};
use std::{
    collections::HashMap,
    io::{ErrorKind as StdErrorKind, Write},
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

impl DecodeError {
    /// Only an intrinsic payload failure may be presented for durable
    /// quarantine. Cancellation, quota pressure and lost deadlines stay open.
    pub fn permanent(&self) -> bool {
        matches!(
            self,
            Self::Json(_)
                | Self::Payload(_)
                | Self::Schema(_)
                | Self::Mapping(
                    MappingError::InputJson(_)
                        | MappingError::Limit(_)
                        | MappingError::Eval { .. }
                        | MappingError::OutPath { .. }
                )
        )
    }
}

/// Encode a borrowed [`DeliveryView`] directly into `output` for a specific uplink format.
///
/// Streams JSON straight from borrowed sample records with zero `Arc<str>` allocation,
/// zero `BTreeMap` materialization, and zero `#[serde(flatten)]` buffering.
pub fn encode_uplink(
    format: NorthwardUplinkFormat,
    plugin_type: &str,
    app_id: i32,
    app_name: &str,
    view: DeliveryView<'_>,
    runtime: &dyn NorthwardRuntimeApi,
    output: &mut impl Write,
) -> Result<(), EncodeError> {
    match format {
        NorthwardUplinkFormat::EnvelopeJson => {
            let wire = BorrowedWireEnvelope {
                boot_contract: sdk::SDK_BOOT_CONTRACT,
                event: EnvelopeEvent {
                    kind: view.envelope_kind(),
                },
                envelope: Some(EnvelopeMetaRef {
                    ts_ms: view.timestamp_ms(),
                    app: EnvelopeAppRef {
                        id: app_id,
                        name: app_name,
                        plugin_type,
                    },
                    device: EnvelopeDeviceRef {
                        id: view.device_id(),
                        name: view.device_name(),
                        r#type: view.device_type(),
                    },
                }),
                payload: WirePayload {
                    data: view.untagged(),
                },
            };
            serde_json::to_writer(output, &wire)?;
        }
        NorthwardUplinkFormat::Kv { include_meta } => {
            serde_json::to_writer(
                output,
                &KvEnvelopeStream {
                    view,
                    runtime,
                    include_meta,
                },
            )?;
        }
        NorthwardUplinkFormat::TimeseriesRows { include_meta } => {
            serde_json::to_writer(
                output,
                &TimeseriesRowsStream {
                    view,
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
        match error {
            EncodeError::Mapping(cause) => Self::from(cause),
            EncodeError::Json(cause) => match cause.io_error_kind() {
                Some(StdErrorKind::ConnectionAborted) => Self::NotConnected,
                Some(StdErrorKind::TimedOut) => Self::Timeout {
                    timeout_ms: 0,
                    operation: "payload encoding".into(),
                },
                Some(StdErrorKind::FileTooLarge) => Self::UnsentPayloadTooLarge,
                Some(StdErrorKind::OutOfMemory) => Self::out_of_memory(),
                _ => Self::SerializationError {
                    reason: EncodeError::Json(cause).to_string(),
                },
            },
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

/// Zero-`BTreeMap`, zero-`#[serde(flatten)]` streaming serializer for KV envelopes.
struct KvEnvelopeStream<'a> {
    view: DeliveryView<'a>,
    runtime: &'a dyn NorthwardRuntimeApi,
    include_meta: bool,
}

impl Serialize for KvEnvelopeStream<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let ts_ms = match self.view {
            DeliveryView::Telemetry(t) => t.timestamp.timestamp_millis(),
            DeliveryView::Attributes(a) => a.timestamp.timestamp_millis(),
            _ => Utc::now().timestamp_millis(),
        };
        let mut s = serializer.serialize_struct("KvEnvelope", 2)?;
        s.serialize_field("ts_ms", &ts_ms)?;
        s.serialize_field(
            "values",
            &KvValuesStream {
                view: self.view,
                runtime: self.runtime,
                include_meta: self.include_meta,
            },
        )?;
        s.end()
    }
}

/// Streams KV sample entries preserving last-write-wins key uniqueness without `BTreeMap`.
struct KvValuesStream<'a> {
    view: DeliveryView<'a>,
    runtime: &'a dyn NorthwardRuntimeApi,
    include_meta: bool,
}

impl Serialize for KvValuesStream<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.view {
            DeliveryView::Telemetry(t) => {
                let len = t.values.len();
                if len <= 16 {
                    // Small batch fast path: zero heap allocation, preserve last-write-wins.
                    let mut map = serializer.serialize_map(None)?;
                    for idx in 0..len {
                        let Some(sample) = t.values.get(idx) else {
                            continue;
                        };
                        let superseded = (idx + 1..len).any(|later| {
                            t.values
                                .get(later)
                                .is_some_and(|next| next.point_key == sample.point_key)
                        });
                        if superseded {
                            continue;
                        }
                        let data_type = if self.include_meta {
                            rendering_metadata(self.runtime, sample.point_id)
                                .map(|meta| meta.data_type)
                        } else {
                            None
                        };
                        map.serialize_entry(
                            sample.point_key,
                            &KvSampleEntry { sample, data_type },
                        )?;
                    }
                    map.end()
                } else {
                    let mut last_idx: HashMap<&str, usize> = HashMap::with_capacity(len);
                    for (idx, sample) in t.values.iter().enumerate() {
                        last_idx.insert(sample.point_key, idx);
                    }
                    let mut map = serializer.serialize_map(Some(last_idx.len()))?;
                    for (idx, sample) in t.values.iter().enumerate() {
                        if last_idx.get(sample.point_key).copied() != Some(idx) {
                            continue;
                        }
                        let data_type = if self.include_meta {
                            rendering_metadata(self.runtime, sample.point_id)
                                .map(|meta| meta.data_type)
                        } else {
                            None
                        };
                        map.serialize_entry(
                            sample.point_key,
                            &KvSampleEntry { sample, data_type },
                        )?;
                    }
                    map.end()
                }
            }
            DeliveryView::Attributes(a) => {
                let total = a.client_attributes.len()
                    + a.shared_attributes.len()
                    + a.server_attributes.len();
                if total == 0 {
                    return serializer.serialize_map(Some(0))?.end();
                }
                let mut last_idx: HashMap<&str, usize> = HashMap::with_capacity(total);
                for (idx, sample) in a.iter_all().enumerate() {
                    last_idx.insert(sample.point_key, idx);
                }
                let mut map = serializer.serialize_map(Some(last_idx.len()))?;
                for (idx, sample) in a.iter_all().enumerate() {
                    if last_idx.get(sample.point_key).copied() != Some(idx) {
                        continue;
                    }
                    let data_type = if self.include_meta {
                        rendering_metadata(self.runtime, sample.point_id).map(|meta| meta.data_type)
                    } else {
                        None
                    };
                    map.serialize_entry(sample.point_key, &KvSampleEntry { sample, data_type })?;
                }
                map.end()
            }
            _ => serializer.serialize_map(Some(0))?.end(),
        }
    }
}

/// Direct map-streaming KV sample entry (eliminates `#[serde(flatten)]` buffering).
struct KvSampleEntry<'a> {
    sample: BorrowedPointSample<'a>,
    data_type: Option<DataType>,
}

impl Serialize for KvSampleEntry<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = 15 + usize::from(self.data_type.is_some());
        let mut map = serializer.serialize_map(Some(len))?;
        self.sample.serialize_fields_into_map(&mut map)?;
        if let Some(dt) = self.data_type {
            map.serialize_entry("data_type", &dt)?;
        }
        map.end()
    }
}

/// Direct map-streaming timeseries row entry (eliminates `#[serde(flatten)]` buffering).
struct TimeseriesRowEntry<'a> {
    ts_ms: Option<i64>,
    sample: BorrowedPointSample<'a>,
    data_type: Option<DataType>,
}

impl Serialize for TimeseriesRowEntry<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(17))?;
        map.serialize_entry("ts_ms", &self.ts_ms)?;
        self.sample.serialize_fields_into_map(&mut map)?;
        map.serialize_entry("data_type", &self.data_type)?;
        map.end()
    }
}

/// Stream rows directly from [`DeliveryView`] without allocating intermediate sample vectors.
struct TimeseriesRowsStream<'a> {
    view: DeliveryView<'a>,
    runtime: &'a dyn NorthwardRuntimeApi,
    include_meta: bool,
}

impl Serialize for TimeseriesRowsStream<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut output = serializer.serialize_seq(None)?;
        let mut emit = |sample: BorrowedPointSample<'_>| {
            let data_type = if self.include_meta {
                rendering_metadata(self.runtime, sample.point_id).map(|meta| meta.data_type)
            } else {
                None
            };
            output.serialize_element(&TimeseriesRowEntry {
                ts_ms: sample.data_time().map(|time| time.time.timestamp_millis()),
                sample,
                data_type,
            })
        };
        match self.view {
            DeliveryView::Telemetry(data) => data.values.iter().try_for_each(&mut emit)?,
            DeliveryView::Attributes(data) => data.iter_all().try_for_each(&mut emit)?,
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
        error::NorthwardResult,
        northward::{
            envelope::northward::{NorthwardEnvelopePayloadRef, NorthwardEnvelopeRef},
            model::{
                Command, WritePoint, WritePointError, WritePointResponse, WritePointResponseTarget,
            },
            runtime_api::{PointChanges, PointList, ScopeChanges},
            types::TargetType,
            NorthwardData,
        },
    };
    use std::{alloc::Layout, error::Error as StdError, sync::Arc, time::Instant};

    #[test]
    fn boot_control_envelopes_keep_exact_values_and_reject_other_contracts(
    ) -> Result<(), Box<dyn StdError>> {
        let request = WritePoint {
            received_at: Instant::now(),
            request_id: "business-1".into(),
            idempotency_key: "intent-1".parse().expect("fixture key"),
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
            Some("operator-intent-1".parse()?),
            "restart".into(),
            TargetType::SubDevice,
            7,
            "breaker".into(),
            serde_json::json!({"mode": "safe"}),
        );
        let event = NorthwardEvent::CommandReceived(command);
        let envelope = NorthwardEnvelopeRef::boot(NorthwardEnvelopePayloadRef::Event(&event));
        let bytes = serde_json::to_vec(&envelope)?;
        let json: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(json["payload"]["data"]["correlationId"], "1");
        assert_eq!(
            json["payload"]["data"]["idempotencyKey"],
            "operator-intent-1"
        );
        let Some(NorthwardEvent::CommandReceived(decoded)) =
            decode_downlink_envelope(&bytes, |kind| kind == EnvelopeKind::CommandReceived)?
        else {
            return Err("missing command".into());
        };
        assert_eq!(decoded.correlation_id, "1");
        assert_eq!(
            decoded.idempotency_key.as_ref().map(AsRef::as_ref),
            Some("operator-intent-1")
        );
        Ok(())
    }

    #[test]
    fn write_point_response_envelope_carries_exact_contract() -> Result<(), Box<dyn StdError>> {
        let budget = ByteBudget::try_new(64 * 1024)?;
        let lease = Shared::try_new(&budget, || DataLease::from(ByteLease::new(budget.clone())))?;
        let layout = Layout::new::<WritePointResponse>().size();
        lease.grow(layout)?;
        let message = lease.format(format_args!("point not writable"))?;
        let response = WritePointResponse::rejected(
            WritePointResponseTarget {
                request_id: "req-42".into(),
                point_id: 9,
                device_id: 3,
                device_name: Arc::from("pump"),
                point_key: Arc::from("speed"),
            },
            WritePointError::new(WritePointErrorKind::NotWritable, message),
            Utc::now(),
            lease,
        );
        let mut out = Vec::new();
        let data = NorthwardData::WritePointResponse(response);
        encode_uplink(
            NorthwardUplinkFormat::EnvelopeJson,
            "kafka",
            1,
            "app",
            DeliveryView::from_data(&data),
            &NoopRuntime,
            &mut out,
        )?;
        let json: Value = serde_json::from_slice(&out)?;
        assert_eq!(json["boot_contract"], "boot");
        assert_eq!(json["event"]["kind"], "write_point_response");
        assert_eq!(json["payload"]["data"]["requestId"], "req-42");
        Ok(())
    }

    struct NoopRuntime;
    impl NorthwardRuntimeApi for NoopRuntime {
        fn get_point_meta(&self, _: i32) -> NorthwardResult<Option<PointSnapshot>> {
            Ok(None)
        }
        fn get_point_meta_by_path(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> NorthwardResult<Option<PointSnapshot>> {
            Ok(None)
        }
        fn subscribe_point_changes(&self) -> NorthwardResult<PointChanges> {
            Err(NorthwardError::NotConnected)
        }
        fn list_point_meta(&self) -> NorthwardResult<PointList> {
            Ok(PointList::Local(Vec::new()))
        }
        fn subscribe_scope_changes(&self) -> NorthwardResult<ScopeChanges> {
            Err(NorthwardError::NotConnected)
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/codec/uplink_writer.rs"]
mod uplink_writer_tests;
