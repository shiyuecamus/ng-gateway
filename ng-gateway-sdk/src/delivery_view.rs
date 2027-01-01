//! Zero-materialization borrowed delivery views for ABI v5 northward payloads (D2).
//!
//! Both in-process (`Arc<NorthwardData>`) and cross-FFI (`ValidatedBinaryFrame`) payloads
//! project into the exact same borrowed [`DeliveryView`] without allocating `Vec<PointSample>`,
//! `String`, or per-sample `Arc<str>` on the plugin side.

use crate::{
    ffi::northward_binary::ValidatedBinaryFrame,
    northward::{
        model::{
            AlarmData, AttributeData, ClientRpcResponse, DeviceConnectedData,
            DeviceDisconnectedData, TelemetryData, WritePointResponse,
        },
        NorthwardData,
    },
};
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    sample::{
        time::{
            DataTimeFallback, DataTimeOrigin, DataTimestamp, ProtocolTimestamp, SourceTimeStatus,
        },
        Freshness, PointSample, QualityValidity, RawQuality, RetainedBacking, SampleOrigin,
        SampleUpdateKind, SourceQuality, TimeQuality,
    },
    value::{binary::BinaryValue, data_type::DataType, NGValue},
};
use ng_gateway_plugin_wire::envelope::EnvelopeKind;
use serde::{
    ser::{Error as SerializeError, SerializeMap, SerializeSeq, SerializeStruct},
    Serialize, Serializer,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    fmt::{Debug, Display, Formatter, Result as FmtResult},
    sync::Arc,
};

/// Borrowed device lifecycle payload (`DeviceConnected` or `DeviceDisconnected`).
#[derive(Clone, Copy, Debug)]
pub struct BorrowedDeviceLifecycle<'a> {
    /// Gateway device identifier.
    pub device_id: i32,
    /// Device name slice.
    pub device_name: &'a str,
    /// Device type slice.
    pub device_type: &'a str,
}

impl Serialize for BorrowedDeviceLifecycle<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("DeviceLifecycleData", 3)?;
        s.serialize_field("device_id", &self.device_id)?;
        s.serialize_field("device_name", self.device_name)?;
        s.serialize_field("device_type", self.device_type)?;
        s.end()
    }
}

/// Borrowed telemetry metadata view (empty, borrowed map, or pre-validated raw JSON object).
#[derive(Clone, Copy, Debug)]
pub enum BorrowedMetadata<'a> {
    /// Empty metadata object (`{}`).
    Empty,
    /// Borrowed map from in-process `TelemetryData`.
    Map(&'a HashMap<String, Value>),
    /// Pre-validated canonical JSON object slice from `ValidatedBinaryFrame`.
    RawJson(&'a str),
}

impl BorrowedMetadata<'_> {
    /// Returns `true` when the metadata map has no entries.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Map(map) => map.is_empty(),
            Self::RawJson(raw) => raw.is_empty() || *raw == "{}",
        }
    }
}

impl Serialize for BorrowedMetadata<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Empty => serializer.serialize_map(Some(0))?.end(),
            Self::Map(map) => map.serialize(serializer),
            Self::RawJson(raw) => {
                let parsed: Value = serde_json::from_str(raw).map_err(SerializeError::custom)?;
                parsed.serialize(serializer)
            }
        }
    }
}

/// Immutable routing identity from the same installed topology as every sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SampleSource<'a> {
    /// Channel display name at the acquisition revision.
    pub channel_name: &'a str,
    /// Device type at that revision.
    pub device_type: &'a str,
}

/// Borrowed telemetry batch view without per-sample heap materialization.
#[derive(Clone, Copy, Debug)]
pub struct BorrowedTelemetry<'a> {
    /// Gateway device identifier.
    pub device_id: i32,
    /// Device name slice.
    pub device_name: &'a str,
    /// Absent for data outside an installed topology. A required route must refuse absence.
    pub source: Option<SampleSource<'a>>,
    /// Batch timestamp.
    pub timestamp: DateTime<Utc>,
    /// Borrowed random-access sample list.
    pub values: SampleSliceView<'a>,
    /// Borrowed optional metadata object.
    pub metadata: BorrowedMetadata<'a>,
}

impl Serialize for BorrowedTelemetry<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("TelemetryData", 5)?;
        s.serialize_field("device_id", &self.device_id)?;
        s.serialize_field("device_name", self.device_name)?;
        s.serialize_field("timestamp", &self.timestamp)?;
        s.serialize_field("values", &self.values)?;
        s.serialize_field("metadata", &self.metadata)?;
        s.end()
    }
}

/// Borrowed attribute batch view preserving exact client/shared/server scopes.
#[derive(Clone, Copy, Debug)]
pub struct BorrowedAttributes<'a> {
    /// Gateway device identifier.
    pub device_id: i32,
    /// Device name slice.
    pub device_name: &'a str,
    /// Absent for data outside an installed topology. A required route must refuse absence.
    pub source: Option<SampleSource<'a>>,
    /// Batch timestamp.
    pub timestamp: DateTime<Utc>,
    /// Client-scope attribute samples.
    pub client_attributes: SampleSliceView<'a>,
    /// Shared-scope attribute samples.
    pub shared_attributes: SampleSliceView<'a>,
    /// Server-scope attribute samples.
    pub server_attributes: SampleSliceView<'a>,
}

