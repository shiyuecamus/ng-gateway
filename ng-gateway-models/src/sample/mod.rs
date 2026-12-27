//! Source observations and gateway-owned freshness transitions.

use de::Error;
use serde_json::Value;
pub mod time;

use self::time::{DataTimestamp, ProtocolTimestamp, SourceTimeStatus};
use crate::value::{binary::BinaryValue, data_type::DataType, NGValue};
use chrono::{DateTime, Utc};
use serde::{
    de,
    ser::{Error as SerializeError, SerializeStruct},
    Deserialize, Deserializer, Serialize, Serializer,
};
use std::{
    alloc::Layout,
    any::Any,
    fmt::{Debug, Display, Formatter, Result as FmtResult},
    sync::Arc,
};

fn arc_bytes(length: usize) -> Option<usize> {
    Layout::new::<[usize; 2]>()
        .extend(Layout::array::<u8>(length).ok()?)
        .ok()
        .map(|(layout, _)| layout.pad_to_align().size())
}

/// Normalized validity supplied by the source protocol.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QualityValidity {
    /// The protocol did not provide a quality indication.
    #[default]
    Unknown,
    /// The source explicitly marked the observation valid.
    Good,
    /// The source marked the observation questionable.
    Questionable,
    /// The source marked the observation invalid.
    Invalid,
}

/// Unmodified protocol quality bits and their interpretation namespace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawQuality {
    /// Protocol defining the bit layout.
    pub protocol: Arc<str>,
    /// Original wire bytes; bit zero is the most significant bit of byte zero.
    pub bytes: Arc<[u8]>,
    /// Number of meaningful bits, excluding trailing low-order padding bits.
    pub bit_len: u16,
}

impl RawQuality {
    /// Account for both shared backings when a quality record is retained by itself.
    pub fn retained_heap_bytes(&self) -> Option<usize> {
        arc_bytes(self.protocol.len())?.checked_add(arc_bytes(self.bytes.len())?)
    }
}

/// Source validity, independent of connection freshness.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceQuality {
    /// Normalized source validity.
    pub validity: QualityValidity,
    /// Original protocol quality, when available.
    pub raw: Option<RawQuality>,
    /// Source test/simulation state when the protocol establishes it; absent remains unknown.
    pub test: Option<bool>,
}

/// Whether a sample represents the current source state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Freshness {
    /// No source observation has been received.
    #[default]
    Unknown,
    /// A current observation has been received.
    Current,
    /// A new connection or model is establishing its baseline.
    Recovering,
    /// The observation has exceeded its freshness boundary.
    Stale,
}

/// Quality of the source clock, without replacing its timestamp.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimeQuality {
    /// Protocol time validity, independently of value validity and gateway freshness.
    pub validity: QualityValidity,
    /// The source reported a failed clock.
    pub clock_failure: Option<bool>,
    /// The source reported an unsynchronized clock.
    pub clock_not_synchronized: Option<bool>,
    /// Whether the source knows the leap-second offset.
    pub leap_seconds_known: Option<bool>,
    /// Source timezone seasonal flag, without inventing an absolute offset.
    pub summer_time: Option<bool>,
    /// The timestamp was replaced by an intermediate station when explicitly indicated.
    pub substituted: Option<bool>,
    /// Protocol-defined time accuracy indicator, if supplied.
    pub accuracy: Option<u8>,
    /// Unmodified protocol time-quality bits.
    pub raw: Option<RawQuality>,
}

/// Identity and generations used to fence obsolete observations.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SampleOrigin {
    /// Stable source binding identifier, when provided by the producer.
    pub source_id: Option<Arc<str>>,
    /// Configuration generation owning the source binding.
    #[serde(default, with = "epoch")]
    pub config_epoch: Option<u64>,
    /// Transport association generation.
    #[serde(default, with = "epoch")]
    pub session_epoch: Option<u64>,
    /// Source model or publisher generation within the association.
    #[serde(default, with = "epoch")]
    pub source_epoch: Option<u64>,
}

impl SampleOrigin {
    /// The source identifier is the only variable-size backing of this record.
    pub fn retained_heap_bytes(&self) -> Option<usize> {
        self.source_id
            .as_ref()
            .map_or(Some(0), |s| arc_bytes(s.len()))
    }
}

mod epoch {
    use de::Error;
    use serde::{de, Deserialize, Deserializer, Serialize, Serializer};

    struct Decimal(u64);

    impl Serialize for Decimal {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.collect_str(&self.0)
        }
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Encoded {
        Decimal(String),
        Legacy(u64),
    }

