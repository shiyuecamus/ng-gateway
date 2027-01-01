//! Pure-safe, fixed-stride, zero-materialization canonical binary framing for ABI v5 (D2).
//!
//! Layout (`NGB3` v3):
//! - Fixed header (`6` bytes prefix + `20` or `56` bytes variant header)
//! - Fixed-stride `SampleRecord` table (`80` bytes per sample) enabling O(1) random access
//! - Fixed-stride `EvidenceRecord` table (`96` bytes per cold evidence record)
//! - Shared contiguous UTF-8 / binary / metadata blob section addressed by `(offset, len)`
//!
//! On the plugin side, `validate_slice()` verifies every section bound, enum tag, timestamp,
//! clock invariant, and UTF-8 slice in one linear pass with **zero heap allocations**. The
//! plugin then copies the frame bytes **once** into a single `ByteBudget`-leased `Box<[u8]>`
//! and serves borrowed [`DeliveryView`] / [`BorrowedPointSample`] slices directly from it.

use crate::{
    delivery_view::{
        BorrowedAttributes, BorrowedDeviceLifecycle, BorrowedMetadata, BorrowedPointSample,
        BorrowedRawQuality, BorrowedSampleOrigin, BorrowedSourceQuality, BorrowedTelemetry,
        BorrowedTimeQuality, BorrowedValue, DeliveryView, SampleSliceView, SampleSource,
    },
    northward::{
        model::{AlarmData, ClientRpcResponse, WritePointResponse},
        NorthwardData,
    },
};
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    key::SnapshotScope,
    sample::{
        time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus},
        Freshness, QualityValidity, SampleUpdateKind,
    },
    snapshot::SlotStateFlags,
    value::data_type::DataType,
};
use serde::{de::IgnoredAny, Serialize};
use std::{
    error::Error as StdError,
    fmt::{Display, Formatter, Result as FmtResult},
    io::{Error as IoError, Result as StdResult, Write},
    str,
};

const MAGIC: [u8; 4] = *b"NGB3";
const VERSION: u8 = 3;

const TAG_DEVICE_CONNECTED: u8 = 1;
const TAG_DEVICE_DISCONNECTED: u8 = 2;
const TAG_TELEMETRY: u8 = 3;
const TAG_ATTRIBUTES: u8 = 4;
const TAG_ALARM: u8 = 5;
const TAG_RPC_RESPONSE: u8 = 6;
const TAG_WRITE_POINT_RESPONSE: u8 = 7;

const PREFIX_LEN: usize = 6;
const LIFECYCLE_HEADER_LEN: usize = PREFIX_LEN + 20;
const DATA_HEADER_LEN: usize = PREFIX_LEN + 56;
const JSON_HEADER_LEN: usize = PREFIX_LEN + 4;

/// Fixed byte stride of one encoded sample record.
pub const SAMPLE_RECORD_STRIDE: usize = 80;
/// Fixed byte stride of one encoded cold evidence record.
pub const EVIDENCE_RECORD_STRIDE: usize = 96;

const SAMPLE_HAS_VALUE: u8 = 1 << 0;
const SAMPLE_HAS_VALUE_TYPE: u8 = 1 << 1;
const SAMPLE_HAS_SOURCE_TIME: u8 = 1 << 2;
const SAMPLE_HAS_RECEIVED_TIME: u8 = 1 << 3;
const SAMPLE_HAS_EVIDENCE: u8 = 1 << 4;
const SAMPLE_MASK_ALL: u8 = SAMPLE_HAS_VALUE
    | SAMPLE_HAS_VALUE_TYPE
    | SAMPLE_HAS_SOURCE_TIME
    | SAMPLE_HAS_RECEIVED_TIME
    | SAMPLE_HAS_EVIDENCE;

const EV_HAS_SOURCE_RAW: u8 = 1 << 0;
const EV_HAS_TIME_QUALITY: u8 = 1 << 1;
const EV_HAS_PROTOCOL_TIME: u8 = 1 << 2;
const EV_HAS_ORIGIN: u8 = 1 << 3;
const EV_MASK_ALL: u8 =
    EV_HAS_SOURCE_RAW | EV_HAS_TIME_QUALITY | EV_HAS_PROTOCOL_TIME | EV_HAS_ORIGIN;

const ORIGIN_HAS_SOURCE_ID: u8 = 1 << 0;
const ORIGIN_HAS_CONFIG_EPOCH: u8 = 1 << 1;
const ORIGIN_HAS_SESSION_EPOCH: u8 = 1 << 2;
const ORIGIN_HAS_SOURCE_EPOCH: u8 = 1 << 3;
const ORIGIN_MASK_ALL: u8 = ORIGIN_HAS_SOURCE_ID
    | ORIGIN_HAS_CONFIG_EPOCH
    | ORIGIN_HAS_SESSION_EPOCH
    | ORIGIN_HAS_SOURCE_EPOCH;

const TAG_ABSENT: u8 = 0xFF;

/// Failure returned while encoding, validating, or reading an ABI v5 binary delivery frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BinaryFrameError {
    /// Output exceeded the caller's configured byte ceiling.
    LimitExceeded,
    /// Input ended prematurely or had trailing unread bytes.
    Truncated,
    /// Input magic, version, tag, offset, UTF-8, timestamp, or enum discriminant is invalid.
    InvalidFormat(&'static str),
    /// Nested JSON metadata or control receipt failed serialization or parsing.
    NestedJson(String),
}

impl StdError for BinaryFrameError {}

impl Display for BinaryFrameError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        match self {
            Self::LimitExceeded => write!(formatter, "binary delivery frame exceeded byte limit"),
            Self::Truncated => write!(formatter, "binary delivery frame is truncated or malformed"),
            Self::InvalidFormat(detail) => {
                write!(formatter, "invalid binary delivery frame: {detail}")
            }
            Self::NestedJson(detail) => {
                write!(
                    formatter,
                    "invalid nested payload in binary delivery frame: {detail}"
                )
            }
        }
    }
}

/// Top-level payload kind carried by an `NGB3` v3 binary frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    /// Device connected lifecycle frame (zero-materialization borrowed view).
    DeviceConnected,
    /// Device disconnected lifecycle frame (zero-materialization borrowed view).
    DeviceDisconnected,
    /// Telemetry frame (zero-materialization borrowed view).
    Telemetry,
    /// Attributes frame (zero-materialization borrowed view).
    Attributes,
    /// Alarm frame (JSON-encoded rare path).
    Alarm,
    /// Client RPC response frame (JSON-encoded reply lane).
    RpcResponse,
    /// Write-point response frame (JSON-encoded reply lane).
    WritePointResponse,
}

impl FrameKind {
    /// Returns `true` when this frame is served directly via zero-materialization [`ValidatedBinaryFrame`].
    pub const fn is_borrowed_hot_path(self) -> bool {
        matches!(
            self,
            Self::DeviceConnected | Self::DeviceDisconnected | Self::Telemetry | Self::Attributes
        )
    }
}

/// Inspect the frame header in O(1) without allocating to classify hot-path vs control-reply frames.
pub fn peek_kind(input: &[u8]) -> Result<FrameKind, BinaryFrameError> {
    if input.len() < PREFIX_LEN {
        return Err(BinaryFrameError::Truncated);
    }
    if input[0..4] != MAGIC {
        return Err(BinaryFrameError::InvalidFormat("magic mismatch"));
    }
    if input[4] != VERSION {
        return Err(BinaryFrameError::InvalidFormat(
            "unsupported binary version",
        ));
    }
    match input[5] {
        TAG_DEVICE_CONNECTED => Ok(FrameKind::DeviceConnected),
        TAG_DEVICE_DISCONNECTED => Ok(FrameKind::DeviceDisconnected),
        TAG_TELEMETRY => Ok(FrameKind::Telemetry),
        TAG_ATTRIBUTES => Ok(FrameKind::Attributes),
        TAG_ALARM => Ok(FrameKind::Alarm),
        TAG_RPC_RESPONSE => Ok(FrameKind::RpcResponse),
        TAG_WRITE_POINT_RESPONSE => Ok(FrameKind::WritePointResponse),
        _ => Err(BinaryFrameError::InvalidFormat(
            "unknown northward data tag",
        )),
    }
}

/// Pre-validated section layout returned by [`validate_slice`] so [`ValidatedBinaryFrame::from_validated`]
/// requires zero second-pass work after copying the raw frame bytes once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameLayout {
    kind: FrameKind,
    device_id: i32,
    timestamp: DateTime<Utc>,
    name_off: u32,
    name_len: u32,
    type_or_meta_off: u32,
    type_or_meta_len: u32,
    channel_len: u32,
    device_type_len: u32,
    client_or_total_count: usize,
    shared_count: usize,
    server_count: usize,
    evidence_count: usize,
    sample_table_offset: usize,
    evidence_table_offset: usize,
    blob_offset: usize,
    blob_len: usize,
}

/// Immutable, single-allocation validated ABI v5 delivery frame backing zero-copy [`DeliveryView`]s.
#[derive(Clone, Debug)]
pub struct ValidatedBinaryFrame {
    bytes: Box<[u8]>,
    layout: FrameLayout,
}

impl ValidatedBinaryFrame {
    /// Validate an owned frame buffer and construct a zero-materialization frame owner.
    pub fn parse(bytes: Box<[u8]>) -> Result<Self, BinaryFrameError> {
        let layout = validate_slice(&bytes)?;
        Ok(Self { bytes, layout })
    }

    /// Construct from a byte buffer that was already verified by [`validate_slice`].
    pub fn from_validated(bytes: Box<[u8]>, layout: FrameLayout) -> Self {
        Self { bytes, layout }
    }