impl<'a> BorrowedAttributes<'a> {
    /// Return the first sample across client, shared, and server scopes (if any).
    pub fn first_sample(&self) -> Option<BorrowedPointSample<'a>> {
        self.client_attributes
            .get(0)
            .or_else(|| self.shared_attributes.get(0))
            .or_else(|| self.server_attributes.get(0))
    }

    /// Iterate across all three attribute scopes in canonical order (`client`, `shared`, `server`).
    pub fn iter_all(&self) -> impl Iterator<Item = BorrowedPointSample<'a>> + 'a {
        self.client_attributes
            .iter()
            .chain(self.shared_attributes.iter())
            .chain(self.server_attributes.iter())
    }
}

impl Serialize for BorrowedAttributes<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("AttributeData", 6)?;
        s.serialize_field("device_id", &self.device_id)?;
        s.serialize_field("device_name", self.device_name)?;
        s.serialize_field("timestamp", &self.timestamp)?;
        s.serialize_field("client_attributes", &self.client_attributes)?;
        s.serialize_field("shared_attributes", &self.shared_attributes)?;
        s.serialize_field("server_attributes", &self.server_attributes)?;
        s.end()
    }
}

/// Borrowed view over any northward delivery payload (in-process or ABI v5 flat binary frame).
#[derive(Clone, Copy, Debug, Serialize)]
pub enum DeliveryView<'a> {
    /// Device connected lifecycle event.
    DeviceConnected(BorrowedDeviceLifecycle<'a>),
    /// Device disconnected lifecycle event.
    DeviceDisconnected(BorrowedDeviceLifecycle<'a>),
    /// Telemetry point samples.
    Telemetry(BorrowedTelemetry<'a>),
    /// Scoped attribute point samples.
    Attributes(BorrowedAttributes<'a>),
    /// Alarm payload (rare control/alarm path).
    Alarm(&'a AlarmData),
    /// Client RPC response (reply lane).
    RpcResponse(&'a ClientRpcResponse),
    /// Write-point response (reply lane).
    WritePointResponse(&'a WritePointResponse),
}

impl<'a> DeliveryView<'a> {
    /// Construct a zero-copy view borrowing directly from an in-process [`NorthwardData`].
    pub fn from_data(data: &'a NorthwardData) -> Self {
        match data {
            NorthwardData::DeviceConnected(d) => Self::DeviceConnected(BorrowedDeviceLifecycle {
                device_id: d.device_id,
                device_name: d.device_name.as_str(),
                device_type: d.device_type.as_str(),
            }),
            NorthwardData::DeviceDisconnected(d) => {
                Self::DeviceDisconnected(BorrowedDeviceLifecycle {
                    device_id: d.device_id,
                    device_name: d.device_name.as_str(),
                    device_type: d.device_type.as_str(),
                })
            }
            NorthwardData::Telemetry(t) => Self::Telemetry(BorrowedTelemetry {
                device_id: t.device_id,
                device_name: t.device_name.as_str(),
                source: None,
                timestamp: t.timestamp,
                values: SampleSliceView::Slice(&t.values),
                metadata: if t.metadata.is_empty() {
                    BorrowedMetadata::Empty
                } else {
                    BorrowedMetadata::Map(&t.metadata)
                },
            }),
            NorthwardData::Attributes(a) => Self::Attributes(BorrowedAttributes {
                device_id: a.device_id,
                device_name: a.device_name.as_str(),
                source: None,
                timestamp: a.timestamp,
                client_attributes: SampleSliceView::Slice(&a.client_attributes),
                shared_attributes: SampleSliceView::Slice(&a.shared_attributes),
                server_attributes: SampleSliceView::Slice(&a.server_attributes),
            }),
            NorthwardData::Alarm(a) => Self::Alarm(a),
            NorthwardData::RpcResponse(r) => Self::RpcResponse(r),
            NorthwardData::WritePointResponse(r) => Self::WritePointResponse(r),
        }
    }

    /// Return the stable [`EnvelopeKind`] discriminator for this payload.
    pub const fn envelope_kind(&self) -> EnvelopeKind {
        match self {
            Self::DeviceConnected(_) => EnvelopeKind::DeviceConnected,
            Self::DeviceDisconnected(_) => EnvelopeKind::DeviceDisconnected,
            Self::Telemetry(_) => EnvelopeKind::Telemetry,
            Self::Attributes(_) => EnvelopeKind::Attributes,
            Self::Alarm(_) => EnvelopeKind::Alarm,
            Self::RpcResponse(_) => EnvelopeKind::RpcResponse,
            Self::WritePointResponse(_) => EnvelopeKind::WritePointResponse,
        }
    }

    /// Return the owning device identifier.
    pub const fn device_id(&self) -> i32 {
        match self {
            Self::DeviceConnected(d) | Self::DeviceDisconnected(d) => d.device_id,
            Self::Telemetry(t) => t.device_id,
            Self::Attributes(a) => a.device_id,
            Self::Alarm(a) => a.device_id,
            Self::RpcResponse(r) => r.device_id,
            Self::WritePointResponse(r) => r.device_id,
        }
    }

    /// Return the device name slice (empty string for write-point responses without device name).
    pub fn device_name(&self) -> &'a str {
        match self {
            Self::DeviceConnected(d) | Self::DeviceDisconnected(d) => d.device_name,
            Self::Telemetry(t) => t.device_name,
            Self::Attributes(a) => a.device_name,
            Self::Alarm(a) => a.device_name.as_str(),
            Self::RpcResponse(r) => r.device_name.as_deref().unwrap_or_default(),
            Self::WritePointResponse(_) => "",
        }
    }

    /// Return the device type slice when carried by the payload.
    pub const fn device_type(&self) -> Option<&'a str> {
        match self {
            Self::DeviceConnected(d) | Self::DeviceDisconnected(d) => Some(d.device_type),
            _ => None,
        }
    }

    /// Return the canonical payload timestamp in Unix milliseconds.
    pub fn timestamp_ms(&self) -> i64 {
        match self {
            Self::DeviceConnected(_) | Self::DeviceDisconnected(_) => Utc::now().timestamp_millis(),
            Self::Telemetry(t) => t.timestamp.timestamp_millis(),
            Self::Attributes(a) => a.timestamp.timestamp_millis(),
            Self::Alarm(a) => a.timestamp.timestamp_millis(),
            Self::RpcResponse(r) => r.timestamp.timestamp_millis(),
            Self::WritePointResponse(r) => r.completed_at.timestamp_millis(),
        }
    }

    /// Serialize the untagged inner payload object (used under `payload.data` in wire envelopes).
    pub fn serialize_untagged<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::DeviceConnected(d) | Self::DeviceDisconnected(d) => d.serialize(serializer),
            Self::Telemetry(t) => t.serialize(serializer),
            Self::Attributes(a) => a.serialize(serializer),
            Self::Alarm(a) => a.serialize(serializer),
            Self::RpcResponse(r) => r.serialize(serializer),
            Self::WritePointResponse(r) => r.serialize(serializer),
        }
    }

    /// Wrapper that serializes this view untagged for `WirePayload<DeliveryViewUntagged<'_>>`.
    pub const fn untagged(&self) -> DeliveryViewUntagged<'a> {
        DeliveryViewUntagged(*self)
    }

    /// Materialize an owned [`NorthwardData`] copy for data/lifecycle/alarm/RPC variants
    /// (returns `None` for non-cloneable [`WritePointResponse`]; intended for tests/diagnostics only).
    pub fn to_owned_data(&self) -> Option<NorthwardData> {
        Some(match self {
            Self::DeviceConnected(d) => NorthwardData::DeviceConnected(DeviceConnectedData {
                device_id: d.device_id,
                device_name: d.device_name.to_owned(),
                device_type: d.device_type.to_owned(),
            }),
            Self::DeviceDisconnected(d) => {
                NorthwardData::DeviceDisconnected(DeviceDisconnectedData {
                    device_id: d.device_id,
                    device_name: d.device_name.to_owned(),
                    device_type: d.device_type.to_owned(),
                })
            }
            Self::Telemetry(t) => {
                let metadata = match t.metadata {
                    BorrowedMetadata::Empty => HashMap::new(),
                    BorrowedMetadata::Map(map) => map.clone(),
                    BorrowedMetadata::RawJson(raw) => serde_json::from_str(raw).unwrap_or_default(),
                };
                NorthwardData::Telemetry(TelemetryData {
                    device_id: t.device_id,
                    device_name: t.device_name.to_owned(),
                    timestamp: t.timestamp,
                    values: t.values.iter().map(|s| s.to_owned_sample()).collect(),
                    metadata,
                })
            }
            Self::Attributes(a) => NorthwardData::Attributes(AttributeData {
                device_id: a.device_id,
                device_name: a.device_name.to_owned(),
                timestamp: a.timestamp,
                client_attributes: a
                    .client_attributes
                    .iter()
                    .map(|s| s.to_owned_sample())
                    .collect(),
                shared_attributes: a
                    .shared_attributes
                    .iter()
                    .map(|s| s.to_owned_sample())
                    .collect(),
                server_attributes: a
                    .server_attributes
                    .iter()
                    .map(|s| s.to_owned_sample())
                    .collect(),
            }),
            Self::Alarm(a) => NorthwardData::Alarm((*a).clone()),
            Self::RpcResponse(r) => NorthwardData::RpcResponse((*r).clone()),
            Self::WritePointResponse(_) => return None,
        })
    }
}

/// Serialization adapter emitting a [`DeliveryView`] without an outer enum tag.
#[derive(Clone, Copy, Debug)]
pub struct DeliveryViewUntagged<'a>(DeliveryView<'a>);

