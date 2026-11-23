//! ThingsBoard Gateway API payload builder (hot path).
//!
//! This module centralizes the JSON framing bytes for TB Gateway API messages.
//! The hot path in `handle.rs` should not be cluttered with ad-hoc "magic" byte
//! literals; instead it calls the helpers here.
//!
//! # Performance
//! - The device prefix is built once per publish batch and is reused for each chunk.
//! - Encoded and scratch backing is pre-admitted in the original host domain.
//! - All escaping is delegated to `serde_json` to ensure correctness.

mod buffer;
pub(super) mod wire;

use buffer::Buffer;
use bytes::Bytes;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::error::{NorthwardError, NorthwardResult};
use serde::Serialize;
use std::io::Write as _;

// === Telemetry framing constants ===
//
// Telemetry payload shape (per TB Gateway API):
// `{ "<device>": [ {"ts":<ms>,"values":{ k:v, ... }}, {"ts":<ms2>,"values":{ ... }} ] }`

/// Fixed bytes: opening `:[` after the device key string.
const TEL_ARRAY_OPEN: &[u8] = b":[";

/// Opening of a single ts-group entry: `{"ts":`.
const TEL_ENTRY_OPEN: &[u8] = br#"{"ts":"#;

/// Bytes between the ts value and the values object: `,"values":{`.
const TEL_VALUES_OPEN: &[u8] = br#","values":{"#;

/// Closing of a single ts-group entry: `}}`.
const TEL_ENTRY_CLOSE: &[u8] = b"}}";

/// Suffix closing the array and root object: `]}`.
const TEL_SUFFIX: &[u8] = b"]}";

// === Attributes framing constants ===

/// Fixed bytes after the device key for attributes: `:{`.
const ATTRIBUTES_AFTER_DEVICE: &[u8] = br#":{"#;

/// Attributes payload suffix: `}}`.
const ATTRIBUTES_SUFFIX: &[u8] = br#"}}"#;

/// Reject unsupported payload ceilings before allocating any framing or scratch storage.
fn validate_limit(limit: usize) -> NorthwardResult<()> {
    if !(1..=268_435_450).contains(&limit) {
        return Err(NorthwardError::ConfigurationError {
            message: "ThingsBoard payload ceiling must be between 1 and 268435450 bytes".into(),
        });
    }
    Ok(())
}

/// Serialize one complete bounded payload without building an intermediate JSON value.
pub(super) fn encode<T: Serialize + ?Sized>(
    original: &ByteBudget,
    limit: usize,
    value: &T,
) -> NorthwardResult<Bytes> {
    validate_limit(limit)?;
    let mut output = Buffer::new(original, limit)?;
    serde_json::to_writer(&mut output, value).map_err(buffer::serialization)?;
    Ok(output.freeze())
}

/// Serialize a JSON string (including escaping) into the buffer.
fn write_json_str(buf: &mut Buffer, s: &str) -> NorthwardResult<()> {
    serde_json::to_writer(buf, s).map_err(buffer::serialization)
}

/// Serialize an `NGValue` into JSON bytes without building a `serde_json::Value`.
///
/// Uses `NGValue`'s `Serialize` implementation (default semantics).
fn write_json_value<T: Serialize + ?Sized>(buf: &mut Buffer, v: &T) -> NorthwardResult<()> {
    serde_json::to_writer(buf, v).map_err(buffer::serialization)
}

/// Build the device-level prefix bytes into `buf`.
///
/// Writes: `{"<device>":[`
fn build_device_prefix(buf: &mut Buffer, device_name: &str) -> NorthwardResult<()> {
    buf.clear();
    buf.push(b'{')?;
    write_json_str(buf, device_name)?;
    buf.extend_from_slice(TEL_ARRAY_OPEN)?;
    Ok(())
}

/// Build attributes prefix bytes into `buf`.
///
/// Writes: `{"<device>":{`
fn build_attributes_prefix(buf: &mut Buffer, device_name: &str) -> NorthwardResult<()> {
    buf.clear();
    buf.push(b'{')?;
    write_json_str(buf, device_name)?;
    buf.extend_from_slice(ATTRIBUTES_AFTER_DEVICE)?;
    Ok(())
}