    pub(super) fn serialize<S: Serializer>(
        epoch: &Option<u64>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        epoch.map(Decimal).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<u64>, D::Error> {
        match Option::<Encoded>::deserialize(deserializer)? {
            None => Ok(None),
            Some(Encoded::Legacy(value)) => Ok(Some(value)),
            Some(Encoded::Decimal(text)) => {
                let value: u64 = text.parse().map_err(Error::custom)?;
                if text != value.to_string() {
                    return Err(Error::custom("sample epoch must be canonical decimal text"));
                }
                Ok(Some(value))
            }
        }
    }
}

/// What caused this sample update.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SampleUpdateKind {
    /// A source observation, including a source quality-only change.
    Observation,
    /// A gateway freshness transition without a new source observation.
    Freshness,
}

/// Optional reference-counted physical memory owner attached to an exported [`PointSample`].
///
/// Preserves last-holder physical billing for retained long strings and cold metadata after
/// the originating state page has been superseded or dropped, without affecting equality or
/// wire serialization.
#[derive(Clone, Default)]
pub struct RetainedBacking(Option<Arc<dyn Any + Send + Sync>>);

impl RetainedBacking {
    /// Wrap a reference-counted backing owner (e.g. a physical `ByteLease` holder).
    pub fn from_owner(owner: Arc<dyn Any + Send + Sync>) -> Self {
        Self(Some(owner))
    }
}

impl Debug for RetainedBacking {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_tuple("RetainedBacking")
            .field(&self.0.is_some())
            .finish()
    }
}

impl PartialEq for RetainedBacking {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for RetainedBacking {}

/// A complete point state with independent source and gateway semantics.
#[derive(Clone, Debug, PartialEq)]
pub struct PointSample {
    /// Stable point identifier.
    pub point_id: i32,
    /// Point key within its device.
    pub point_key: Arc<str>,
    /// Last observed value; absent before initialization or when unavailable.
    pub value: Option<NGValue>,
    /// Exact logical value type used to preserve integer widths in JSON.
    pub value_type: Option<DataType>,
    /// Source quality, never synthesized from gateway connectivity.
    pub source_quality: SourceQuality,
    /// Gateway freshness of the last observation.
    pub freshness: Freshness,
    /// Timestamp generated by the source, if explicitly supplied.
    pub source_time: Option<DateTime<Utc>>,
    /// Why the source timestamp is present or unavailable.
    pub source_time_status: SourceTimeStatus,
    /// Source-clock quality accompanying `source_time`.
    pub time_quality: Option<TimeQuality>,
    /// Typed protocol-level clock evidence, distinct from per-point source time.
    pub protocol_time: Option<ProtocolTimestamp>,
    /// Time the gateway received the source observation.
    pub received_time: Option<DateTime<Utc>>,
    /// Gateway publication time of the last semantic state change.
    /// Producers initialize this from reception; the host stamps changed state on admission.
    pub state_changed_at: DateTime<Utc>,
    /// Producer binding and generations.
    pub origin: SampleOrigin,
    /// Whether this update originated at the source or in the gateway.
    pub update_kind: SampleUpdateKind,
    /// Optional retained backing owner keeping physical budget leases live until last drop.
    pub retained_backing: RetainedBacking,
}

impl PointSample {
    /// Bound every immutable backing retained by a complete sample alias.
    /// Unlike a pending collection projection, this includes the canonical key
    /// and value. Shared fields are conservatively counted independently.
    pub fn retained_heap_bytes(&self) -> Option<usize> {
        let mut total = arc_bytes(self.point_key.len())?.checked_add(
            self.value
                .as_ref()
                .map_or(Some(0), NGValue::retained_heap_bytes)?,
        )?;
        total = total.checked_add(self.origin.retained_heap_bytes()?)?;
        for raw in [
            self.source_quality.raw.as_ref(),
            self.time_quality
                .as_ref()
                .and_then(|quality| quality.raw.as_ref()),
        ]
        .into_iter()
        .flatten()
        {
            total = total.checked_add(raw.retained_heap_bytes()?)?;
        }
        Some(total)
    }