impl Serialize for DeliveryViewUntagged<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize_untagged(serializer)
    }
}

/// An immutable host selection whose point owners remain shared across destination attempts.
pub trait DeliverySelection: Send + Sync + Debug {
    /// Borrow this exact group's frozen context and sample range.
    fn view(&self) -> DeliveryView<'_>;
    /// Resolve one retained sample by its position in the selection.
    fn sample(&self, index: usize) -> Option<&PointSample>;
}

/// Zero-allocation random-access sequence of borrowed point samples.
#[derive(Clone, Copy, Debug)]
pub enum SampleSliceView<'a> {
    /// Borrowed directly from an in-process `PointSample` slice.
    Slice(&'a [PointSample]),
    /// Noncontiguous shared point owners selected by a destination's scheduler.
    Selected {
        owner: &'a dyn DeliverySelection,
        len: usize,
    },
    /// Borrowed directly from fixed-stride records inside a validated ABI v5 binary frame.
    Frame {
        /// Owning validated flat binary frame.
        frame: &'a ValidatedBinaryFrame,
        /// Starting sample record index within the frame's sample table.
        start: usize,
        /// Number of contiguous sample records in this slice.
        len: usize,
    },
}

impl<'a> SampleSliceView<'a> {
    /// Number of samples in this slice.
    pub const fn len(&self) -> usize {
        match self {
            Self::Slice(slice) => slice.len(),
            Self::Frame { len, .. } | Self::Selected { len, .. } => *len,
        }
    }