/// Incremental chunker for ThingsBoard gateway telemetry payloads with per-point
/// source timestamp support.
///
/// # TB Gateway API format
/// ```json
/// { "<device>": [
///   {"ts": 1483228800000, "values": {"temp": 22.5, "humidity": 80}},
///   {"ts": 1483228801000, "values": {"pressure": 101.3}}
/// ] }
/// ```
///
/// Points with the same effective `ts` are grouped into the same `{"ts":..., "values":{...}}`
/// entry. When the ts changes (or a chunk needs to be flushed due to size), the current
/// entry is closed and a new one opened.
///
/// # Guarantees
/// - Every returned chunk is `<= max_payload_bytes`.
/// - Per-point order is preserved within each ts group.
pub struct TelemetryChunker {
    max_payload_bytes: usize,
    /// Device-level prefix: `{"<device>":[`
    device_prefix: Buffer,
    /// Current payload being built.
    payload: Buffer,
    /// Scratch buffers for key/value serialization.
    scratch_key: Buffer,
    scratch_val: Buffer,
    /// Timestamp of the nonempty open entry, absent for a new chunk.
    current_ts: Option<i64>,
}

impl TelemetryChunker {
    /// Create a new telemetry chunker.
    ///
    /// # Arguments
    /// - `device_name`: sub-device name in TB gateway API.
    /// - `max_payload_bytes`: hard cap for the serialized JSON bytes.
    pub fn new(
        original: &ByteBudget,
        device_name: &str,
        max_payload_bytes: usize,
    ) -> NorthwardResult<Self> {
        validate_limit(max_payload_bytes)?;
        let mut device_prefix = Buffer::new(original, max_payload_bytes)?;
        build_device_prefix(&mut device_prefix, device_name)?;

        let overhead = device_prefix.len()
            + TEL_ENTRY_OPEN.len()
            + 1
            + TEL_VALUES_OPEN.len()
            + TEL_ENTRY_CLOSE.len()
            + TEL_SUFFIX.len();
        if overhead > max_payload_bytes {
            return Err(NorthwardError::ConfigurationError {
                message: format!(
                    "communication.max_payload_bytes too small: minimum overhead ({overhead}) > {max_payload_bytes}",
                ),
            });
        }

        let mut payload = Buffer::new(original, max_payload_bytes)?;
        payload.extend_from_slice(&device_prefix)?;

        Ok(Self {
            max_payload_bytes,
            device_prefix,
            payload,
            scratch_key: Buffer::new(original, max_payload_bytes)?,
            scratch_val: Buffer::new(original, max_payload_bytes)?,
            current_ts: None,
        })
    }

    /// Push one key/value pair with a per-point timestamp.
    ///
    /// `ts_ms` is the effective timestamp for this point. Points with the same `ts_ms`
    /// are grouped into the same `{"ts":..., "values":{...}}` entry.
    ///
    /// Returns `Some(chunk_bytes)` when the current chunk was flushed due to size limit.
    pub fn push<T: Serialize + ?Sized>(
        &mut self,
        key: &str,
        value: &T,
        ts_ms: i64,
    ) -> NorthwardResult<Option<Bytes>> {
        self.scratch_key.clear();
        self.scratch_val.clear();
        write_json_str(&mut self.scratch_key, key)?;
        write_json_value(&mut self.scratch_val, value)?;

        let digits = ts_ms.unsigned_abs().checked_ilog10().unwrap_or(0) as usize + 1;
        let timestamp_bytes = digits + usize::from(ts_ms < 0);
        let entry_start = TEL_ENTRY_OPEN.len() + timestamp_bytes + TEL_VALUES_OPEN.len();
        let item = self.scratch_key.len() + 1 + self.scratch_val.len();
        let close = TEL_ENTRY_CLOSE.len() + TEL_SUFFIX.len();
        let fresh = self.device_prefix.len() + entry_start + item + close;
        if fresh > self.max_payload_bytes {
            return Err(NorthwardError::SerializationError {
                reason: format!("ThingsBoard sample '{key}' requires {fresh} bytes, exceeding max_payload_bytes={}", self.max_payload_bytes),
            });
        }
        let framing = match self.current_ts {
            Some(current) if current == ts_ms => 1,
            Some(_) => TEL_ENTRY_CLOSE.len() + 1 + entry_start,
            None => entry_start,
        };
        let combined = self.payload.len() + framing + item + close;
        let previous = if combined <= self.max_payload_bytes {
            self.payload.reserve_to(combined)?;
            None
        } else {
            // Charge both frames before taking ownership of the current chunk.
            let mut next = Buffer::new(self.payload.original(), self.max_payload_bytes)?;
            next.reserve_to(fresh)?;
            next.extend_from_slice(&self.device_prefix)?;
            self.payload.extend_from_slice(TEL_ENTRY_CLOSE)?;
            self.payload.extend_from_slice(TEL_SUFFIX)?;
            self.current_ts = None;
            Some(std::mem::replace(&mut self.payload, next).freeze())
        };
        if self.current_ts == Some(ts_ms) {
            self.payload.push(b',')?;
        } else {
            if self.current_ts.is_some() {
                self.payload.extend_from_slice(TEL_ENTRY_CLOSE)?;
                self.payload.push(b',')?;
            }
            self.payload.extend_from_slice(TEL_ENTRY_OPEN)?;
            write!(self.payload, "{ts_ms}").map_err(buffer::serialization_io)?;
            self.payload.extend_from_slice(TEL_VALUES_OPEN)?;
        }
        self.payload.extend_from_slice(&self.scratch_key)?;
        self.payload.push(b':')?;
        self.payload.extend_from_slice(&self.scratch_val)?;
        self.current_ts = Some(ts_ms);
        Ok(previous)
    }