    /// Underlying validated byte length.
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    /// Project a zero-allocation borrowed [`DeliveryView`] over this frame.
    pub fn view(&self) -> DeliveryView<'_> {
        let layout = self.layout;
        match layout.kind {
            FrameKind::DeviceConnected => DeliveryView::DeviceConnected(BorrowedDeviceLifecycle {
                device_id: layout.device_id,
                device_name: self.blob_str(layout.name_off, layout.name_len),
                device_type: self.blob_str(layout.type_or_meta_off, layout.type_or_meta_len),
            }),
            FrameKind::DeviceDisconnected => {
                DeliveryView::DeviceDisconnected(BorrowedDeviceLifecycle {
                    device_id: layout.device_id,
                    device_name: self.blob_str(layout.name_off, layout.name_len),
                    device_type: self.blob_str(layout.type_or_meta_off, layout.type_or_meta_len),
                })
            }
            FrameKind::Telemetry => DeliveryView::Telemetry(BorrowedTelemetry {
                device_id: layout.device_id,
                device_name: self.blob_str(layout.name_off, layout.name_len),
                timestamp: layout.timestamp,
                source: self.sample_source(),
                values: SampleSliceView::Frame {
                    frame: self,
                    start: 0,
                    len: layout.client_or_total_count,
                },
                metadata: if layout.type_or_meta_len == 0 {
                    BorrowedMetadata::Empty
                } else {
                    BorrowedMetadata::RawJson(
                        self.blob_str(layout.type_or_meta_off, layout.type_or_meta_len),
                    )
                },
            }),
            FrameKind::Attributes => {
                let client_len = layout.client_or_total_count;
                let shared_len = layout.shared_count;
                let server_len = layout.server_count;
                DeliveryView::Attributes(BorrowedAttributes {
                    device_id: layout.device_id,
                    device_name: self.blob_str(layout.name_off, layout.name_len),
                    timestamp: layout.timestamp,
                    source: self.sample_source(),
                    client_attributes: SampleSliceView::Frame {
                        frame: self,
                        start: 0,
                        len: client_len,
                    },
                    shared_attributes: SampleSliceView::Frame {
                        frame: self,
                        start: client_len,
                        len: shared_len,
                    },
                    server_attributes: SampleSliceView::Frame {
                        frame: self,
                        start: client_len + shared_len,
                        len: server_len,
                    },
                })
            }
            FrameKind::Alarm | FrameKind::RpcResponse | FrameKind::WritePointResponse => {
                // `validate_slice` rejects non-hot-path frames before `ValidatedBinaryFrame` creation.
                DeliveryView::DeviceDisconnected(BorrowedDeviceLifecycle {
                    device_id: 0,
                    device_name: "",
                    device_type: "",
                })
            }
        }
    }

    /// Read one borrowed sample at `index` in O(1) directly from the fixed-stride table.
    pub fn sample_at(&self, index: usize) -> Option<BorrowedPointSample<'_>> {
        let total =
            self.layout.client_or_total_count + self.layout.shared_count + self.layout.server_count;
        if index >= total {
            return None;
        }
        let offset = self
            .layout
            .sample_table_offset
            .checked_add(index.checked_mul(SAMPLE_RECORD_STRIDE)?)?;
        let rec = self.bytes.get(offset..offset + SAMPLE_RECORD_STRIDE)?;
        let point_id = read_i32_at(rec, 0)?;
        let key_off = read_u32_at(rec, 4)?;
        let key_len = read_u32_at(rec, 8)?;
        let flags_raw = read_u16_at(rec, 12)?;
        let mask = rec[14];
        let value_tag = rec[15];
        let value_type_tag = rec[16];
        let flags = unpack_flags_u16(flags_raw).ok()?;
        let state_changed_at = read_datetime_at(rec, 36).ok()?;

        let value = if mask & SAMPLE_HAS_VALUE != 0 {
            Some(self.decode_inline_value(value_tag, &rec[20..36])?)
        } else {
            None
        };
        let value_type = if mask & SAMPLE_HAS_VALUE_TYPE != 0 {
            data_type_from_u8(value_type_tag).ok()
        } else {
            None
        };
        let source_time = if mask & SAMPLE_HAS_SOURCE_TIME != 0 {
            read_datetime_at(rec, 48).ok()
        } else {
            None
        };
        let received_time = if mask & SAMPLE_HAS_RECEIVED_TIME != 0 {
            read_datetime_at(rec, 60).ok()
        } else {
            None
        };
        let evidence = if mask & SAMPLE_HAS_EVIDENCE != 0 {
            let ev_idx = read_u32_at(rec, 72)? as usize;
            self.read_evidence(ev_idx)?
        } else {
            BorrowedEvidence::default()
        };

        Some(BorrowedPointSample {
            point_id,
            point_key: self.blob_str(key_off, key_len),
            value,
            value_type,
            source_quality: BorrowedSourceQuality {
                validity: flags.validity(),
                raw: evidence.source_raw,
                test: flags.source_test(),
            },
            freshness: flags.freshness(),
            source_time,
            source_time_status: flags.time_status(),
            time_quality: evidence.time_quality,
            protocol_time: evidence.protocol_time,
            received_time,
            state_changed_at,
            origin: evidence.origin,
            update_kind: flags.update_kind(),
        })
    }

    fn sample_source(&self) -> Option<SampleSource<'_>> {
        let h = &self.layout;
        if h.channel_len == 0 && h.device_type_len == 0 {
            return None;
        }
        Some(SampleSource {
            channel_name: self.blob_str(h.name_len, h.channel_len),
            device_type: self.blob_str(h.name_len + h.channel_len, h.device_type_len),
        })
    }

    fn blob_slice(&self, off: u32, len: u32) -> &[u8] {
        let start = self.layout.blob_offset.saturating_add(off as usize);
        let end = start.saturating_add(len as usize);
        self.bytes.get(start..end).unwrap_or(&[])
    }

    fn blob_str(&self, off: u32, len: u32) -> &str {
        str::from_utf8(self.blob_slice(off, len)).unwrap_or("")
    }

    fn decode_inline_value(&self, tag: u8, raw: &[u8]) -> Option<BorrowedValue<'_>> {
        if raw.len() != 16 {
            return None;
        }
        Some(match tag {
            0 => BorrowedValue::Boolean(raw[0] != 0),
            1 => BorrowedValue::Int8(i8::from_le_bytes([raw[0]])),
            2 => BorrowedValue::UInt8(raw[0]),
            3 => BorrowedValue::Int16(i16::from_le_bytes([raw[0], raw[1]])),
            4 => BorrowedValue::UInt16(u16::from_le_bytes([raw[0], raw[1]])),
            5 => BorrowedValue::Int32(read_i32_at(raw, 0)?),
            6 => BorrowedValue::UInt32(read_u32_at(raw, 0)?),
            7 => BorrowedValue::Int64(read_i64_at(raw, 0)?),
            8 => BorrowedValue::UInt64(read_u64_at(raw, 0)?),
            9 => BorrowedValue::Float32(f32::from_bits(read_u32_at(raw, 0)?)),
            10 => BorrowedValue::Float64(f64::from_bits(read_u64_at(raw, 0)?)),
            11 => {
                let off = read_u32_at(raw, 0)?;
                let len = read_u32_at(raw, 4)?;
                BorrowedValue::String(self.blob_str(off, len))
            }
            12 => {
                let off = read_u32_at(raw, 0)?;
                let len = read_u32_at(raw, 4)?;
                BorrowedValue::Binary(self.blob_slice(off, len))
            }
            13 => BorrowedValue::Timestamp(read_i64_at(raw, 0)?),
            14 => {
                let mut arr = [0u8; 16];
                arr.copy_from_slice(raw);
                BorrowedValue::Int128(i128::from_le_bytes(arr))
            }
            _ => return None,
        })
    }

    fn read_evidence(&self, index: usize) -> Option<BorrowedEvidence<'_>> {
        if index >= self.layout.evidence_count {
            return None;
        }
        let offset = self
            .layout
            .evidence_table_offset
            .checked_add(index.checked_mul(EVIDENCE_RECORD_STRIDE)?)?;
        let rec = self.bytes.get(offset..offset + EVIDENCE_RECORD_STRIDE)?;
        let ev_mask = rec[0];
        let origin_mask = rec[1];
        let source_raw = if ev_mask & EV_HAS_SOURCE_RAW != 0 {
            let bit_len = read_u16_at(rec, 2)?;
            let proto_off = read_u32_at(rec, 4)?;
            let proto_len = read_u32_at(rec, 8)?;
            let bytes_off = read_u32_at(rec, 12)?;
            let bytes_len = read_u32_at(rec, 16)?;
            Some(BorrowedRawQuality {
                protocol: self.blob_str(proto_off, proto_len),
                bytes: self.blob_slice(bytes_off, bytes_len),
                bit_len,
            })
        } else {
            None
        };
        let time_quality = if ev_mask & EV_HAS_TIME_QUALITY != 0 {
            let validity = validity_from_u8(rec[20]).ok()?;
            let clock_failure = opt_bool_from_u8(rec[21]).ok()?;
            let clock_not_synchronized = opt_bool_from_u8(rec[22]).ok()?;
            let leap_seconds_known = opt_bool_from_u8(rec[23]).ok()?;
            let summer_time = opt_bool_from_u8(rec[24]).ok()?;
            let substituted = opt_bool_from_u8(rec[25]).ok()?;
            let accuracy = if rec[26] != 0 { Some(rec[27]) } else { None };
            let raw = if rec[28] != 0 {
                let bit_len = read_u16_at(rec, 30)?;
                let proto_off = read_u32_at(rec, 32)?;
                let proto_len = read_u32_at(rec, 36)?;
                let bytes_off = read_u32_at(rec, 40)?;
                let bytes_len = read_u32_at(rec, 44)?;
                Some(BorrowedRawQuality {
                    protocol: self.blob_str(proto_off, proto_len),
                    bytes: self.blob_slice(bytes_off, bytes_len),
                    bit_len,
                })
            } else {
                None
            };
            Some(BorrowedTimeQuality {
                validity,
                clock_failure,
                clock_not_synchronized,
                leap_seconds_known,
                summer_time,
                substituted,
                accuracy,
                raw,
            })
        } else {
            None
        };
        let protocol_time = if ev_mask & EV_HAS_PROTOCOL_TIME != 0 {
            let kind = ProtocolTimeKind::try_from(rec[29]).ok()?;
            let time = read_datetime_at(rec, 48).ok()?;
            Some(ProtocolTimestamp { kind, time })
        } else {
            None
        };
        let origin = if ev_mask & EV_HAS_ORIGIN != 0 {
            let source_id = if origin_mask & ORIGIN_HAS_SOURCE_ID != 0 {
                Some(self.blob_str(read_u32_at(rec, 60)?, read_u32_at(rec, 64)?))
            } else {
                None
            };
            let config_epoch = if origin_mask & ORIGIN_HAS_CONFIG_EPOCH != 0 {
                Some(ConfigEpoch::from_raw(read_u64_at(rec, 68)?)?)
            } else {
                None
            };
            let session_epoch = if origin_mask & ORIGIN_HAS_SESSION_EPOCH != 0 {
                Some(SessionEpoch::from_raw(read_u64_at(rec, 76)?)?)
            } else {
                None
            };
            let source_epoch = if origin_mask & ORIGIN_HAS_SOURCE_EPOCH != 0 {
                Some(read_u64_at(rec, 84)?)
            } else {
                None
            };
            BorrowedSampleOrigin {
                source_id,
                config_epoch,
                session_epoch,
                source_epoch,
            }
        } else {
            BorrowedSampleOrigin::default()
        };
        Some(BorrowedEvidence {
            source_raw,
            time_quality,
            protocol_time,
            origin,
        })
    }
}

#[derive(Default)]
struct BorrowedEvidence<'a> {
    source_raw: Option<BorrowedRawQuality<'a>>,
    time_quality: Option<BorrowedTimeQuality<'a>>,
    protocol_time: Option<ProtocolTimestamp>,
    origin: BorrowedSampleOrigin<'a>,
}