    /// Returns `true` when there are no samples.
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Read one borrowed sample at `index` in O(1) without heap allocation.
    pub fn get(&self, index: usize) -> Option<BorrowedPointSample<'a>> {
        match self {
            Self::Slice(slice) => slice.get(index).map(BorrowedPointSample::from_sample),
            Self::Selected { owner, len } => {
                if index >= *len {
                    return None;
                }
                owner.sample(index).map(BorrowedPointSample::from_sample)
            }
            Self::Frame { frame, start, len } => {
                if index >= *len {
                    None
                } else {
                    frame.sample_at(*start + index)
                }
            }
        }
    }

    /// Iterate over all borrowed samples in order.
    pub fn iter(&self) -> SampleViewIter<'a> {
        SampleViewIter {
            view: *self,
            index: 0,
        }
    }
}

impl Serialize for SampleSliceView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.len()))?;
        for sample in self.iter() {
            seq.serialize_element(&sample)?;
        }
        seq.end()
    }
}

/// Exact-size iterator yielding [`BorrowedPointSample`] without heap allocation.
#[derive(Clone, Debug)]
pub struct SampleViewIter<'a> {
    view: SampleSliceView<'a>,
    index: usize,
}

impl<'a> Iterator for SampleViewIter<'a> {
    type Item = BorrowedPointSample<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let item = self.view.get(self.index)?;
        self.index += 1;
        Some(item)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.view.len().saturating_sub(self.index);
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for SampleViewIter<'_> {}

/// Zero-copy borrowed protocol value matching [`NGValue`] variants losslessly.
#[derive(Clone, Copy, Debug)]
pub enum BorrowedValue<'a> {
    /// Boolean scalar.
    Boolean(bool),
    /// Signed 8-bit integer.
    Int8(i8),
    /// Unsigned 8-bit integer.
    UInt8(u8),
    /// Signed 16-bit integer.
    Int16(i16),
    /// Unsigned 16-bit integer.
    UInt16(u16),
    /// Signed 32-bit integer.
    Int32(i32),
    /// Unsigned 32-bit integer.
    UInt32(u32),
    /// Signed 64-bit integer.
    Int64(i64),
    /// Unsigned 64-bit integer.
    UInt64(u64),
    /// 32-bit IEEE-754 floating point.
    Float32(f32),
    /// 64-bit IEEE-754 floating point.
    Float64(f64),
    /// Borrowed UTF-8 text.
    String(&'a str),
    /// Borrowed binary payload slice.
    Binary(&'a [u8]),
    /// Unix timestamp milliseconds.
    Timestamp(i64),
    /// Signed 128-bit integer.
    Int128(i128),
}

impl<'a> BorrowedValue<'a> {
    /// Borrow directly from an owned [`NGValue`].
    pub fn from_ng_value(value: &'a NGValue) -> Self {
        match value {
            NGValue::Boolean(v) => Self::Boolean(*v),
            NGValue::Int8(v) => Self::Int8(*v),
            NGValue::UInt8(v) => Self::UInt8(*v),
            NGValue::Int16(v) => Self::Int16(*v),
            NGValue::UInt16(v) => Self::UInt16(*v),
            NGValue::Int32(v) => Self::Int32(*v),
            NGValue::UInt32(v) => Self::UInt32(*v),
            NGValue::Int64(v) => Self::Int64(*v),
            NGValue::UInt64(v) => Self::UInt64(*v),
            NGValue::Float32(v) => Self::Float32(*v),
            NGValue::Float64(v) => Self::Float64(*v),
            NGValue::String(v) => Self::String(v.as_ref()),
            NGValue::Binary(v) => Self::Binary(v.as_ref()),
            NGValue::Timestamp(v) => Self::Timestamp(*v),
            NGValue::Int128(v) => Self::Int128(*v),
        }
    }

    /// Return the logical [`DataType`] of this value.
    pub const fn data_type(&self) -> DataType {
        match self {
            Self::Boolean(_) => DataType::Boolean,
            Self::Int8(_) => DataType::Int8,
            Self::UInt8(_) => DataType::UInt8,
            Self::Int16(_) => DataType::Int16,
            Self::UInt16(_) => DataType::UInt16,
            Self::Int32(_) => DataType::Int32,
            Self::UInt32(_) => DataType::UInt32,
            Self::Int64(_) => DataType::Int64,
            Self::UInt64(_) => DataType::UInt64,
            Self::Float32(_) => DataType::Float32,
            Self::Float64(_) => DataType::Float64,
            Self::String(_) => DataType::String,
            Self::Binary(_) => DataType::Binary,
            Self::Timestamp(_) => DataType::Timestamp,
            Self::Int128(_) => DataType::Int128,
        }
    }

    /// Materialize an owned [`NGValue`].
    pub fn to_owned_value(&self) -> NGValue {
        match self {
            Self::Boolean(v) => NGValue::Boolean(*v),
            Self::Int8(v) => NGValue::Int8(*v),
            Self::UInt8(v) => NGValue::UInt8(*v),
            Self::Int16(v) => NGValue::Int16(*v),
            Self::UInt16(v) => NGValue::UInt16(*v),
            Self::Int32(v) => NGValue::Int32(*v),
            Self::UInt32(v) => NGValue::UInt32(*v),
            Self::Int64(v) => NGValue::Int64(*v),
            Self::UInt64(v) => NGValue::UInt64(*v),
            Self::Float32(v) => NGValue::Float32(*v),
            Self::Float64(v) => NGValue::Float64(*v),
            Self::String(v) => NGValue::String(Arc::from(*v)),
            Self::Binary(v) => NGValue::Binary(BinaryValue::from(*v)),
            Self::Timestamp(v) => NGValue::Timestamp(*v),
            Self::Int128(v) => NGValue::Int128(*v),
        }
    }
}

/// Borrowed raw protocol quality bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BorrowedRawQuality<'a> {
    /// Protocol defining the bit layout.
    pub protocol: &'a str,
    /// Original wire bytes.
    pub bytes: &'a [u8],
    /// Number of meaningful bits.
    pub bit_len: u16,
}

impl BorrowedRawQuality<'_> {
    /// Materialize an owned [`RawQuality`].
    pub fn to_owned(&self) -> RawQuality {
        RawQuality {
            protocol: Arc::from(self.protocol),
            bytes: Arc::from(self.bytes),
            bit_len: self.bit_len,
        }
    }
}