    /// Finish the current chunk (if any ts-group entries exist).
    pub fn finish(mut self) -> NorthwardResult<Option<Bytes>> {
        if self.current_ts.is_none() {
            return Ok(None);
        }
        self.payload.extend_from_slice(TEL_ENTRY_CLOSE)?;
        self.payload.extend_from_slice(TEL_SUFFIX)?;
        Ok(Some(self.payload.freeze()))
    }
}

/// Incremental chunker for ThingsBoard gateway attributes payloads.
///
/// It guarantees that every returned chunk is `<= max_payload_bytes`.
pub struct AttributesChunker {
    max_payload_bytes: usize,
    prefix: Buffer,
    payload: Buffer,
    scratch_key: Buffer,
    scratch_val: Buffer,
    wrote_any: bool,
}

impl AttributesChunker {
    /// Create a new attributes chunker.
    pub fn new(
        original: &ByteBudget,
        device_name: &str,
        max_payload_bytes: usize,
    ) -> NorthwardResult<Self> {
        validate_limit(max_payload_bytes)?;
        let mut prefix = Buffer::new(original, max_payload_bytes)?;
        build_attributes_prefix(&mut prefix, device_name)?;

        if prefix.len() + ATTRIBUTES_SUFFIX.len() > max_payload_bytes {
            return Err(NorthwardError::ConfigurationError {
                message: format!(
                    "communication.max_payload_bytes too small: prefix({})+suffix({}) > {}",
                    prefix.len(),
                    ATTRIBUTES_SUFFIX.len(),
                    max_payload_bytes
                ),
            });
        }

        let mut payload = Buffer::new(original, max_payload_bytes)?;
        payload.extend_from_slice(&prefix)?;

        Ok(Self {
            max_payload_bytes,
            prefix,
            payload,
            scratch_key: Buffer::new(original, max_payload_bytes)?,
            scratch_val: Buffer::new(original, max_payload_bytes)?,
            wrote_any: false,
        })
    }

    /// Push one key/value pair. Returns `Some(chunk_bytes)` when a flush happened.
    pub fn push<T: Serialize + ?Sized>(
        &mut self,
        key: &str,
        value: &T,
    ) -> NorthwardResult<Option<Bytes>> {
        self.scratch_key.clear();
        self.scratch_val.clear();
        write_json_str(&mut self.scratch_key, key)?;
        write_json_value(&mut self.scratch_val, value)?;

        let comma_len = if self.wrote_any { 1 } else { 0 };
        let entry_len = comma_len + self.scratch_key.len() + 1 + self.scratch_val.len();

        if self.payload.len() + entry_len + ATTRIBUTES_SUFFIX.len() > self.max_payload_bytes {
            let flushed = if self.wrote_any {
                self.payload.extend_from_slice(ATTRIBUTES_SUFFIX)?;
                let next = Buffer::new(self.payload.original(), self.max_payload_bytes)?;
                let out = std::mem::replace(&mut self.payload, next).freeze();
                self.payload.extend_from_slice(&self.prefix)?;
                self.wrote_any = false;
                Some(out)
            } else {
                None
            };

            if self.payload.len() + entry_len + ATTRIBUTES_SUFFIX.len() > self.max_payload_bytes {
                return Err(NorthwardError::SerializationError {
                    reason: format!(
                        "ThingsBoard attribute sample '{key}' exceeds max_payload_bytes={}",
                        self.max_payload_bytes
                    ),
                });
            }

            if self.wrote_any {
                self.payload.push(b',')?;
            }
            self.payload.extend_from_slice(&self.scratch_key)?;
            self.payload.push(b':')?;
            self.payload.extend_from_slice(&self.scratch_val)?;
            self.wrote_any = true;
            return Ok(flushed);
        }

        if self.wrote_any {
            self.payload.push(b',')?;
        }
        self.payload.extend_from_slice(&self.scratch_key)?;
        self.payload.push(b':')?;
        self.payload.extend_from_slice(&self.scratch_val)?;
        self.wrote_any = true;
        Ok(None)
    }