    /// Create an observation without inventing source quality or source time.
    pub fn observed(
        point_id: i32,
        point_key: Arc<str>,
        value: NGValue,
        received_time: DateTime<Utc>,
    ) -> Self {
        Self {
            point_id,
            point_key,
            value_type: Some(value.data_type()),
            value: Some(value),
            source_quality: SourceQuality::default(),
            freshness: Freshness::Current,
            source_time: None,
            source_time_status: SourceTimeStatus::NotProvided,
            time_quality: None,
            protocol_time: None,
            received_time: Some(received_time),
            state_changed_at: received_time,
            origin: SampleOrigin::default(),
            update_kind: SampleUpdateKind::Observation,
            retained_backing: RetainedBacking::default(),
        }
    }

    /// Create a point state for which no source value has been observed.
    pub fn uninitialized(point_id: i32, point_key: Arc<str>, now: DateTime<Utc>) -> Self {
        Self {
            point_id,
            point_key,
            value: None,
            value_type: None,
            source_quality: SourceQuality::default(),
            freshness: Freshness::Unknown,
            source_time: None,
            source_time_status: SourceTimeStatus::NotObserved,
            time_quality: None,
            protocol_time: None,
            received_time: None,
            state_changed_at: now,
            origin: SampleOrigin::default(),
            update_kind: SampleUpdateKind::Freshness,
            retained_backing: RetainedBacking::default(),
        }
    }

    /// Attach an explicitly supplied source timestamp without synthesizing one.
    pub fn with_source_time(mut self, source_time: Option<DateTime<Utc>>) -> Self {
        self.source_time = source_time;
        self.source_time_status = if source_time.is_some() {
            SourceTimeStatus::Provided
        } else {
            SourceTimeStatus::NotProvided
        };
        self
    }

    /// Create a freshness transition while preserving all source evidence.
    pub fn with_freshness(&self, freshness: Freshness, changed_at: DateTime<Utc>) -> Self {
        let mut sample = self.clone();
        if sample.freshness == freshness {
            return sample;
        }
        sample.freshness = freshness;
        sample.state_changed_at = changed_at;
        sample.update_kind = SampleUpdateKind::Freshness;
        sample
    }

    /// Compare state semantics independently of receipt and publication timing.
    ///
    /// Floating-point observations compare IEEE-754 bits: identical NaN payloads
    /// are stable, and positive and negative zero remain distinct observations.
    pub fn has_same_state(&self, other: &Self) -> bool {
        self.point_id == other.point_id
            && self.point_key == other.point_key
            && self.has_same_value(other.value.as_ref())
            && self.value_type == other.value_type
            && self.source_quality == other.source_quality
            && self.freshness == other.freshness
            && self.source_time == other.source_time
            && self.source_time_status == other.source_time_status
            && self.time_quality == other.time_quality
            && self.origin == other.origin
    }

    /// Compare observational values using exact float bits, including stable NaN payloads.
    pub fn has_same_value(&self, other: Option<&NGValue>) -> bool {
        match (self.value.as_ref(), other) {
            (Some(NGValue::Float32(left)), Some(NGValue::Float32(right))) => {
                left.to_bits() == right.to_bits()
            }
            (Some(NGValue::Float64(left)), Some(NGValue::Float64(right))) => {
                left.to_bits() == right.to_bits()
            }
            (left, right) => left == right,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Freshness, PointSample, QualityValidity, SampleUpdateKind, TimeQuality};
    use crate::{
        sample::time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus},
        value::{binary::BinaryValue, data_type::DataType, NGValue},
    };
    use chrono::{DateTime, Duration, Utc};
    use serde_json::{Error, Value};
    use std::{error::Error as StdError, sync::Arc};