impl Serialize for BorrowedRawQuality<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("RawQuality", 3)?;
        s.serialize_field("protocol", self.protocol)?;
        s.serialize_field("bytes", self.bytes)?;
        s.serialize_field("bitLen", &self.bit_len)?;
        s.end()
    }
}

/// Borrowed source quality matching [`SourceQuality`] JSON encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BorrowedSourceQuality<'a> {
    /// Normalized source validity.
    pub validity: QualityValidity,
    /// Original protocol quality bits when present.
    pub raw: Option<BorrowedRawQuality<'a>>,
    /// Source test/simulation state when established.
    pub test: Option<bool>,
}

impl BorrowedSourceQuality<'_> {
    /// Materialize an owned [`SourceQuality`].
    pub fn to_owned(&self) -> SourceQuality {
        SourceQuality {
            validity: self.validity,
            raw: self.raw.map(|r| r.to_owned()),
            test: self.test,
        }
    }
}

impl Serialize for BorrowedSourceQuality<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("SourceQuality", 3)?;
        s.serialize_field("validity", &self.validity)?;
        s.serialize_field("raw", &self.raw)?;
        s.serialize_field("test", &self.test)?;
        s.end()
    }
}

/// Borrowed source-clock quality matching [`TimeQuality`] JSON encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BorrowedTimeQuality<'a> {
    /// Protocol time validity.
    pub validity: QualityValidity,
    /// Source reported failed clock.
    pub clock_failure: Option<bool>,
    /// Source reported unsynchronized clock.
    pub clock_not_synchronized: Option<bool>,
    /// Leap-second knowledge flag.
    pub leap_seconds_known: Option<bool>,
    /// Seasonal summer-time flag.
    pub summer_time: Option<bool>,
    /// Substituted timestamp flag.
    pub substituted: Option<bool>,
    /// Protocol accuracy indicator.
    pub accuracy: Option<u8>,
    /// Unmodified protocol time-quality bits.
    pub raw: Option<BorrowedRawQuality<'a>>,
}