    /// Finish the current chunk (if any).
    pub fn finish(mut self) -> NorthwardResult<Option<Bytes>> {
        if !self.wrote_any {
            return Ok(None);
        }
        self.payload.extend_from_slice(ATTRIBUTES_SUFFIX)?;
        Ok(Some(self.payload.freeze()))
    }
}

#[cfg(test)]
mod tests {
    use super::wire::Reply;
    use super::*;
    use ng_gateway_sdk::value::NGValue;
    use std::sync::Arc;

    #[test]
    fn telemetry_single_ts_group() {
        let mut c = TelemetryChunker::new(
            &ByteBudget::try_new(1024 * 1024).expect("test original budget"),
            "Device A",
            10 * 1024,
        )
        .unwrap();
        c.push("temperature", &NGValue::Int64(42), 1483228800000)
            .unwrap();
        c.push("humidity", &NGValue::Int64(80), 1483228800000)
            .unwrap();
        let bytes = c
            .finish()
            .expect("valid framed payload")
            .expect("nonempty payload");
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        let arr = parsed.get("Device A").unwrap().as_array().unwrap();
        assert_eq!(arr.len(), 1);
        let entry = arr[0].as_object().unwrap();
        assert_eq!(entry.get("ts").unwrap().as_i64().unwrap(), 1483228800000);
        let values = entry.get("values").unwrap().as_object().unwrap();
        assert_eq!(values.get("temperature").unwrap().as_str().unwrap(), "42");
        assert_eq!(values.get("humidity").unwrap().as_str().unwrap(), "80");
    }

    #[test]
    fn telemetry_multiple_ts_groups() {
        let mut c = TelemetryChunker::new(
            &ByteBudget::try_new(1024 * 1024).expect("test original budget"),
            "Device A",
            10 * 1024,
        )
        .unwrap();
        c.push("temp", &NGValue::Float64(22.5), 1000).unwrap();
        c.push("pressure", &NGValue::Float64(101.3), 2000).unwrap();
        c.push("humidity", &NGValue::Int64(80), 2000).unwrap();
        let bytes = c
            .finish()
            .expect("valid framed payload")
            .expect("nonempty payload");
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        let arr = parsed.get("Device A").unwrap().as_array().unwrap();
        assert_eq!(arr.len(), 2);

        assert_eq!(arr[0]["ts"].as_i64().unwrap(), 1000);
        assert!(arr[0]["values"]["temp"].as_f64().is_some());

        assert_eq!(arr[1]["ts"].as_i64().unwrap(), 2000);
        assert!(arr[1]["values"]["pressure"].as_f64().is_some());
        assert_eq!(arr[1]["values"]["humidity"].as_str().unwrap(), "80");
    }

    /// The wire byte count includes the actual signed timestamp and escaped names.
    #[test]
    fn telemetry_accepts_exact_json_limits_and_refuses_one_byte_short(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let device = "de\"vice";
        let key = "metric\n\"温";
        let value = "sample\\值";
        for ts in [1_700_000_000_000, 0, -1, i64::MIN, i64::MAX] {
            let expected = serde_json::to_vec(&serde_json::json!({
                (device): [{"ts": ts, "values": {(key): value}}]
            }))?;
            let mut exact = TelemetryChunker::new(&original, device, expected.len())?;
            assert!(exact.push(key, &value, ts)?.is_none());
            assert_eq!(
                exact.finish()?.ok_or("missing exact chunk")?.as_ref(),
                expected
            );
            let mut short = TelemetryChunker::new(&original, device, expected.len() - 1)?;
            assert!(matches!(
                short.push(key, &value, ts),
                Err(NorthwardError::SerializationError { .. })
            ));
            assert!(short.finish()?.is_none());
        }
        Ok(())
    }