/// Validate a hot-path `NGB3` v3 binary frame in-place with **zero heap allocations**.
pub fn validate_slice(input: &[u8]) -> Result<FrameLayout, BinaryFrameError> {
    let kind = peek_kind(input)?;
    match kind {
        FrameKind::DeviceConnected | FrameKind::DeviceDisconnected => {
            if input.len() < LIFECYCLE_HEADER_LEN {
                return Err(BinaryFrameError::Truncated);
            }
            let device_id = read_i32_at(input, 6).ok_or(BinaryFrameError::Truncated)?;
            let name_off = read_u32_at(input, 10).ok_or(BinaryFrameError::Truncated)?;
            let name_len = read_u32_at(input, 14).ok_or(BinaryFrameError::Truncated)?;
            let type_off = read_u32_at(input, 18).ok_or(BinaryFrameError::Truncated)?;
            let type_len = read_u32_at(input, 22).ok_or(BinaryFrameError::Truncated)?;
            let blob = &input[LIFECYCLE_HEADER_LEN..];
            validate_utf8_span(blob, name_off, name_len)?;
            validate_utf8_span(blob, type_off, type_len)?;
            Ok(FrameLayout {
                kind,
                device_id,
                timestamp: DateTime::<Utc>::UNIX_EPOCH,
                name_off,
                name_len,
                type_or_meta_off: type_off,
                type_or_meta_len: type_len,
                channel_len: 0,
                device_type_len: 0,
                client_or_total_count: 0,
                shared_count: 0,
                server_count: 0,
                evidence_count: 0,
                sample_table_offset: LIFECYCLE_HEADER_LEN,
                evidence_table_offset: LIFECYCLE_HEADER_LEN,
                blob_offset: LIFECYCLE_HEADER_LEN,
                blob_len: blob.len(),
            })
        }
        FrameKind::Telemetry => {
            if input.len() < DATA_HEADER_LEN {
                return Err(BinaryFrameError::Truncated);
            }
            let device_id = read_i32_at(input, 6).ok_or(BinaryFrameError::Truncated)?;
            let timestamp = read_datetime_at(input, 10)?;
            let name_off = read_u32_at(input, 22).ok_or(BinaryFrameError::Truncated)?;
            let name_len = read_u32_at(input, 26).ok_or(BinaryFrameError::Truncated)?;
            let sample_count = read_u32_at(input, 30).ok_or(BinaryFrameError::Truncated)? as usize;
            let evidence_count =
                read_u32_at(input, 34).ok_or(BinaryFrameError::Truncated)? as usize;
            let meta_off = read_u32_at(input, 38).ok_or(BinaryFrameError::Truncated)?;
            let meta_len = read_u32_at(input, 42).ok_or(BinaryFrameError::Truncated)?;
            let blob_len = read_u32_at(input, 46).ok_or(BinaryFrameError::Truncated)? as usize;
            let reserved = read_u32_at(input, 50).ok_or(BinaryFrameError::Truncated)?;
            if reserved != 0 {
                return Err(BinaryFrameError::InvalidFormat(
                    "reserved header bytes non-zero",
                ));
            }
            let layout = validate_sections(
                input,
                FrameLayout {
                    kind,
                    device_id,
                    timestamp,
                    name_off,
                    name_len,
                    type_or_meta_off: meta_off,
                    type_or_meta_len: meta_len,
                    client_or_total_count: sample_count,
                    shared_count: 0,
                    server_count: 0,
                    evidence_count,
                    channel_len: read_u32_at(input, 54).ok_or(BinaryFrameError::Truncated)?,
                    device_type_len: read_u32_at(input, 58).ok_or(BinaryFrameError::Truncated)?,
                    sample_table_offset: DATA_HEADER_LEN,
                    evidence_table_offset: 0,
                    blob_offset: 0,
                    blob_len,
                },
            )?;
            if meta_len > 0 {
                let blob = &input[layout.blob_offset..layout.blob_offset + layout.blob_len];
                let meta = validate_utf8_span(blob, meta_off, meta_len)?;
                if !meta.trim_start().starts_with('{') {
                    return Err(BinaryFrameError::InvalidFormat(
                        "telemetry metadata must be a JSON object",
                    ));
                }
                let _: IgnoredAny = serde_json::from_str(meta)
                    .map_err(|error| BinaryFrameError::NestedJson(error.to_string()))?;
            }
            Ok(layout)
        }
        FrameKind::Attributes => {
            if input.len() < DATA_HEADER_LEN {
                return Err(BinaryFrameError::Truncated);
            }
            let device_id = read_i32_at(input, 6).ok_or(BinaryFrameError::Truncated)?;
            let timestamp = read_datetime_at(input, 10)?;
            let name_off = read_u32_at(input, 22).ok_or(BinaryFrameError::Truncated)?;
            let name_len = read_u32_at(input, 26).ok_or(BinaryFrameError::Truncated)?;
            let client_count = read_u32_at(input, 30).ok_or(BinaryFrameError::Truncated)? as usize;
            let shared_count = read_u32_at(input, 34).ok_or(BinaryFrameError::Truncated)? as usize;
            let server_count = read_u32_at(input, 38).ok_or(BinaryFrameError::Truncated)? as usize;
            let evidence_count =
                read_u32_at(input, 42).ok_or(BinaryFrameError::Truncated)? as usize;
            let blob_len = read_u32_at(input, 46).ok_or(BinaryFrameError::Truncated)? as usize;
            let reserved = read_u32_at(input, 50).ok_or(BinaryFrameError::Truncated)?;
            if reserved != 0 {
                return Err(BinaryFrameError::InvalidFormat(
                    "reserved header bytes non-zero",
                ));
            }
            validate_sections(
                input,
                FrameLayout {
                    kind,
                    device_id,
                    timestamp,
                    name_off,
                    name_len,
                    type_or_meta_off: 0,
                    type_or_meta_len: 0,
                    client_or_total_count: client_count,
                    shared_count,
                    server_count,
                    evidence_count,
                    channel_len: read_u32_at(input, 54).ok_or(BinaryFrameError::Truncated)?,
                    device_type_len: read_u32_at(input, 58).ok_or(BinaryFrameError::Truncated)?,
                    sample_table_offset: DATA_HEADER_LEN,
                    evidence_table_offset: 0,
                    blob_offset: 0,
                    blob_len,
                },
            )
        }
        FrameKind::Alarm | FrameKind::RpcResponse | FrameKind::WritePointResponse => Err(
            BinaryFrameError::InvalidFormat("control/alarm frame requires owned decode"),
        ),
    }
}

fn validate_sections(
    input: &[u8],
    mut layout: FrameLayout,
) -> Result<FrameLayout, BinaryFrameError> {
    let total_samples = layout
        .client_or_total_count
        .checked_add(layout.shared_count)
        .and_then(|n| n.checked_add(layout.server_count))
        .ok_or(BinaryFrameError::InvalidFormat("sample count overflow"))?;
    let sample_bytes = total_samples
        .checked_mul(SAMPLE_RECORD_STRIDE)
        .ok_or(BinaryFrameError::InvalidFormat("sample table overflow"))?;
    let evidence_bytes = layout
        .evidence_count
        .checked_mul(EVIDENCE_RECORD_STRIDE)
        .ok_or(BinaryFrameError::InvalidFormat("evidence table overflow"))?;
    let evidence_table_offset = layout
        .sample_table_offset
        .checked_add(sample_bytes)
        .ok_or(BinaryFrameError::InvalidFormat("section offset overflow"))?;
    let blob_offset = evidence_table_offset
        .checked_add(evidence_bytes)
        .ok_or(BinaryFrameError::InvalidFormat("blob offset overflow"))?;
    let total_len = blob_offset
        .checked_add(layout.blob_len)
        .ok_or(BinaryFrameError::InvalidFormat("frame length overflow"))?;
    if total_len != input.len() {
        return Err(if total_len > input.len() {
            BinaryFrameError::Truncated
        } else {
            BinaryFrameError::InvalidFormat("trailing bytes after frame")
        });
    }
    layout.evidence_table_offset = evidence_table_offset;
    layout.blob_offset = blob_offset;

    let blob = &input[blob_offset..blob_offset + layout.blob_len];
    if layout.name_off != 0 {
        return Err(BinaryFrameError::InvalidFormat(
            "noncanonical device identity offset",
        ));
    }
    validate_utf8_span(blob, layout.name_off, layout.name_len)?;
    let device_type_offset = layout
        .name_len
        .checked_add(layout.channel_len)
        .ok_or(BinaryFrameError::Truncated)?;
    validate_utf8_span(blob, layout.name_len, layout.channel_len)?;
    validate_utf8_span(blob, device_type_offset, layout.device_type_len)?;

    // Validate every cold evidence record once.
    for ev_idx in 0..layout.evidence_count {
        let base = evidence_table_offset + ev_idx * EVIDENCE_RECORD_STRIDE;
        let rec = &input[base..base + EVIDENCE_RECORD_STRIDE];
        validate_evidence_record(rec, blob)?;
    }

    // Validate every fixed-stride sample record once.
    for idx in 0..total_samples {
        let base = layout.sample_table_offset + idx * SAMPLE_RECORD_STRIDE;
        let rec = &input[base..base + SAMPLE_RECORD_STRIDE];
        validate_sample_record(rec, layout.evidence_count, blob)?;
    }
    Ok(layout)
}

fn validate_evidence_record(rec: &[u8], blob: &[u8]) -> Result<(), BinaryFrameError> {
    let ev_mask = rec[0];
    let origin_mask = rec[1];
    if ev_mask & !EV_MASK_ALL != 0 || origin_mask & !ORIGIN_MASK_ALL != 0 {
        return Err(BinaryFrameError::InvalidFormat(
            "reserved evidence mask bits set",
        ));
    }
    if rec[92..96] != [0; 4] {
        return Err(BinaryFrameError::InvalidFormat(
            "reserved evidence bytes non-zero",
        ));
    }
    if ev_mask & EV_HAS_SOURCE_RAW != 0 {
        validate_utf8_span(
            blob,
            read_u32_at(rec, 4).ok_or(BinaryFrameError::Truncated)?,
            read_u32_at(rec, 8).ok_or(BinaryFrameError::Truncated)?,
        )?;
        validate_byte_span(
            blob,
            read_u32_at(rec, 12).ok_or(BinaryFrameError::Truncated)?,
            read_u32_at(rec, 16).ok_or(BinaryFrameError::Truncated)?,
        )?;
    }
    if ev_mask & EV_HAS_TIME_QUALITY != 0 {
        validity_from_u8(rec[20])?;
        opt_bool_from_u8(rec[21])?;
        opt_bool_from_u8(rec[22])?;
        opt_bool_from_u8(rec[23])?;
        opt_bool_from_u8(rec[24])?;
        opt_bool_from_u8(rec[25])?;
        if rec[26] > 1 || rec[28] > 1 {
            return Err(BinaryFrameError::InvalidFormat(
                "invalid time quality boolean flag",
            ));
        }
        if rec[28] == 1 {
            validate_utf8_span(
                blob,
                read_u32_at(rec, 32).ok_or(BinaryFrameError::Truncated)?,
                read_u32_at(rec, 36).ok_or(BinaryFrameError::Truncated)?,
            )?;
            validate_byte_span(
                blob,
                read_u32_at(rec, 40).ok_or(BinaryFrameError::Truncated)?,
                read_u32_at(rec, 44).ok_or(BinaryFrameError::Truncated)?,
            )?;
        }
    }
    if ev_mask & EV_HAS_PROTOCOL_TIME != 0 {
        ProtocolTimeKind::try_from(rec[29])
            .map_err(|_| BinaryFrameError::InvalidFormat("unknown protocol time kind"))?;
        read_datetime_at(rec, 48)?;
    }
    if ev_mask & EV_HAS_ORIGIN != 0 && origin_mask & ORIGIN_HAS_SOURCE_ID != 0 {
        validate_utf8_span(
            blob,
            read_u32_at(rec, 60).ok_or(BinaryFrameError::Truncated)?,
            read_u32_at(rec, 64).ok_or(BinaryFrameError::Truncated)?,
        )?;
    }
    Ok(())
}