impl BorrowedTimeQuality<'_> {
    /// Materialize an owned [`TimeQuality`].
    pub fn to_owned(&self) -> TimeQuality {
        TimeQuality {
            validity: self.validity,
            clock_failure: self.clock_failure,
            clock_not_synchronized: self.clock_not_synchronized,
            leap_seconds_known: self.leap_seconds_known,
            summer_time: self.summer_time,
            substituted: self.substituted,
            accuracy: self.accuracy,
            raw: self.raw.map(|r| r.to_owned()),
        }
    }
}

impl Serialize for BorrowedTimeQuality<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("TimeQuality", 8)?;
        s.serialize_field("validity", &self.validity)?;
        s.serialize_field("clockFailure", &self.clock_failure)?;
        s.serialize_field("clockNotSynchronized", &self.clock_not_synchronized)?;
        s.serialize_field("leapSecondsKnown", &self.leap_seconds_known)?;
        s.serialize_field("summerTime", &self.summer_time)?;
        s.serialize_field("substituted", &self.substituted)?;
        s.serialize_field("accuracy", &self.accuracy)?;
        s.serialize_field("raw", &self.raw)?;
        s.end()
    }
}

/// Borrowed sample origin matching [`SampleOrigin`] JSON encoding (decimal-string epochs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BorrowedSampleOrigin<'a> {
    /// Stable source binding identifier.
    pub source_id: Option<&'a str>,
    /// Configuration generation.
    pub config_epoch: Option<ConfigEpoch>,
    /// Transport session generation.
    pub session_epoch: Option<SessionEpoch>,
    /// Source model/publisher generation.
    pub source_epoch: Option<u64>,
}

impl BorrowedSampleOrigin<'_> {
    /// Materialize an owned [`SampleOrigin`].
    pub fn to_owned(&self) -> SampleOrigin {
        SampleOrigin {
            source_id: self.source_id.map(Arc::from),
            config_epoch: self.config_epoch,
            session_epoch: self.session_epoch,
            source_epoch: self.source_epoch,
        }
    }
}

struct DecimalU64(u64);

impl Serialize for DecimalU64 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl Serialize for BorrowedSampleOrigin<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("SampleOrigin", 4)?;
        s.serialize_field("sourceId", &self.source_id)?;
        s.serialize_field("configEpoch", &self.config_epoch)?;
        s.serialize_field("sessionEpoch", &self.session_epoch)?;
        s.serialize_field("sourceEpoch", &self.source_epoch.map(DecimalU64))?;
        s.end()
    }
}

/// Zero-copy borrowed view of one canonical [`PointSample`].
#[derive(Clone, Copy, Debug)]
pub struct BorrowedPointSample<'a> {
    /// Stable point identifier.
    pub point_id: i32,
    /// Point key within its device.
    pub point_key: &'a str,
    /// Last observed value, if present.
    pub value: Option<BorrowedValue<'a>>,
    /// Exact logical value type.
    pub value_type: Option<DataType>,
    /// Source quality.
    pub source_quality: BorrowedSourceQuality<'a>,
    /// Gateway freshness.
    pub freshness: Freshness,
    /// Source timestamp, if explicitly supplied.
    pub source_time: Option<DateTime<Utc>>,
    /// Source timestamp availability classification.
    pub source_time_status: SourceTimeStatus,
    /// Source-clock quality.
    pub time_quality: Option<BorrowedTimeQuality<'a>>,
    /// Protocol-level clock evidence.
    pub protocol_time: Option<ProtocolTimestamp>,
    /// Gateway reception timestamp.
    pub received_time: Option<DateTime<Utc>>,
    /// Gateway state publication timestamp.
    pub state_changed_at: DateTime<Utc>,
    /// Producer binding and epochs.
    pub origin: BorrowedSampleOrigin<'a>,
    /// Observation vs freshness update kind.
    pub update_kind: SampleUpdateKind,
}