    #[test]
    fn typed_json_round_trip_preserves_wide_integers_and_strings() -> Result<(), Error> {
        for value in [
            NGValue::Int64(i64::MIN),
            NGValue::Int64(i64::MAX),
            NGValue::UInt64(u64::MAX),
            NGValue::UInt64(9_007_199_254_740_993),
            NGValue::Int128(i128::MIN),
            NGValue::Int128(i128::MAX),
            NGValue::Binary(BinaryValue::from(&[0, 1, 255])),
            NGValue::String(Arc::from("170141183460469231731687303715884105727")),
        ] {
            let sample =
                PointSample::observed(1, Arc::from("value"), value, DateTime::<Utc>::UNIX_EPOCH);
            let json = serde_json::to_value(&sample)?;
            let decoded: PointSample = serde_json::from_value(json)?;
            assert_eq!(sample, decoded);
        }
        let sample = PointSample::observed(
            1,
            Arc::from("value"),
            NGValue::Int128(1),
            DateTime::<Utc>::UNIX_EPOCH,
        );
        assert_eq!(sample.value_type, Some(DataType::Int128));
        for kind in [DataType::Int64, DataType::UInt64, DataType::Int128] {
            let mut invalid = serde_json::to_value(&sample)?;
            invalid["valueType"] = serde_json::to_value(kind)?;
            invalid["value"] = serde_json::json!(9_007_199_254_740_993_u64);
            assert!(serde_json::from_value::<PointSample>(invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn non_finite_samples_round_trip_exact_ieee_bits_without_allowing_downlink_objects(
    ) -> Result<(), Error> {
        let now = DateTime::<Utc>::UNIX_EPOCH;
        for value in [
            NGValue::Float32(f32::from_bits(0x7fc01234)),
            NGValue::Float32(f32::INFINITY),
            NGValue::Float32(f32::NEG_INFINITY),
            NGValue::Float64(f64::from_bits(0x7ff8000000001234)),
            NGValue::Float64(f64::INFINITY),
            NGValue::Float64(f64::NEG_INFINITY),
            NGValue::Float64(-0.0),
            NGValue::Float64(1.25),
        ] {
            let sample = PointSample::observed(1, Arc::from("value"), value, now);
            let json = serde_json::to_value(&sample)?;
            let decoded: PointSample = serde_json::from_value(json.clone())?;
            assert!(sample.has_same_state(&decoded));
            if json["value"].is_object() {
                assert!(NGValue::try_from_json_scalar(
                    sample.value_type.expect("initialized sample type"),
                    &json["value"]
                )
                .is_none());
            }
        }
        let positive = PointSample::observed(1, Arc::from("value"), NGValue::Float64(0.0), now);
        let negative = PointSample::observed(1, Arc::from("value"), NGValue::Float64(-0.0), now);
        assert!(!positive.has_same_state(&negative));
        Ok(())
    }

    #[test]
    fn sample_json_preserves_bits() -> Result<(), Box<dyn StdError>> {
        let now = DateTime::<Utc>::UNIX_EPOCH;
        let values = [
            NGValue::Float32(f32::from_bits(0x8000_0001)),
            NGValue::Float64(f64::from_bits(0x20fd_5db4_3a77_6693)),
            NGValue::Float64(-0.0),
            NGValue::Float64(f64::from_bits(0x7ff8_0000_0023_4567)),
        ];
        for value in values {
            let sample = PointSample::observed(1, Arc::from("value"), value, now);
            let bytes = serde_json::to_vec(&sample)?;
            let decoded: PointSample = serde_json::from_slice(&bytes)?;
            assert!(
                sample.has_same_state(&decoded),
                "sample differs after JSON byte round trip"
            );
        }
        Ok(())
    }

    #[test]
    fn quality_changes_sample_state() {
        let mut good = PointSample::observed(
            1,
            Arc::from("position"),
            NGValue::Boolean(true),
            DateTime::<Utc>::UNIX_EPOCH,
        );
        good.source_quality.validity = QualityValidity::Good;
        let mut invalid = good.clone();
        invalid.source_quality.validity = QualityValidity::Invalid;
        assert!(!good.has_same_state(&invalid));
    }

    /// An observation without a reception instant cannot masquerade as newly collected data.
    #[test]
    fn observation_requires_reception_time() -> Result<(), Box<dyn StdError>> {
        let sample = PointSample::observed(
            1,
            Arc::from("value"),
            NGValue::Boolean(true),
            DateTime::<Utc>::UNIX_EPOCH,
        );
        let mut wire = serde_json::to_value(&sample)?;
        wire["receivedTime"] = Value::Null;
        assert!(serde_json::from_value::<PointSample>(wire).is_err());
        Ok(())
    }

    /// Source Test and unknown clock facts survive wire round-trip and independently change state.
    #[test]
    fn test_and_nullable_time_facts_round_trip_without_inventing_false(
    ) -> Result<(), Box<dyn StdError>> {
        let mut sample = PointSample::observed(
            1,
            Arc::from("value"),
            NGValue::Boolean(true),
            DateTime::<Utc>::UNIX_EPOCH,
        );
        sample.source_quality.test = Some(true);
        sample.time_quality = Some(TimeQuality {
            validity: QualityValidity::Invalid,
            clock_failure: None,
            clock_not_synchronized: None,
            leap_seconds_known: None,
            summer_time: Some(true),
            substituted: Some(true),
            accuracy: None,
            raw: None,
        });
        let wire = serde_json::to_value(&sample)?;
        assert_eq!(wire["sourceQuality"]["test"], true);
        assert!(wire["timeQuality"]["clockFailure"].is_null());
        assert_eq!(wire["timeQuality"]["validity"], "invalid");
        assert_eq!(serde_json::from_value::<PointSample>(wire)?, sample);
        let mut ordinary = sample.clone();
        ordinary.source_quality.test = Some(false);
        assert!(!sample.has_same_state(&ordinary));
        Ok(())
    }

    #[test]
    fn freshness_preserves_source_evidence() {
        let now = DateTime::<Utc>::UNIX_EPOCH;
        let observed = PointSample::observed(1, Arc::from("position"), NGValue::Boolean(true), now);
        let stale = observed.with_freshness(Freshness::Stale, now + Duration::seconds(1));
        assert_eq!(stale.source_time, None);
        assert_eq!(stale.received_time, Some(now));
        assert_eq!(stale.source_quality.validity, QualityValidity::Unknown);
        assert_eq!(stale.update_kind, SampleUpdateKind::Freshness);
        assert!(!observed.has_same_state(&stale));
        assert_eq!(
            stale,
            stale.with_freshness(Freshness::Stale, now + Duration::seconds(2))
        );
        let mut received_again = observed.clone();
        received_again.received_time = Some(now + Duration::seconds(3));
        received_again.protocol_time = Some(ProtocolTimestamp {
            kind: ProtocolTimeKind::ReportCreated,
            time: now + Duration::seconds(3),
        });
        assert!(observed.has_same_state(&received_again));
        received_again.source_time = Some(now);
        received_again.source_time_status = SourceTimeStatus::Provided;
        assert!(!observed.has_same_state(&received_again));
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WirePointSample {
    /// Stable point identifier.
    point_id: i32,
    /// Point key within its device.
    point_key: Arc<str>,
    /// Last observed value; absent before initialization or when unavailable.
    value: Option<Value>,
    /// Exact logical value type used to preserve integer widths in JSON.
    value_type: Option<DataType>,
    /// Source quality, never synthesized from gateway connectivity.
    source_quality: SourceQuality,
    /// Gateway freshness of the last observation.
    freshness: Freshness,
    /// Timestamp generated by the source, if explicitly supplied.
    source_time: Option<DateTime<Utc>>,
    /// Explicit availability of the source time.
    source_time_status: SourceTimeStatus,
    /// Derived data time with provenance, verified against the original clocks.
    data_time: Option<DataTimestamp>,
    /// Source-clock quality accompanying `source_time`.
    time_quality: Option<TimeQuality>,
    /// Protocol-level clock evidence.
    protocol_time: Option<ProtocolTimestamp>,
    /// Time the gateway received the source observation.
    received_time: Option<DateTime<Utc>>,
    /// Gateway publication time of the last semantic state change.
    state_changed_at: DateTime<Utc>,
    /// Producer binding and generations.
    origin: SampleOrigin,
    /// Whether this update originated at the source or in the gateway.
    update_kind: SampleUpdateKind,
}

impl<'de> Deserialize<'de> for PointSample {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = WirePointSample::deserialize(deserializer)?;
        let value = match (&wire.value, wire.value_type) {
            (
                Some(Value::Object(object)),
                Some(data_type @ (DataType::Float32 | DataType::Float64)),
            ) => {
                if object.len() != 1 {
                    return Err(Error::custom(
                        "non-finite sample encoding has unknown fields",
                    ));
                }
                let bits = object
                    .get("ieee754Bits")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Error::custom("non-finite sample requires ieee754Bits"))?;
                Some(match data_type {
                    DataType::Float32 if bits.len() == 8 => {
                        let value =
                            f32::from_bits(u32::from_str_radix(bits, 16).map_err(Error::custom)?);
                        if value.is_finite() {
                            return Err(Error::custom("finite samples must use JSON numbers"));
                        }
                        NGValue::Float32(value)
                    }
                    DataType::Float64 if bits.len() == 16 => {
                        let value =
                            f64::from_bits(u64::from_str_radix(bits, 16).map_err(Error::custom)?);
                        if value.is_finite() {
                            return Err(Error::custom("finite samples must use JSON numbers"));
                        }
                        NGValue::Float64(value)
                    }
                    _ => return Err(Error::custom("IEEE-754 width does not match valueType")),
                })
            }
            (Some(Value::String(text)), Some(DataType::Timestamp)) => {
                let timestamp: i64 = text.parse().map_err(Error::custom)?;
                if text.as_str() != timestamp.to_string() {
                    return Err(Error::custom(
                        "sample timestamp must be canonical decimal text",
                    ));
                }
                Some(NGValue::Timestamp(timestamp))
            }
            (Some(json), Some(DataType::Binary)) => {
                let encoded = json
                    .as_str()
                    .ok_or_else(|| Error::custom("binary sample must be a hex string"))?;
                Some(NGValue::Binary(BinaryValue::from(
                    hex::decode(encoded).map_err(Error::custom)?,
                )))
            }
            (Some(json), Some(data_type)) => Some(
                NGValue::try_from_json_scalar(data_type, json)
                    .ok_or_else(|| Error::custom("sample value does not match value_type"))?,
            ),
            (None, None) => None,
            _ => {
                return Err(Error::custom(
                    "sample value and value_type must both be present or absent",
                ))
            }
        };
        let sample = Self {
            point_id: wire.point_id,
            point_key: wire.point_key,
            value,
            value_type: wire.value_type,
            source_quality: wire.source_quality,
            freshness: wire.freshness,
            source_time: wire.source_time,
            source_time_status: wire.source_time_status,
            time_quality: wire.time_quality,
            protocol_time: wire.protocol_time,
            received_time: wire.received_time,
            state_changed_at: wire.state_changed_at,
            origin: wire.origin,
            update_kind: wire.update_kind,
            retained_backing: RetainedBacking::default(),
        };
        sample.validate_time().map_err(Error::custom)?;
        if wire.data_time != sample.data_time() {
            return Err(Error::custom(
                "derived data time differs from original clock evidence",
            ));
        }
        Ok(sample)
    }
}

/// Borrowed wire projection includes derived time provenance without duplicating stored state.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SampleWireRef<'a> {
    point_id: i32,
    point_key: &'a str,
    value: SampleValue<'a>,
    value_type: Option<DataType>,
    source_quality: &'a SourceQuality,
    freshness: Freshness,
    source_time: Option<DateTime<Utc>>,
    source_time_status: SourceTimeStatus,
    time_quality: &'a Option<TimeQuality>,
    protocol_time: Option<ProtocolTimestamp>,
    received_time: Option<DateTime<Utc>>,
    state_changed_at: DateTime<Utc>,
    data_time: Option<DataTimestamp>,
    origin: &'a SampleOrigin,
    update_kind: SampleUpdateKind,
}

impl Serialize for PointSample {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.validate_time().map_err(SerializeError::custom)?;
        SampleWireRef {
            point_id: self.point_id,
            point_key: &self.point_key,
            value: SampleValue::new(&self.value, "ieee754Bits"),
            value_type: self.value_type,
            source_quality: &self.source_quality,
            freshness: self.freshness,
            source_time: self.source_time,
            source_time_status: self.source_time_status,
            time_quality: &self.time_quality,
            protocol_time: self.protocol_time,
            received_time: self.received_time,
            state_changed_at: self.state_changed_at,
            data_time: self.data_time(),
            origin: &self.origin,
            update_kind: self.update_kind,
        }
        .serialize(serializer)
    }
}

/// Fixed-width observational bits stream into the existing JSON string writer.
enum SampleFloatBits {
    Float32(u32),
    Float64(u64),
}

impl Display for SampleFloatBits {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        match self {
            Self::Float32(bits) => write!(formatter, "{bits:08x}"),
            Self::Float64(bits) => write!(formatter, "{bits:016x}"),
        }
    }
}

impl Serialize for SampleFloatBits {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// Borrow an observational value and preserve its width and exact float bits on the wire.
pub struct SampleValue<'a> {
    value: &'a Option<NGValue>,
    bits_field: &'static str,
}

impl<'a> SampleValue<'a> {
    /// Select the field name used by this wire contract for non-finite IEEE-754 bits.
    pub fn new(value: &'a Option<NGValue>, bits_field: &'static str) -> Self {
        Self { value, bits_field }
    }
}

impl Serialize for SampleValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(NGValue::Timestamp(timestamp)) = self.value {
            return serializer.collect_str(timestamp);
        }
        let bits = match self.value {
            Some(NGValue::Float32(value)) if !value.is_finite() => {
                Some(SampleFloatBits::Float32(value.to_bits()))
            }
            Some(NGValue::Float64(value)) if !value.is_finite() => {
                Some(SampleFloatBits::Float64(value.to_bits()))
            }
            _ => None,
        };
        if let Some(bits) = bits {
            let mut encoded = serializer.serialize_struct("Ieee754SampleValue", 1)?;
            encoded.serialize_field(self.bits_field, &bits)?;
            encoded.end()
        } else {
            self.value.serialize(serializer)
        }
    }
}