fn validate_sample_record(
    rec: &[u8],
    evidence_count: usize,
    blob: &[u8],
) -> Result<(), BinaryFrameError> {
    let key_off = read_u32_at(rec, 4).ok_or(BinaryFrameError::Truncated)?;
    let key_len = read_u32_at(rec, 8).ok_or(BinaryFrameError::Truncated)?;
    validate_utf8_span(blob, key_off, key_len)?;

    let flags = unpack_flags_u16(read_u16_at(rec, 12).ok_or(BinaryFrameError::Truncated)?)?;
    let mask = rec[14];
    if mask & !SAMPLE_MASK_ALL != 0 {
        return Err(BinaryFrameError::InvalidFormat(
            "reserved sample presence bits set",
        ));
    }
    if rec[17..20] != [0; 3] || rec[76..80] != [0; 4] {
        return Err(BinaryFrameError::InvalidFormat(
            "reserved sample bytes non-zero",
        ));
    }
    let value_tag = rec[15];
    let value_type_tag = rec[16];
    let has_value = mask & SAMPLE_HAS_VALUE != 0;
    let has_value_type = mask & SAMPLE_HAS_VALUE_TYPE != 0;
    let parsed_value_dt = if has_value {
        let dt = data_type_from_u8(value_tag)?;
        match value_tag {
            0 if rec[20] > 1 => {
                return Err(BinaryFrameError::InvalidFormat("invalid bool value"));
            }
            11 => {
                let off = read_u32_at(rec, 20).ok_or(BinaryFrameError::Truncated)?;
                let len = read_u32_at(rec, 24).ok_or(BinaryFrameError::Truncated)?;
                validate_utf8_span(blob, off, len)?;
            }
            12 => {
                let off = read_u32_at(rec, 20).ok_or(BinaryFrameError::Truncated)?;
                let len = read_u32_at(rec, 24).ok_or(BinaryFrameError::Truncated)?;
                validate_byte_span(blob, off, len)?;
            }
            _ => {}
        }
        Some(dt)
    } else {
        if value_tag != TAG_ABSENT {
            return Err(BinaryFrameError::InvalidFormat("unexpected value tag"));
        }
        None
    };
    let parsed_declared_dt = if has_value_type {
        Some(data_type_from_u8(value_type_tag)?)
    } else {
        if value_type_tag != TAG_ABSENT {
            return Err(BinaryFrameError::InvalidFormat("unexpected value_type tag"));
        }
        None
    };
    if let (Some(actual), Some(declared)) = (parsed_value_dt, parsed_declared_dt) {
        if actual != declared {
            return Err(BinaryFrameError::InvalidFormat(
                "sample value and value_type disagree",
            ));
        }
    }

    read_datetime_at(rec, 36)?;
    let has_source_time = mask & SAMPLE_HAS_SOURCE_TIME != 0;
    if has_source_time {
        read_datetime_at(rec, 48)?;
    }
    let has_received_time = mask & SAMPLE_HAS_RECEIVED_TIME != 0;
    if has_received_time {
        read_datetime_at(rec, 60)?;
    }
    if mask & SAMPLE_HAS_EVIDENCE != 0 {
        let ev_idx = read_u32_at(rec, 72).ok_or(BinaryFrameError::Truncated)? as usize;
        if ev_idx >= evidence_count {
            return Err(BinaryFrameError::InvalidFormat(
                "sample evidence index out of bounds",
            ));
        }
    } else if read_u32_at(rec, 72) != Some(u32::MAX) {
        return Err(BinaryFrameError::InvalidFormat(
            "absent evidence must use sentinel index",
        ));
    }

    // Enforce the exact PointSample::validate_time clock invariants at admission.
    if (flags.time_status() == SourceTimeStatus::Provided) != has_source_time {
        return Err(BinaryFrameError::InvalidFormat(
            "source timestamp and availability disagree",
        ));
    }
    if flags.update_kind() == SampleUpdateKind::Observation && !has_received_time {
        return Err(BinaryFrameError::InvalidFormat(
            "source observation requires reception time",
        ));
    }
    if !has_received_time && (has_value || flags.freshness() == Freshness::Current) {
        return Err(BinaryFrameError::InvalidFormat(
            "initialized or current point requires reception time",
        ));
    }
    if (flags.time_status() == SourceTimeStatus::NotObserved) != !has_received_time {
        return Err(BinaryFrameError::InvalidFormat(
            "source observation and time availability disagree",
        ));
    }
    Ok(())
}

/// Decode one control-reply or alarm `NGB3` v3 binary frame (`Alarm`/`RpcResponse`/`WritePointResponse`).
pub fn decode_control_or_alarm(input: &[u8]) -> Result<NorthwardData, BinaryFrameError> {
    let kind = peek_kind(input)?;
    let slice = control_body(input)?;
    match kind {
        FrameKind::Alarm => serde_json::from_slice::<AlarmData>(slice)
            .map(NorthwardData::Alarm)
            .map_err(|error| BinaryFrameError::NestedJson(error.to_string())),
        FrameKind::RpcResponse => serde_json::from_slice::<ClientRpcResponse>(slice)
            .map(NorthwardData::RpcResponse)
            .map_err(|error| BinaryFrameError::NestedJson(error.to_string())),
        FrameKind::WritePointResponse => serde_json::from_slice::<WritePointResponse>(slice)
            .map(NorthwardData::WritePointResponse)
            .map_err(|error| BinaryFrameError::NestedJson(error.to_string())),
        _ => Err(BinaryFrameError::InvalidFormat(
            "expected control or alarm frame",
        )),
    }
}

/// Borrow exactly the nested JSON body for pre-decode storage admission.
pub fn control_body(input: &[u8]) -> Result<&[u8], BinaryFrameError> {
    if peek_kind(input)?.is_borrowed_hot_path() {
        return Err(BinaryFrameError::InvalidFormat(
            "expected control or alarm frame",
        ));
    }
    if input.len() < JSON_HEADER_LEN {
        return Err(BinaryFrameError::Truncated);
    }
    let json_len = read_u32_at(input, 6).ok_or(BinaryFrameError::Truncated)? as usize;
    let end = JSON_HEADER_LEN
        .checked_add(json_len)
        .ok_or(BinaryFrameError::Truncated)?;
    if end != input.len() {
        return Err(if end > input.len() {
            BinaryFrameError::Truncated
        } else {
            BinaryFrameError::InvalidFormat("trailing bytes after control frame")
        });
    }
    Ok(&input[JSON_HEADER_LEN..end])
}

/// Decode any `NGB3` v3 binary frame into owned [`NorthwardData`] (tests/diagnostics only).
pub fn decode_owned(input: &[u8]) -> Result<NorthwardData, BinaryFrameError> {
    let kind = peek_kind(input)?;
    if kind.is_borrowed_hot_path() {
        let frame = ValidatedBinaryFrame::parse(input.to_vec().into_boxed_slice())?;
        frame
            .view()
            .to_owned_data()
            .ok_or(BinaryFrameError::InvalidFormat("non-cloneable frame"))
    } else {
        decode_control_or_alarm(input)
    }
}

/// The immutable source precedes the sample blob. Both lengths count
/// UTF-8 bytes and are covered by the same frame limit as the samples.
fn source_len(name: &str, source: Option<SampleSource<'_>>) -> Result<usize, BinaryFrameError> {
    let Some(source) = source else {
        return Ok(name.len());
    };
    name.len()
        .checked_add(source.channel_name.len())
        .and_then(|n| n.checked_add(source.device_type.len()))
        .ok_or(BinaryFrameError::LimitExceeded)
}
fn write_source(
    head: &mut [u8],
    blob: &mut [u8],
    name: &str,
    source: Option<SampleSource<'_>>,
) -> Result<usize, BinaryFrameError> {
    let (channel, device_type) = source.map_or(("", ""), |s| (s.channel_name, s.device_type));
    write_u32_at(
        head,
        54,
        u32::try_from(channel.len()).map_err(|_| BinaryFrameError::LimitExceeded)?,
    );
    write_u32_at(
        head,
        58,
        u32::try_from(device_type.len()).map_err(|_| BinaryFrameError::LimitExceeded)?,
    );
    let mut cursor = 0;
    for text in [name, channel, device_type] {
        let end = cursor + text.len();
        blob[cursor..end].copy_from_slice(text.as_bytes());
        cursor = end;
    }
    Ok(cursor)
}

/// Measure exact encoded `NGB3` v3 binary frame byte length without allocating an output vector.
pub fn encoded_len(view: DeliveryView<'_>, limit: usize) -> Result<usize, BinaryFrameError> {
    let total = match view {
        DeliveryView::DeviceConnected(d) | DeliveryView::DeviceDisconnected(d) => {
            LIFECYCLE_HEADER_LEN
                .checked_add(d.device_name.len())
                .and_then(|n| n.checked_add(d.device_type.len()))
                .ok_or(BinaryFrameError::LimitExceeded)?
        }
        DeliveryView::Telemetry(t) => {
            let mut blob_len = source_len(t.device_name, t.source)?;
            let mut evidence_count = 0usize;
            for sample in t.values.iter() {
                add_sample_blob_sizes(&sample, &mut blob_len, &mut evidence_count, limit)?;
            }
            if !t.metadata.is_empty() {
                let meta_len = measure_metadata_len(t.metadata, limit.saturating_sub(blob_len))?;
                blob_len = blob_len
                    .checked_add(meta_len)
                    .ok_or(BinaryFrameError::LimitExceeded)?;
            }
            compute_data_frame_len(t.values.len(), evidence_count, blob_len)?
        }
        DeliveryView::Attributes(a) => {
            let mut blob_len = source_len(a.device_name, a.source)?;
            let mut evidence_count = 0usize;
            let total_samples = a
                .client_attributes
                .len()
                .checked_add(a.shared_attributes.len())
                .and_then(|n| n.checked_add(a.server_attributes.len()))
                .ok_or(BinaryFrameError::LimitExceeded)?;
            for sample in a.iter_all() {
                add_sample_blob_sizes(&sample, &mut blob_len, &mut evidence_count, limit)?;
            }
            compute_data_frame_len(total_samples, evidence_count, blob_len)?
        }
        DeliveryView::Alarm(a) => measure_json_frame_len(a, limit)?,
        DeliveryView::RpcResponse(r) => measure_json_frame_len(r, limit)?,
        DeliveryView::WritePointResponse(r) => measure_json_frame_len(r, limit)?,
    };
    if total > limit {
        return Err(BinaryFrameError::LimitExceeded);
    }
    Ok(total)
}