impl<'a> BorrowedPointSample<'a> {
    /// Borrow directly from an owned [`PointSample`].
    pub fn from_sample(sample: &'a PointSample) -> Self {
        Self {
            point_id: sample.point_id,
            point_key: sample.point_key.as_ref(),
            value: sample.value.as_ref().map(BorrowedValue::from_ng_value),
            value_type: sample.value_type,
            source_quality: BorrowedSourceQuality {
                validity: sample.source_quality.validity,
                raw: sample
                    .source_quality
                    .raw
                    .as_ref()
                    .map(|raw| BorrowedRawQuality {
                        protocol: raw.protocol.as_ref(),
                        bytes: raw.bytes.as_ref(),
                        bit_len: raw.bit_len,
                    }),
                test: sample.source_quality.test,
            },
            freshness: sample.freshness,
            source_time: sample.source_time,
            source_time_status: sample.source_time_status,
            time_quality: sample.time_quality.as_ref().map(|tq| BorrowedTimeQuality {
                validity: tq.validity,
                clock_failure: tq.clock_failure,
                clock_not_synchronized: tq.clock_not_synchronized,
                leap_seconds_known: tq.leap_seconds_known,
                summer_time: tq.summer_time,
                substituted: tq.substituted,
                accuracy: tq.accuracy,
                raw: tq.raw.as_ref().map(|raw| BorrowedRawQuality {
                    protocol: raw.protocol.as_ref(),
                    bytes: raw.bytes.as_ref(),
                    bit_len: raw.bit_len,
                }),
            }),
            protocol_time: sample.protocol_time,
            received_time: sample.received_time,
            state_changed_at: sample.state_changed_at,
            origin: BorrowedSampleOrigin {
                source_id: sample.origin.source_id.as_deref(),
                config_epoch: sample.origin.config_epoch,
                session_epoch: sample.origin.session_epoch,
                source_epoch: sample.origin.source_epoch,
            },
            update_kind: sample.update_kind,
        }
    }

    /// Validate clock evidence invariants (identical to [`PointSample::validate_time`]).
    pub fn validate_time(&self) -> Result<(), &'static str> {
        if (self.source_time_status == SourceTimeStatus::Provided) != self.source_time.is_some() {
            return Err("source timestamp and availability disagree");
        }
        if self.update_kind == SampleUpdateKind::Observation && self.received_time.is_none() {
            return Err("source observation requires reception time");
        }
        if self.received_time.is_none()
            && (self.value.is_some() || self.freshness == Freshness::Current)
        {
            return Err("initialized or current point requires reception time");
        }
        if (self.source_time_status == SourceTimeStatus::NotObserved)
            != self.received_time.is_none()
        {
            return Err("source observation and time availability disagree");
        }
        Ok(())
    }

    /// Select the canonical output data timestamp (identical to [`PointSample::data_time`]).
    pub fn data_time(&self) -> Option<DataTimestamp> {
        let received = self.received_time?;
        if self.update_kind != SampleUpdateKind::Observation {
            return Some(DataTimestamp {
                time: self.state_changed_at,
                origin: DataTimeOrigin::GatewayStateChanged,
                fallback: None,
            });
        }
        let fallback = if self.source_time.is_none() {
            Some(DataTimeFallback::Unavailable {
                status: self.source_time_status,
            })
        } else if let Some(quality) = &self.time_quality {
            if quality.clock_failure == Some(true) {
                Some(DataTimeFallback::ClockFailure)
            } else if quality.clock_not_synchronized == Some(true) {
                Some(DataTimeFallback::Unsynchronized)
            } else if quality.validity == QualityValidity::Invalid {
                Some(DataTimeFallback::Invalid)
            } else {
                None
            }
        } else {
            None
        };
        Some(DataTimestamp {
            time: if fallback.is_none() {
                self.source_time?
            } else {
                received
            },
            origin: if fallback.is_none() {
                DataTimeOrigin::Source
            } else {
                DataTimeOrigin::GatewayReceived
            },
            fallback,
        })
    }

    /// Time the gateway received a value or learned its current freshness status
    /// (identical to [`PointSample::gateway_time`]).
    pub fn gateway_time(&self) -> Option<DateTime<Utc>> {
        self.received_time.map(|received| {
            if self.update_kind != SampleUpdateKind::Observation {
                self.state_changed_at
            } else {
                received
            }
        })
    }

    /// Stream all 15 canonical `PointSample` fields directly into an open [`SerializeMap`].
    ///
    /// Allows `KvValue` and `TimeseriesRow` encoders to emit canonical sample fields alongside
    /// extra fields (`ts_ms`, `data_type`) with zero `#[serde(flatten)]` buffering overhead.
    pub fn serialize_fields_into_map<M: SerializeMap>(&self, map: &mut M) -> Result<(), M::Error> {
        self.validate_time().map_err(SerializeError::custom)?;
        map.serialize_entry("pointId", &self.point_id)?;
        map.serialize_entry("pointKey", self.point_key)?;
        map.serialize_entry("value", &BorrowedSampleValue(self.value))?;
        map.serialize_entry("valueType", &self.value_type)?;
        map.serialize_entry("sourceQuality", &self.source_quality)?;
        map.serialize_entry("freshness", &self.freshness)?;
        map.serialize_entry("sourceTime", &self.source_time)?;
        map.serialize_entry("sourceTimeStatus", &self.source_time_status)?;
        map.serialize_entry("timeQuality", &self.time_quality)?;
        map.serialize_entry("protocolTime", &self.protocol_time)?;
        map.serialize_entry("receivedTime", &self.received_time)?;
        map.serialize_entry("stateChangedAt", &self.state_changed_at)?;
        map.serialize_entry("dataTime", &self.data_time())?;
        map.serialize_entry("origin", &self.origin)?;
        map.serialize_entry("updateKind", &self.update_kind)?;
        Ok(())
    }

    /// Materialize an owned [`PointSample`] copy.
    pub fn to_owned_sample(&self) -> PointSample {
        PointSample {
            point_id: self.point_id,
            point_key: Arc::from(self.point_key),
            value: self.value.map(|v| v.to_owned_value()),
            value_type: self.value_type,
            source_quality: self.source_quality.to_owned(),
            freshness: self.freshness,
            source_time: self.source_time,
            source_time_status: self.source_time_status,
            time_quality: self.time_quality.map(|tq| tq.to_owned()),
            protocol_time: self.protocol_time,
            received_time: self.received_time,
            state_changed_at: self.state_changed_at,
            origin: self.origin.to_owned(),
            update_kind: self.update_kind,
            retained_backing: RetainedBacking::default(),
        }
    }
}