    /// Refusing a new sample must leave every accepted entry and its budget intact.
    #[test]
    fn telemetry_preserves_the_current_chunk_on_oversize_and_rollover_pressure(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let baseline = original.used_bytes();
        let first = serde_json::to_vec(&serde_json::json!({
            "node": [{"ts": 10, "values": {"a": "first"}}]
        }))?;
        let second = serde_json::to_vec(&serde_json::json!({
            "node": [{"ts": -1, "values": {"b": "other"}}]
        }))?;
        assert_eq!(first.len(), second.len());
        let mut chunker = TelemetryChunker::new(&original, "node", first.len())?;
        assert!(chunker.push("a", &"first", 10)?.is_none());
        assert!(matches!(
            chunker.push("b", &"other!", -1),
            Err(NorthwardError::SerializationError { .. })
        ));
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("pressure admission failed")?;
        assert!(matches!(
            chunker.push("b", &"other", -1),
            Err(NorthwardError::MemoryAdmission { .. })
        ));
        drop(pressure);
        let previous = chunker
            .push("b", &"other", -1)?
            .ok_or("missing previous chunk")?;
        assert_eq!(previous.as_ref(), first);
        assert_eq!(
            chunker.finish()?.ok_or("missing second chunk")?.as_ref(),
            second
        );
        drop(previous);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn attributes_shape_matches_tb_gateway_api() {
        let mut c = AttributesChunker::new(
            &ByteBudget::try_new(1024 * 1024).expect("test original budget"),
            "Device A",
            10 * 1024,
        )
        .unwrap();
        c.push("attribute1", &NGValue::String(Arc::<str>::from("value1")))
            .unwrap();
        c.push("attribute2", &NGValue::Int64(42)).unwrap();
        let bytes = c
            .finish()
            .expect("valid framed payload")
            .expect("nonempty payload");
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        let obj = parsed.get("Device A").unwrap().as_object().unwrap();
        assert_eq!(obj.get("attribute1").unwrap().as_str().unwrap(), "value1");
        assert_eq!(obj.get("attribute2").unwrap().as_str().unwrap(), "42");
    }

    #[test]
    fn canonical_samples_keep_wide_type_and_decimal_value_in_thingsboard_json(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for value in [
            NGValue::Int64(i64::MIN),
            NGValue::UInt64(u64::MAX),
            NGValue::Int128(i128::MAX),
        ] {
            let sample = ng_gateway_sdk::sample::PointSample::observed(
                7,
                Arc::from("wide"),
                value,
                chrono::Utc::now(),
            );
            let mut chunker = TelemetryChunker::new(
                &ByteBudget::try_new(1024 * 1024).expect("test original budget"),
                "meter",
                4096,
            )?;
            assert!(chunker.push("wide", &sample, 0)?.is_none());
            let bytes = chunker.finish()?.ok_or("sample chunk missing")?;
            let json: serde_json::Value = serde_json::from_slice(&bytes)?;
            let restored: ng_gateway_sdk::sample::PointSample =
                serde_json::from_value(json["meter"][0]["values"]["wide"].clone())?;
            assert_eq!(restored, sample);
        }
        Ok(())
    }

    /// Refusal precedes serialization; the final native alias retains the original data charge.
    #[test]
    fn encoded_bytes_refuse_before_serialization_and_retain_original_credit_through_aliases(
    ) -> Result<(), Box<dyn std::error::Error>> {
        struct Observed<'a>(&'a std::cell::Cell<usize>);
        impl Serialize for Observed<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                self.0.set(self.0.get() + 1);
                serializer.serialize_str("native-owned")
            }
        }
        let original = ByteBudget::try_new(4096)?;
        let baseline = original.used_bytes();
        let seen = std::cell::Cell::new(0);
        let pressure = original
            .reserve(original.limit() - baseline)
            .ok_or("pressure admission")?;
        assert!(matches!(
            encode(&original, 256, &Observed(&seen)),
            Err(NorthwardError::MemoryAdmission {
                kind: std::io::ErrorKind::OutOfMemory
            })
        ));
        assert_eq!(seen.get(), 0);
        drop(pressure);
        let body = encode(&original, 256, &Observed(&seen))?;
        assert_eq!(seen.get(), 1);
        assert_eq!(&body[..], br#""native-owned""#);
        let held = original.used_bytes();
        assert!(held >= baseline + body.len());
        let alias = body.slice(1..4);
        let clone = body.clone();
        drop(body);
        drop(clone);
        assert_eq!(original.used_bytes(), held);
        assert_eq!(&alias[..], b"nat");
        drop(alias);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    /// Oversized prefix and sample data stop in bounded original-domain writers.
    #[test]
    fn oversized_prefix_and_sample_fail_without_expanding_past_the_payload_ceiling(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let baseline = original.used_bytes();
        assert!(matches!(
            TelemetryChunker::new(&original, &"x".repeat(512), 256),
            Err(NorthwardError::SerializationError { .. })
        ));
        assert_eq!(original.used_bytes(), baseline);
        let mut telemetry = TelemetryChunker::new(&original, "meter", 256)?;
        let held = original.used_bytes();
        assert!(matches!(
            telemetry.push("large", &"x".repeat(4096), 1),
            Err(NorthwardError::SerializationError { .. })
        ));
        assert_eq!(original.used_bytes(), held);
        drop(telemetry);
        assert_eq!(original.used_bytes(), baseline);
        let mut attributes = AttributesChunker::new(&original, "meter", 256)?;
        assert!(matches!(
            attributes.push("large", &"x".repeat(4096)),
            Err(NorthwardError::SerializationError { .. })
        ));
        drop(attributes);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    /// Borrowed RPC views preserve all original success, rejection and fallback wire shapes.
    #[test]
    fn borrowed_reply_views_preserve_platform_correlation_and_complete_json_results(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let baseline = original.used_bytes();
        let mut response = ng_gateway_sdk::northward::model::ClientRpcResponse::success(
            "2147483647".into(),
            ng_gateway_sdk::northward::types::TargetType::SubDevice,
            7,
            Some("device-a".into()),
            serde_json::json!({"operationId":"retained-operation", "state":"unknown", "wide":18446744073709551615u64}),
        );
        let body = encode(
            &original,
            8192,
            &Reply::SubDevice {
                device: "device-a",
                id: i64::from(i32::MAX),
                response: &response,
            },
        )?;
        let wire: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(
            wire,
            serde_json::json!({"device":"device-a","id":i32::MAX,"data":{"accepted":true,"operation":response.result}})
        );
        drop(body);
        let body = encode(&original, 8192, &Reply::Gateway(&response))?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body)?,
            response.result.clone().ok_or("result")?
        );
        drop(body);
        response.result = None;
        let body = encode(&original, 8192, &Reply::Gateway(&response))?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body)?,
            serde_json::json!({"success":true})
        );
        drop(body);
        response.error = Some("explicit rejection".into());
        let body = encode(&original, 8192, &Reply::Gateway(&response))?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body)?,
            serde_json::json!({"success":false,"error":"explicit rejection"})
        );
        drop(body);
        let body = encode(
            &original,
            8192,
            &Reply::SubDevice {
                device: "device-a",
                id: -7,
                response: &response,
            },
        )?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body)?,
            serde_json::json!({"device":"device-a","id":-7,"data":{"accepted":false,"error":"explicit rejection"}})
        );
        drop(body);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    /// A native writer growth refusal remains a typed admission error and can recover safely.
    #[test]
    fn encoded_growth_refusal_preserves_the_original_domain_and_recovers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(4096)?;
        let baseline = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - baseline - 64)
            .ok_or("growth pressure")?;
        let value = "x".repeat(128);
        assert!(matches!(
            encode(&original, 256, &value),
            Err(NorthwardError::MemoryAdmission {
                kind: std::io::ErrorKind::OutOfMemory
            })
        ));
        assert_eq!(original.used_bytes(), original.limit() - 64);
        drop(pressure);
        assert_eq!(original.used_bytes(), baseline);
        let output = encode(&original, 256, &value)?;
        assert_eq!(serde_json::from_slice::<String>(&output)?, value);
        drop(output);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
}