/// Encode a [`DeliveryView`] into caller-owned `output` under `limit` in one exact contiguous layout.
pub fn encode_into(
    view: DeliveryView<'_>,
    limit: usize,
    output: &mut Vec<u8>,
) -> Result<(), BinaryFrameError> {
    let start_len = output.len();
    let check_budget = |needed: usize| -> Result<(), BinaryFrameError> {
        let total = needed
            .checked_add(0)
            .ok_or(BinaryFrameError::LimitExceeded)?;
        if total > limit {
            return Err(BinaryFrameError::LimitExceeded);
        }
        Ok(())
    };
    match view {
        DeliveryView::DeviceConnected(d) | DeliveryView::DeviceDisconnected(d) => {
            let tag = match view {
                DeliveryView::DeviceConnected(_) => TAG_DEVICE_CONNECTED,
                _ => TAG_DEVICE_DISCONNECTED,
            };
            let total = LIFECYCLE_HEADER_LEN
                .checked_add(d.device_name.len())
                .and_then(|n| n.checked_add(d.device_type.len()))
                .ok_or(BinaryFrameError::LimitExceeded)?;
            check_budget(total)?;
            let name_len =
                u32::try_from(d.device_name.len()).map_err(|_| BinaryFrameError::LimitExceeded)?;
            let type_len =
                u32::try_from(d.device_type.len()).map_err(|_| BinaryFrameError::LimitExceeded)?;
            output.extend_from_slice(&MAGIC);
            output.push(VERSION);
            output.push(tag);
            output.extend_from_slice(&d.device_id.to_le_bytes());
            output.extend_from_slice(&0u32.to_le_bytes());
            output.extend_from_slice(&name_len.to_le_bytes());
            output.extend_from_slice(&name_len.to_le_bytes());
            output.extend_from_slice(&type_len.to_le_bytes());
            output.extend_from_slice(d.device_name.as_bytes());
            output.extend_from_slice(d.device_type.as_bytes());
        }
        DeliveryView::Telemetry(t) => {
            let mut blob_len = source_len(t.device_name, t.source)?;
            let mut evidence_count = 0usize;
            for sample in t.values.iter() {
                add_sample_blob_sizes(&sample, &mut blob_len, &mut evidence_count, limit)?;
            }
            let meta_len = if t.metadata.is_empty() {
                0
            } else {
                measure_metadata_len(t.metadata, limit.saturating_sub(blob_len))?
            };
            let meta_off = blob_len;
            blob_len = blob_len
                .checked_add(meta_len)
                .ok_or(BinaryFrameError::LimitExceeded)?;
            let total = compute_data_frame_len(t.values.len(), evidence_count, blob_len)?;
            check_budget(total)?;

            let sample_count_u32 =
                u32::try_from(t.values.len()).map_err(|_| BinaryFrameError::LimitExceeded)?;
            let evidence_count_u32 =
                u32::try_from(evidence_count).map_err(|_| BinaryFrameError::LimitExceeded)?;
            let name_len_u32 =
                u32::try_from(t.device_name.len()).map_err(|_| BinaryFrameError::LimitExceeded)?;
            let meta_off_u32 =
                u32::try_from(meta_off).map_err(|_| BinaryFrameError::LimitExceeded)?;
            let meta_len_u32 =
                u32::try_from(meta_len).map_err(|_| BinaryFrameError::LimitExceeded)?;
            let blob_len_u32 =
                u32::try_from(blob_len).map_err(|_| BinaryFrameError::LimitExceeded)?;

            output.resize(start_len + total, 0);
            let buf = &mut output[start_len..start_len + total];
            buf[0..4].copy_from_slice(&MAGIC);
            buf[4] = VERSION;
            buf[5] = TAG_TELEMETRY;
            write_i32_at(buf, 6, t.device_id);
            write_datetime_at(buf, 10, t.timestamp);
            write_u32_at(buf, 22, 0);
            write_u32_at(buf, 26, name_len_u32);
            write_u32_at(buf, 30, sample_count_u32);
            write_u32_at(buf, 34, evidence_count_u32);
            write_u32_at(buf, 38, meta_off_u32);
            write_u32_at(buf, 42, meta_len_u32);
            write_u32_at(buf, 46, blob_len_u32);
            write_u32_at(buf, 50, 0);

            let sample_base = DATA_HEADER_LEN;
            let evidence_base = sample_base + t.values.len() * SAMPLE_RECORD_STRIDE;
            let blob_base = evidence_base + evidence_count * EVIDENCE_RECORD_STRIDE;

            let (tables_and_hdr, blob) = buf.split_at_mut(blob_base);
            let mut blob_cursor = write_source(tables_and_hdr, blob, t.device_name, t.source)?;
            let mut ev_cursor = 0usize;

            for (idx, sample) in t.values.iter().enumerate() {
                let s_off = sample_base + idx * SAMPLE_RECORD_STRIDE;
                write_sample_and_evidence(
                    &sample,
                    tables_and_hdr,
                    s_off,
                    evidence_base,
                    &mut ev_cursor,
                    blob,
                    &mut blob_cursor,
                )?;
            }
            if meta_len > 0 {
                write_metadata_into(t.metadata, &mut blob[blob_cursor..blob_cursor + meta_len])?;
            }
        }
        DeliveryView::Attributes(a) => {
            let mut blob_len = source_len(a.device_name, a.source)?;
            let mut evidence_count = 0usize;
            let total_samples = a
                .client_attributes
                .len()
                .checked_add(a.shared_attributes.len())
                .and_then(|n| n.checked_add(a.server_attributes.len()))
                .ok_or(BinaryFrameError::LimitExceeded)?;
            for sample in a.iter_all() {
                add_sample_blob_sizes(&sample, &mut blob_len, &mut evidence_count, limit)?;
            }
            let total = compute_data_frame_len(total_samples, evidence_count, blob_len)?;
            check_budget(total)?;

            let client_u32 = u32::try_from(a.client_attributes.len())
                .map_err(|_| BinaryFrameError::LimitExceeded)?;
            let shared_u32 = u32::try_from(a.shared_attributes.len())
                .map_err(|_| BinaryFrameError::LimitExceeded)?;
            let server_u32 = u32::try_from(a.server_attributes.len())
                .map_err(|_| BinaryFrameError::LimitExceeded)?;
            let evidence_u32 =
                u32::try_from(evidence_count).map_err(|_| BinaryFrameError::LimitExceeded)?;
            let name_len_u32 =
                u32::try_from(a.device_name.len()).map_err(|_| BinaryFrameError::LimitExceeded)?;
            let blob_len_u32 =
                u32::try_from(blob_len).map_err(|_| BinaryFrameError::LimitExceeded)?;

            output.resize(start_len + total, 0);
            let buf = &mut output[start_len..start_len + total];
            buf[0..4].copy_from_slice(&MAGIC);
            buf[4] = VERSION;
            buf[5] = TAG_ATTRIBUTES;
            write_i32_at(buf, 6, a.device_id);
            write_datetime_at(buf, 10, a.timestamp);
            write_u32_at(buf, 22, 0);
            write_u32_at(buf, 26, name_len_u32);
            write_u32_at(buf, 30, client_u32);
            write_u32_at(buf, 34, shared_u32);
            write_u32_at(buf, 38, server_u32);
            write_u32_at(buf, 42, evidence_u32);
            write_u32_at(buf, 46, blob_len_u32);
            write_u32_at(buf, 50, 0);

            let sample_base = DATA_HEADER_LEN;
            let evidence_base = sample_base + total_samples * SAMPLE_RECORD_STRIDE;
            let blob_base = evidence_base + evidence_count * EVIDENCE_RECORD_STRIDE;

            let (tables_and_hdr, blob) = buf.split_at_mut(blob_base);
            let mut blob_cursor = write_source(tables_and_hdr, blob, a.device_name, a.source)?;
            let mut ev_cursor = 0usize;

            for (idx, sample) in a.iter_all().enumerate() {
                let s_off = sample_base + idx * SAMPLE_RECORD_STRIDE;
                write_sample_and_evidence(
                    &sample,
                    tables_and_hdr,
                    s_off,
                    evidence_base,
                    &mut ev_cursor,
                    blob,
                    &mut blob_cursor,
                )?;
            }
        }
        DeliveryView::Alarm(a) => write_json_frame(TAG_ALARM, a, limit, output)?,
        DeliveryView::RpcResponse(r) => write_json_frame(TAG_RPC_RESPONSE, r, limit, output)?,
        DeliveryView::WritePointResponse(r) => {
            write_json_frame(TAG_WRITE_POINT_RESPONSE, r, limit, output)?
        }
    }
    Ok(())
}

fn has_evidence(sample: &BorrowedPointSample<'_>) -> bool {
    sample.source_quality.raw.is_some()
        || sample.time_quality.is_some()
        || sample.protocol_time.is_some()
        || sample.origin.source_id.is_some()
        || sample.origin.config_epoch.is_some()
        || sample.origin.session_epoch.is_some()
        || sample.origin.source_epoch.is_some()
}

fn add_sample_blob_sizes(
    sample: &BorrowedPointSample<'_>,
    blob_len: &mut usize,
    evidence_count: &mut usize,
    limit: usize,
) -> Result<(), BinaryFrameError> {
    let add = |acc: &mut usize, extra: usize| -> Result<(), BinaryFrameError> {
        let next = acc
            .checked_add(extra)
            .ok_or(BinaryFrameError::LimitExceeded)?;
        if next > limit {
            return Err(BinaryFrameError::LimitExceeded);
        }
        *acc = next;
        Ok(())
    };
    add(blob_len, sample.point_key.len())?;
    match sample.value {
        Some(BorrowedValue::String(text)) => add(blob_len, text.len())?,
        Some(BorrowedValue::Binary(bytes)) => add(blob_len, bytes.len())?,
        _ => {}
    }
    if has_evidence(sample) {
        *evidence_count = evidence_count
            .checked_add(1)
            .ok_or(BinaryFrameError::LimitExceeded)?;
        if let Some(raw) = &sample.source_quality.raw {
            add(blob_len, raw.protocol.len())?;
            add(blob_len, raw.bytes.len())?;
        }
        if let Some(tq) = &sample.time_quality {
            if let Some(raw) = &tq.raw {
                add(blob_len, raw.protocol.len())?;
                add(blob_len, raw.bytes.len())?;
            }
        }
        if let Some(source_id) = sample.origin.source_id {
            add(blob_len, source_id.len())?;
        }
    }
    Ok(())
}