impl Serialize for BorrowedPointSample<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.validate_time().map_err(SerializeError::custom)?;
        let mut s = serializer.serialize_struct("PointSample", 15)?;
        s.serialize_field("pointId", &self.point_id)?;
        s.serialize_field("pointKey", self.point_key)?;
        s.serialize_field("value", &BorrowedSampleValue(self.value))?;
        s.serialize_field("valueType", &self.value_type)?;
        s.serialize_field("sourceQuality", &self.source_quality)?;
        s.serialize_field("freshness", &self.freshness)?;
        s.serialize_field("sourceTime", &self.source_time)?;
        s.serialize_field("sourceTimeStatus", &self.source_time_status)?;
        s.serialize_field("timeQuality", &self.time_quality)?;
        s.serialize_field("protocolTime", &self.protocol_time)?;
        s.serialize_field("receivedTime", &self.received_time)?;
        s.serialize_field("stateChangedAt", &self.state_changed_at)?;
        s.serialize_field("dataTime", &self.data_time())?;
        s.serialize_field("origin", &self.origin)?;
        s.serialize_field("updateKind", &self.update_kind)?;
        s.end()
    }
}

/// Borrowed sample value serializer matching [`ng_gateway_models::sample::SampleValue`] byte-for-byte.
struct BorrowedSampleValue<'a>(Option<BorrowedValue<'a>>);

enum BorrowedFloatBits {
    Float32(u32),
    Float64(u64),
}

impl Display for BorrowedFloatBits {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        match self {
            Self::Float32(bits) => write!(f, "{bits:08x}"),
            Self::Float64(bits) => write!(f, "{bits:016x}"),
        }
    }
}

impl Serialize for BorrowedFloatBits {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

struct HexSlice<'a>(&'a [u8]);

impl Display for HexSlice<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        let (words, remainder) = self.0.as_chunks::<8>();
        for bytes in words {
            let word = u64::from_be_bytes(*bytes);
            let zeroes = "0000000000000000";
            if word == 0 {
                f.write_str(zeroes)?;
            } else {
                let padding = (word.leading_zeros() / 4) as usize;
                if padding != 0 {
                    f.write_str(&zeroes[..padding])?;
                }
                write!(f, "{word:x}")?;
            }
        }
        for byte in remainder {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl Serialize for BorrowedSampleValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Some(value) = self.0 else {
            return serializer.serialize_none();
        };
        match value {
            BorrowedValue::Boolean(v) => serializer.serialize_bool(v),
            BorrowedValue::Int8(v) => serializer.serialize_i8(v),
            BorrowedValue::UInt8(v) => serializer.serialize_u8(v),
            BorrowedValue::Int16(v) => serializer.serialize_i16(v),
            BorrowedValue::UInt16(v) => serializer.serialize_u16(v),
            BorrowedValue::Int32(v) => serializer.serialize_i32(v),
            BorrowedValue::UInt32(v) => serializer.serialize_u32(v),
            BorrowedValue::Int64(v) => serializer.collect_str(&v),
            BorrowedValue::UInt64(v) => serializer.collect_str(&v),
            BorrowedValue::Int128(v) => serializer.collect_str(&v),
            BorrowedValue::Timestamp(v) => serializer.collect_str(&v),
            BorrowedValue::Float32(v) => {
                if v.is_finite() {
                    serializer.serialize_f32(v)
                } else {
                    let mut encoded = serializer.serialize_struct("Ieee754SampleValue", 1)?;
                    encoded
                        .serialize_field("ieee754Bits", &BorrowedFloatBits::Float32(v.to_bits()))?;
                    encoded.end()
                }
            }
            BorrowedValue::Float64(v) => {
                if v.is_finite() {
                    serializer.serialize_f64(v)
                } else {
                    let mut encoded = serializer.serialize_struct("Ieee754SampleValue", 1)?;
                    encoded
                        .serialize_field("ieee754Bits", &BorrowedFloatBits::Float64(v.to_bits()))?;
                    encoded.end()
                }
            }
            BorrowedValue::String(v) => serializer.serialize_str(v),
            BorrowedValue::Binary(v) => serializer.collect_str(&HexSlice(v)),
        }
    }
}