fn compute_data_frame_len(
    sample_count: usize,
    evidence_count: usize,
    blob_len: usize,
) -> Result<usize, BinaryFrameError> {
    let s = sample_count
        .checked_mul(SAMPLE_RECORD_STRIDE)
        .ok_or(BinaryFrameError::LimitExceeded)?;
    let e = evidence_count
        .checked_mul(EVIDENCE_RECORD_STRIDE)
        .ok_or(BinaryFrameError::LimitExceeded)?;
    DATA_HEADER_LEN
        .checked_add(s)
        .and_then(|n| n.checked_add(e))
        .and_then(|n| n.checked_add(blob_len))
        .ok_or(BinaryFrameError::LimitExceeded)
}

fn push_blob(
    blob: &mut [u8],
    cursor: &mut usize,
    data: &[u8],
) -> Result<(u32, u32), BinaryFrameError> {
    let off = u32::try_from(*cursor).map_err(|_| BinaryFrameError::LimitExceeded)?;
    let len = u32::try_from(data.len()).map_err(|_| BinaryFrameError::LimitExceeded)?;
    let end = cursor
        .checked_add(data.len())
        .ok_or(BinaryFrameError::LimitExceeded)?;
    if end > blob.len() {
        return Err(BinaryFrameError::LimitExceeded);
    }
    blob[*cursor..end].copy_from_slice(data);
    *cursor = end;
    Ok((off, len))
}

fn write_sample_and_evidence(
    sample: &BorrowedPointSample<'_>,
    tables: &mut [u8],
    sample_off: usize,
    evidence_base: usize,
    ev_cursor: &mut usize,
    blob: &mut [u8],
    blob_cursor: &mut usize,
) -> Result<(), BinaryFrameError> {
    sample
        .validate_time()
        .map_err(BinaryFrameError::InvalidFormat)?;
    let (key_off, key_len) = push_blob(blob, blob_cursor, sample.point_key.as_bytes())?;
    let mut mask = 0u8;
    if sample.value.is_some() {
        mask |= SAMPLE_HAS_VALUE;
    }
    if sample.value_type.is_some() {
        mask |= SAMPLE_HAS_VALUE_TYPE;
    }
    if sample.source_time.is_some() {
        mask |= SAMPLE_HAS_SOURCE_TIME;
    }
    if sample.received_time.is_some() {
        mask |= SAMPLE_HAS_RECEIVED_TIME;
    }
    let has_ev = has_evidence(sample);
    if has_ev {
        mask |= SAMPLE_HAS_EVIDENCE;
    }

    let flags = SlotStateFlags::pack(
        sample.source_quality.validity,
        sample.freshness,
        sample.source_time_status,
        sample.source_quality.test,
        sample.update_kind,
        SnapshotScope::Telemetry,
        sample.value_type.is_some(),
    );
    let flags_raw = pack_flags_u16(flags);

    let (value_tag, value_inline) = match sample.value {
        None => (TAG_ABSENT, [0u8; 16]),
        Some(v) => {
            let mut inline = [0u8; 16];
            let tag = match v {
                BorrowedValue::Boolean(b) => {
                    inline[0] = u8::from(b);
                    0
                }
                BorrowedValue::Int8(n) => {
                    inline[0] = n.to_le_bytes()[0];
                    1
                }
                BorrowedValue::UInt8(n) => {
                    inline[0] = n;
                    2
                }
                BorrowedValue::Int16(n) => {
                    inline[0..2].copy_from_slice(&n.to_le_bytes());
                    3
                }
                BorrowedValue::UInt16(n) => {
                    inline[0..2].copy_from_slice(&n.to_le_bytes());
                    4
                }
                BorrowedValue::Int32(n) => {
                    inline[0..4].copy_from_slice(&n.to_le_bytes());
                    5
                }
                BorrowedValue::UInt32(n) => {
                    inline[0..4].copy_from_slice(&n.to_le_bytes());
                    6
                }
                BorrowedValue::Int64(n) => {
                    inline[0..8].copy_from_slice(&n.to_le_bytes());
                    7
                }
                BorrowedValue::UInt64(n) => {
                    inline[0..8].copy_from_slice(&n.to_le_bytes());
                    8
                }
                BorrowedValue::Float32(n) => {
                    inline[0..4].copy_from_slice(&n.to_bits().to_le_bytes());
                    9
                }
                BorrowedValue::Float64(n) => {
                    inline[0..8].copy_from_slice(&n.to_bits().to_le_bytes());
                    10
                }
                BorrowedValue::String(s) => {
                    let (off, len) = push_blob(blob, blob_cursor, s.as_bytes())?;
                    inline[0..4].copy_from_slice(&off.to_le_bytes());
                    inline[4..8].copy_from_slice(&len.to_le_bytes());
                    11
                }
                BorrowedValue::Binary(b) => {
                    let (off, len) = push_blob(blob, blob_cursor, b)?;
                    inline[0..4].copy_from_slice(&off.to_le_bytes());
                    inline[4..8].copy_from_slice(&len.to_le_bytes());
                    12
                }
                BorrowedValue::Timestamp(n) => {
                    inline[0..8].copy_from_slice(&n.to_le_bytes());
                    13
                }
                BorrowedValue::Int128(n) => {
                    inline.copy_from_slice(&n.to_le_bytes());
                    14
                }
            };
            (tag, inline)
        }
    };

    let ev_index = if has_ev {
        let idx = *ev_cursor;
        *ev_cursor += 1;
        let ev_off = evidence_base + idx * EVIDENCE_RECORD_STRIDE;
        let ev = &mut tables[ev_off..ev_off + EVIDENCE_RECORD_STRIDE];
        let mut ev_mask = 0u8;
        let mut origin_mask = 0u8;
        if let Some(raw) = &sample.source_quality.raw {
            ev_mask |= EV_HAS_SOURCE_RAW;
            let (po, pl) = push_blob(blob, blob_cursor, raw.protocol.as_bytes())?;
            let (bo, bl) = push_blob(blob, blob_cursor, raw.bytes)?;
            write_u16_at(ev, 2, raw.bit_len);
            write_u32_at(ev, 4, po);
            write_u32_at(ev, 8, pl);
            write_u32_at(ev, 12, bo);
            write_u32_at(ev, 16, bl);
        }
        if let Some(tq) = &sample.time_quality {
            ev_mask |= EV_HAS_TIME_QUALITY;
            ev[20] = validity_to_u8(tq.validity);
            ev[21] = opt_bool_to_u8(tq.clock_failure);
            ev[22] = opt_bool_to_u8(tq.clock_not_synchronized);
            ev[23] = opt_bool_to_u8(tq.leap_seconds_known);
            ev[24] = opt_bool_to_u8(tq.summer_time);
            ev[25] = opt_bool_to_u8(tq.substituted);
            if let Some(acc) = tq.accuracy {
                ev[26] = 1;
                ev[27] = acc;
            }
            if let Some(raw) = &tq.raw {
                ev[28] = 1;
                let (po, pl) = push_blob(blob, blob_cursor, raw.protocol.as_bytes())?;
                let (bo, bl) = push_blob(blob, blob_cursor, raw.bytes)?;
                write_u16_at(ev, 30, raw.bit_len);
                write_u32_at(ev, 32, po);
                write_u32_at(ev, 36, pl);
                write_u32_at(ev, 40, bo);
                write_u32_at(ev, 44, bl);
            }
        }
        if let Some(pt) = sample.protocol_time {
            ev_mask |= EV_HAS_PROTOCOL_TIME;
            ev[29] = u8::from(pt.kind);
            write_datetime_at(ev, 48, pt.time);
        }
        if sample.origin.source_id.is_some()
            || sample.origin.config_epoch.is_some()
            || sample.origin.session_epoch.is_some()
            || sample.origin.source_epoch.is_some()
        {
            ev_mask |= EV_HAS_ORIGIN;
            if let Some(source_id) = sample.origin.source_id {
                origin_mask |= ORIGIN_HAS_SOURCE_ID;
                let (so, sl) = push_blob(blob, blob_cursor, source_id.as_bytes())?;
                write_u32_at(ev, 60, so);
                write_u32_at(ev, 64, sl);
            }
            if let Some(epoch) = sample.origin.config_epoch {
                origin_mask |= ORIGIN_HAS_CONFIG_EPOCH;
                write_u64_at(ev, 68, epoch.get());
            }
            if let Some(epoch) = sample.origin.session_epoch {
                origin_mask |= ORIGIN_HAS_SESSION_EPOCH;
                write_u64_at(ev, 76, epoch.get());
            }
            if let Some(epoch) = sample.origin.source_epoch {
                origin_mask |= ORIGIN_HAS_SOURCE_EPOCH;
                write_u64_at(ev, 84, epoch);
            }
        }
        ev[0] = ev_mask;
        ev[1] = origin_mask;
        u32::try_from(idx).map_err(|_| BinaryFrameError::LimitExceeded)?
    } else {
        u32::MAX
    };

    let rec = &mut tables[sample_off..sample_off + SAMPLE_RECORD_STRIDE];
    write_i32_at(rec, 0, sample.point_id);
    write_u32_at(rec, 4, key_off);
    write_u32_at(rec, 8, key_len);
    write_u16_at(rec, 12, flags_raw);
    rec[14] = mask;
    rec[15] = value_tag;
    rec[16] = sample.value_type.map_or(TAG_ABSENT, data_type_to_u8);
    rec[20..36].copy_from_slice(&value_inline);
    write_datetime_at(rec, 36, sample.state_changed_at);
    if let Some(st) = sample.source_time {
        write_datetime_at(rec, 48, st);
    }
    if let Some(rt) = sample.received_time {
        write_datetime_at(rec, 60, rt);
    }
    write_u32_at(rec, 72, ev_index);
    Ok(())
}

fn measure_metadata_len(
    meta: BorrowedMetadata<'_>,
    limit: usize,
) -> Result<usize, BinaryFrameError> {
    match meta {
        BorrowedMetadata::Empty => Ok(0),
        BorrowedMetadata::RawJson(raw) => {
            if raw.len() > limit {
                Err(BinaryFrameError::LimitExceeded)
            } else {
                Ok(raw.len())
            }
        }
        BorrowedMetadata::Map(map) => {
            let mut counter = LimitedJsonCounter { written: 0, limit };
            serde_json::to_writer(&mut counter, map)
                .map_err(|error| BinaryFrameError::NestedJson(error.to_string()))?;
            Ok(counter.written)
        }
    }
}

fn write_metadata_into(meta: BorrowedMetadata<'_>, dst: &mut [u8]) -> Result<(), BinaryFrameError> {
    match meta {
        BorrowedMetadata::Empty => Ok(()),
        BorrowedMetadata::RawJson(raw) => {
            if raw.len() != dst.len() {
                return Err(BinaryFrameError::LimitExceeded);
            }
            dst.copy_from_slice(raw.as_bytes());
            Ok(())
        }
        BorrowedMetadata::Map(map) => {
            let mut writer = SliceWriter { dst, pos: 0 };
            serde_json::to_writer(&mut writer, map)
                .map_err(|error| BinaryFrameError::NestedJson(error.to_string()))?;
            if writer.pos != writer.dst.len() {
                return Err(BinaryFrameError::InvalidFormat(
                    "metadata write length mismatch",
                ));
            }
            Ok(())
        }
    }
}

fn measure_json_frame_len<T: Serialize>(
    value: &T,
    limit: usize,
) -> Result<usize, BinaryFrameError> {
    if limit < JSON_HEADER_LEN {
        return Err(BinaryFrameError::LimitExceeded);
    }
    let mut counter = LimitedJsonCounter {
        written: 0,
        limit: limit - JSON_HEADER_LEN,
    };
    serde_json::to_writer(&mut counter, value)
        .map_err(|error| BinaryFrameError::NestedJson(error.to_string()))?;
    JSON_HEADER_LEN
        .checked_add(counter.written)
        .ok_or(BinaryFrameError::LimitExceeded)
}

fn write_json_frame<T: Serialize>(
    tag: u8,
    value: &T,
    limit: usize,
    output: &mut Vec<u8>,
) -> Result<(), BinaryFrameError> {
    if limit < JSON_HEADER_LEN {
        return Err(BinaryFrameError::LimitExceeded);
    }
    let start_len = output.len();
    output.extend_from_slice(&MAGIC);
    output.push(VERSION);
    output.push(tag);
    output.extend_from_slice(&0u32.to_le_bytes());
    let payload_start = output.len();
    let max_end = start_len
        .checked_add(limit)
        .ok_or(BinaryFrameError::LimitExceeded)?;
    let mut limited = LimitedVecWriter { output, max_end };
    serde_json::to_writer(&mut limited, value)
        .map_err(|error| BinaryFrameError::NestedJson(error.to_string()))?;
    let json_len = output.len() - payload_start;
    let encoded_len = u32::try_from(json_len).map_err(|_| BinaryFrameError::LimitExceeded)?;
    output[start_len + 6..start_len + 10].copy_from_slice(&encoded_len.to_le_bytes());
    Ok(())
}

struct LimitedJsonCounter {
    written: usize,
    limit: usize,
}

impl Write for LimitedJsonCounter {
    fn write(&mut self, buf: &[u8]) -> StdResult<usize> {
        let next = self
            .written
            .checked_add(buf.len())
            .ok_or_else(|| IoError::other("limit"))?;
        if next > self.limit {
            return Err(IoError::other("limit"));
        }
        self.written = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

struct SliceWriter<'a> {
    dst: &'a mut [u8],
    pos: usize,
}

impl Write for SliceWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> StdResult<usize> {
        let end = self
            .pos
            .checked_add(buf.len())
            .ok_or_else(|| IoError::other("limit"))?;
        if end > self.dst.len() {
            return Err(IoError::other("limit"));
        }
        self.dst[self.pos..end].copy_from_slice(buf);
        self.pos = end;
        Ok(buf.len())
    }

    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

struct LimitedVecWriter<'a> {
    output: &'a mut Vec<u8>,
    max_end: usize,
}

impl Write for LimitedVecWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> StdResult<usize> {
        let next = self
            .output
            .len()
            .checked_add(buf.len())
            .ok_or_else(|| IoError::other("limit"))?;
        if next > self.max_end {
            return Err(IoError::other("limit"));
        }
        self.output.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

fn validate_byte_span(blob: &[u8], off: u32, len: u32) -> Result<&[u8], BinaryFrameError> {
    let start = off as usize;
    let end = start
        .checked_add(len as usize)
        .ok_or(BinaryFrameError::InvalidFormat("blob span overflow"))?;
    blob.get(start..end)
        .ok_or(BinaryFrameError::InvalidFormat("blob span out of bounds"))
}

fn validate_utf8_span(blob: &[u8], off: u32, len: u32) -> Result<&str, BinaryFrameError> {
    let bytes = validate_byte_span(blob, off, len)?;
    str::from_utf8(bytes).map_err(|_| BinaryFrameError::InvalidFormat("invalid utf-8"))
}

fn read_u16_at(buf: &[u8], off: usize) -> Option<u16> {
    let s = buf.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32_at(buf: &[u8], off: usize) -> Option<u32> {
    let s = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_i32_at(buf: &[u8], off: usize) -> Option<i32> {
    let s = buf.get(off..off + 4)?;
    Some(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64_at(buf: &[u8], off: usize) -> Option<u64> {
    let s = buf.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn read_i64_at(buf: &[u8], off: usize) -> Option<i64> {
    let s = buf.get(off..off + 8)?;
    Some(i64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn read_datetime_at(buf: &[u8], off: usize) -> Result<DateTime<Utc>, BinaryFrameError> {
    let secs = read_i64_at(buf, off).ok_or(BinaryFrameError::Truncated)?;
    let nanos = read_u32_at(buf, off + 8).ok_or(BinaryFrameError::Truncated)?;
    DateTime::from_timestamp(secs, nanos)
        .ok_or(BinaryFrameError::InvalidFormat("invalid UTC timestamp"))
}

fn write_u16_at(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn write_u32_at(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn write_i32_at(buf: &mut [u8], off: usize, v: i32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn write_u64_at(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

fn write_datetime_at(buf: &mut [u8], off: usize, dt: DateTime<Utc>) {
    buf[off..off + 8].copy_from_slice(&dt.timestamp().to_le_bytes());
    buf[off + 8..off + 12].copy_from_slice(&dt.timestamp_subsec_nanos().to_le_bytes());
}

fn data_type_to_u8(dt: DataType) -> u8 {
    match dt {
        DataType::Boolean => 0,
        DataType::Int8 => 1,
        DataType::UInt8 => 2,
        DataType::Int16 => 3,
        DataType::UInt16 => 4,
        DataType::Int32 => 5,
        DataType::UInt32 => 6,
        DataType::Int64 => 7,
        DataType::UInt64 => 8,
        DataType::Float32 => 9,
        DataType::Float64 => 10,
        DataType::String => 11,
        DataType::Binary => 12,
        DataType::Timestamp => 13,
        DataType::Int128 => 14,
    }
}

fn data_type_from_u8(raw: u8) -> Result<DataType, BinaryFrameError> {
    match raw {
        0 => Ok(DataType::Boolean),
        1 => Ok(DataType::Int8),
        2 => Ok(DataType::UInt8),
        3 => Ok(DataType::Int16),
        4 => Ok(DataType::UInt16),
        5 => Ok(DataType::Int32),
        6 => Ok(DataType::UInt32),
        7 => Ok(DataType::Int64),
        8 => Ok(DataType::UInt64),
        9 => Ok(DataType::Float32),
        10 => Ok(DataType::Float64),
        11 => Ok(DataType::String),
        12 => Ok(DataType::Binary),
        13 => Ok(DataType::Timestamp),
        14 => Ok(DataType::Int128),
        _ => Err(BinaryFrameError::InvalidFormat("unknown data type tag")),
    }
}

fn validity_to_u8(validity: QualityValidity) -> u8 {
    match validity {
        QualityValidity::Unknown => 0,
        QualityValidity::Good => 1,
        QualityValidity::Questionable => 2,
        QualityValidity::Invalid => 3,
    }
}

fn validity_from_u8(raw: u8) -> Result<QualityValidity, BinaryFrameError> {
    match raw {
        0 => Ok(QualityValidity::Unknown),
        1 => Ok(QualityValidity::Good),
        2 => Ok(QualityValidity::Questionable),
        3 => Ok(QualityValidity::Invalid),
        _ => Err(BinaryFrameError::InvalidFormat("unknown quality validity")),
    }
}

fn opt_bool_to_u8(value: Option<bool>) -> u8 {
    match value {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    }
}

fn opt_bool_from_u8(raw: u8) -> Result<Option<bool>, BinaryFrameError> {
    match raw {
        0 => Ok(None),
        1 => Ok(Some(false)),
        2 => Ok(Some(true)),
        _ => Err(BinaryFrameError::InvalidFormat("unknown optional bool")),
    }
}

fn pack_flags_u16(flags: SlotStateFlags) -> u16 {
    let v = match flags.validity() {
        QualityValidity::Unknown => 0u16,
        QualityValidity::Good => 1,
        QualityValidity::Questionable => 2,
        QualityValidity::Invalid => 3,
    };
    let f = match flags.freshness() {
        Freshness::Unknown => 0u16,
        Freshness::Current => 1,
        Freshness::Recovering => 2,
        Freshness::Stale => 3,
    };
    let t = match flags.time_status() {
        SourceTimeStatus::NotObserved => 0u16,
        SourceTimeStatus::NotProvided => 1,
        SourceTimeStatus::NotBound => 2,
        SourceTimeStatus::Partial => 3,
        SourceTimeStatus::Uninterpreted => 4,
        SourceTimeStatus::Invalid => 5,
        SourceTimeStatus::Provided => 6,
    };
    let s = match flags.source_test() {
        None => 0u16,
        Some(false) => 1,
        Some(true) => 2,
    };
    let u = match flags.update_kind() {
        SampleUpdateKind::Observation => 0u16,
        SampleUpdateKind::Freshness => 1,
        SampleUpdateKind::SourceGap => 2,
    };
    v | (f << 2) | (t << 4) | (s << 7) | (u << 9)
}

fn unpack_flags_u16(raw: u16) -> Result<SlotStateFlags, BinaryFrameError> {
    if raw & !0x07FF != 0 {
        return Err(BinaryFrameError::InvalidFormat("reserved slot flags set"));
    }
    let validity = match raw & 0b11 {
        0 => QualityValidity::Unknown,
        1 => QualityValidity::Good,
        2 => QualityValidity::Questionable,
        3 => QualityValidity::Invalid,
        _ => return Err(BinaryFrameError::InvalidFormat("invalid validity bits")),
    };
    let freshness = match (raw >> 2) & 0b11 {
        0 => Freshness::Unknown,
        1 => Freshness::Current,
        2 => Freshness::Recovering,
        3 => Freshness::Stale,
        _ => return Err(BinaryFrameError::InvalidFormat("invalid freshness bits")),
    };
    let time_status = match (raw >> 4) & 0b111 {
        0 => SourceTimeStatus::NotObserved,
        1 => SourceTimeStatus::NotProvided,
        2 => SourceTimeStatus::NotBound,
        3 => SourceTimeStatus::Partial,
        4 => SourceTimeStatus::Uninterpreted,
        5 => SourceTimeStatus::Invalid,
        6 => SourceTimeStatus::Provided,
        _ => {
            return Err(BinaryFrameError::InvalidFormat(
                "invalid source time status",
            ))
        }
    };
    let source_test = match (raw >> 7) & 0b11 {
        0 => None,
        1 => Some(false),
        2 => Some(true),
        _ => return Err(BinaryFrameError::InvalidFormat("invalid source test bits")),
    };
    let update_kind = match (raw >> 9) & 0b11 {
        0 => SampleUpdateKind::Observation,
        1 => SampleUpdateKind::Freshness,
        2 if freshness == Freshness::Stale => SampleUpdateKind::SourceGap,
        _ => return Err(BinaryFrameError::InvalidFormat("invalid update kind")),
    };
    Ok(SlotStateFlags::pack(
        validity,
        freshness,
        time_status,
        source_test,
        update_kind,
        SnapshotScope::Telemetry,
        false,
    ))
}

#[cfg(test)]
mod tests {
    use super::{decode_owned, encode_into, encoded_len, validate_slice, ValidatedBinaryFrame};
    use crate::{
        delivery_view::{BorrowedValue, DeliveryView, SampleSource},
        northward::{model::TelemetryData, NorthwardData},
    };
    use chrono::Utc;
    use ng_gateway_models::{
        generation::{ConfigEpoch, SessionEpoch},
        sample::{
            time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus},
            Freshness, PointSample, QualityValidity, RawQuality, RetainedBacking, SampleOrigin,
            SampleUpdateKind, SourceQuality, TimeQuality,
        },
        value::{binary::BinaryValue, data_type::DataType, NGValue},
    };
    use std::{collections::HashMap, error::Error as StdError, sync::Arc, time::Instant};

    #[test]
    fn frozen_route_identity_crosses_the_native_boundary_without_changing_measurements(
    ) -> Result<(), Box<dyn StdError>> {
        let event = NorthwardData::Telemetry(TelemetryData::new(
            7,
            "meter",
            vec![PointSample::observed(
                19,
                Arc::from("P"),
                NGValue::Boolean(true),
                Utc::now(),
            )],
        ));
        let DeliveryView::Telemetry(mut data) = DeliveryView::from_data(&event) else {
            return Err("telemetry expected".into());
        };
        let empty = encoded_len(DeliveryView::Telemetry(data), 8192)?;
        let origin = SampleSource {
            channel_name: "机架-7",
            device_type: "仪表",
        };
        data.source = Some(origin);
        let view = DeliveryView::Telemetry(data);
        let length = empty + "机架-7仪表".len();
        assert_eq!(encoded_len(view, length)?, length);
        assert!(encoded_len(view, length - 1).is_err());
        let mut bytes = Vec::new();
        encode_into(view, length, &mut bytes)?;
        assert_eq!(bytes.len(), length);
        assert_eq!(&bytes[..6], b"NGB3\x03\x03");
        assert_eq!(&bytes[54..62], &[8, 0, 0, 0, 6, 0, 0, 0]);
        let frame = ValidatedBinaryFrame::parse(bytes.clone().into_boxed_slice())?;
        let DeliveryView::Telemetry(observed) = frame.view() else {
            return Err("missing samples".into());
        };
        assert_eq!(observed.source, Some(origin));
        assert_eq!(observed.values.get(0).ok_or("missing sample")?.point_id, 19);
        assert_eq!(serde_json::to_vec(&observed)?, serde_json::to_vec(&data)?);
        bytes[4] = 2;
        assert!(validate_slice(&bytes).is_err());
        bytes[4] = 3;
        bytes[54] = 1;
        assert!(validate_slice(&bytes).is_err());
        bytes[54..58].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(validate_slice(&bytes).is_err());
        Ok(())
    }

    #[test]
    fn borrowed_view_and_owned_serialize_byte_for_byte_identically() {
        let now = Utc::now();
        let nan_bits = 0x7FF8_0000_1234_5678u64;
        let samples = vec![
            PointSample {
                point_id: 1,
                point_key: Arc::from("wide_i128"),
                value: Some(NGValue::Int128(i128::MIN)),
                value_type: Some(DataType::Int128),
                source_quality: SourceQuality {
                    validity: QualityValidity::Questionable,
                    raw: Some(RawQuality {
                        protocol: Arc::from("iec61850"),
                        bytes: Arc::from(&[0xAB, 0xCD][..]),
                        bit_len: 13,
                    }),
                    test: Some(true),
                },
                freshness: Freshness::Current,
                source_time: Some(now),
                source_time_status: SourceTimeStatus::Provided,
                time_quality: Some(TimeQuality {
                    validity: QualityValidity::Good,
                    clock_failure: Some(false),
                    clock_not_synchronized: Some(true),
                    leap_seconds_known: Some(true),
                    summer_time: None,
                    substituted: Some(false),
                    accuracy: Some(10),
                    raw: Some(RawQuality {
                        protocol: Arc::from("iec61850"),
                        bytes: Arc::from(&[0x0A][..]),
                        bit_len: 8,
                    }),
                }),
                protocol_time: Some(ProtocolTimestamp {
                    kind: ProtocolTimeKind::ReportCreated,
                    time: now,
                }),
                received_time: Some(now),
                state_changed_at: now,
                origin: SampleOrigin {
                    source_id: Some(Arc::from("rcb-1")),
                    config_epoch: ConfigEpoch::from_raw(7),
                    session_epoch: SessionEpoch::from_raw(1),
                    source_epoch: Some(u64::MAX),
                },
                update_kind: SampleUpdateKind::Observation,
                retained_backing: RetainedBacking::default(),
            },
            PointSample::observed(
                2,
                Arc::from("nan_payload"),
                NGValue::Float64(f64::from_bits(nan_bits)),
                now,
            ),
            PointSample::observed(
                3,
                Arc::from("bin_val"),
                NGValue::Binary(BinaryValue::from(&[0u8, 1, 2, 3, 4, 255])),
                now,
            ),
            PointSample::observed(4, Arc::from("wide_u64"), NGValue::UInt64(u64::MAX), now),
            PointSample::observed(
                5,
                Arc::from("escaped\"key"),
                NGValue::String(Arc::from("hello\n\"world\"\\")),
                now,
            ),
            PointSample::uninitialized(6, Arc::from("uninit"), now),
        ];
        let mut metadata = HashMap::new();
        metadata.insert("site".into(), serde_json::json!("substation-A"));
        let payload = NorthwardData::Telemetry(TelemetryData {
            device_id: 9,
            device_name: "breaker-1".into(),
            timestamp: now,
            values: samples,
            metadata,
        });

        let view = DeliveryView::from_data(&payload);
        let expected_len = encoded_len(view, 128 * 1024).expect("size measurement");
        let mut buf = Vec::with_capacity(expected_len);
        encode_into(view, 128 * 1024, &mut buf).expect("encode");
        assert_eq!(buf.len(), expected_len);

        // Zero-allocation in-place validation + borrowed view.
        let layout = validate_slice(&buf).expect("validate_slice");
        let frame = ValidatedBinaryFrame::from_validated(buf.clone().into_boxed_slice(), layout);
        let frame_view = frame.view();

        let DeliveryView::Telemetry(orig_t) = DeliveryView::from_data(&payload) else {
            panic!("expected telemetry");
        };
        let DeliveryView::Telemetry(frame_t) = frame_view else {
            panic!("expected telemetry");
        };
        assert_eq!(frame_t.values.len(), 6);
        match frame_t.values.get(1).and_then(|s| s.value) {
            Some(BorrowedValue::Float64(v)) => assert_eq!(v.to_bits(), nan_bits),
            other => panic!("expected Float64 NaN bits, got {other:?}"),
        }

        // Byte-for-byte JSON identity between owned NorthwardData and zero-materialization frame view!
        let owned_json = serde_json::to_vec(&match &payload {
            NorthwardData::Telemetry(t) => t,
            _ => unreachable!(),
        })
        .expect("owned json");
        let borrowed_orig_json = serde_json::to_vec(&orig_t).expect("borrowed orig json");
        let borrowed_frame_json = serde_json::to_vec(&frame_t).expect("borrowed frame json");
        assert_eq!(owned_json, borrowed_orig_json);
        assert_eq!(owned_json, borrowed_frame_json);

        // Owned round-trip also matches exactly.
        let decoded = decode_owned(&buf).expect("decode_owned");
        let NorthwardData::Telemetry(decoded_t) = decoded else {
            panic!("expected telemetry");
        };
        assert_eq!(
            decoded_t.values[0]
                .origin
                .session_epoch
                .map(SessionEpoch::get),
            Some(1)
        );
        assert_eq!(decoded_t.values[0].origin.source_epoch, Some(u64::MAX));
    }

    #[test]
    fn d2_borrowed_view_vs_owned_materialization_1000_samples_evidence() {
        let now = Utc::now();
        let samples: Vec<PointSample> = (0..1000)
            .map(|idx| {
                PointSample::observed(
                    idx,
                    Arc::from(format!("device_metric_{idx:04}")),
                    NGValue::Float64(23.5 + (idx as f64) * 0.01),
                    now,
                )
            })
            .collect();
        let payload = NorthwardData::Telemetry(TelemetryData {
            device_id: 42,
            device_name: "turbine-042".into(),
            timestamp: now,
            values: samples,
            metadata: HashMap::new(),
        });
        let view = DeliveryView::from_data(&payload);
        let frame_len = encoded_len(view, 1024 * 1024).expect("len");
        let mut wire = Vec::with_capacity(frame_len);
        encode_into(view, 1024 * 1024, &mut wire).expect("encode");

        // Compare plugin-side receive + full sample scan:
        // (A) Owned materialization (old NGB3 v1 behavior: decodes into Vec<PointSample> + 1000 Arc<str>)
        let t0 = Instant::now();
        let mut owned_sum = 0.0f64;
        for _ in 0..20 {
            let owned = decode_owned(&wire).expect("decode_owned");
            if let NorthwardData::Telemetry(t) = owned {
                for s in &t.values {
                    if let Some(NGValue::Float64(v)) = s.value {
                        owned_sum += v;
                    }
                }
            }
        }
        let owned_ns = t0.elapsed().as_nanos() / 20;

        // (B) D2 zero-materialization borrowed view (1 single copy + zero-alloc validate + borrowed scan)
        let t1 = Instant::now();
        let mut borrowed_sum = 0.0f64;
        for _ in 0..20 {
            let layout = validate_slice(&wire).expect("validate");
            let frame =
                ValidatedBinaryFrame::from_validated(wire.clone().into_boxed_slice(), layout);
            if let DeliveryView::Telemetry(t) = frame.view() {
                for s in t.values.iter() {
                    if let Some(BorrowedValue::Float64(v)) = s.value {
                        borrowed_sum += v;
                    }
                }
            }
        }
        let borrowed_ns = t1.elapsed().as_nanos() / 20;

        assert!((owned_sum - borrowed_sum).abs() < 1e-6);
        eprintln!(
            "D2_EVIDENCE samples=1000 wire_bytes={} owned_ns={} borrowed_ns={} speedup={:.2}x",
            wire.len(),
            owned_ns,
            borrowed_ns,
            (owned_ns as f64) / (borrowed_ns.max(1) as f64)
        );
    }
}
