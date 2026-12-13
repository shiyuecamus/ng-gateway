//! Bounded uplink payload configuration, borrowed render context, and pre-compiled encoding.

pub mod compiled;
#[cfg(ng_measurement)]
mod mapping_observer;
#[cfg(all(test, ng_measurement))]
#[path = "../../tests/unit/encoding_profile.rs"]
mod performance_profile;
mod properties;

use crate::{
    codec::{rendering_metadata, EncodeError},
    mapping::{control::MappingControl, MappingLimits},
};
use chrono::{DateTime, Datelike, Timelike, Utc};
use ng_gateway_sdk::{
    delivery_view::{DeliveryView, SampleSliceView},
    northward::{model::MetadataText, runtime_api::NorthwardRuntimeApi},
    sdk,
};
use serde::{
    de::Error as DeserializeError, ser::SerializeMap, Deserialize, Deserializer, Serialize,
    Serializer,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    sync::Arc,
};

/// Bounded JSON output for a transport handoff, independent of native lifetime admission.
/// All format writers share this fallible byte ceiling; intermediate mapping trees have
/// their separate execution/admission responsibility.
pub struct PayloadBuffer {
    /// Actual serialized output; no full temporary JSON byte vector is produced first.
    bytes: Vec<u8>,
    /// Hard output ceiling supplied by the delivery or protocol owner.
    limit: usize,
}

impl PayloadBuffer {
    /// Start without allocation; every growth is checked before calling the allocator.
    pub fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }

    /// Shrink the underlying `Vec` to its exact written length and return the owned bytes.
    pub fn into_exact_vec(mut self) -> Vec<u8> {
        self.bytes.shrink_to_fit();
        self.bytes
    }

    /// Current allocated backing capacity of the internal vector.
    pub fn capacity(&self) -> usize {
        self.bytes.capacity()
    }
}

impl AsRef<[u8]> for PayloadBuffer {
    /// Borrow only initialized serialized bytes.
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl From<PayloadBuffer> for Vec<u8> {
    /// Move the same transport backing without cloning it.
    fn from(output: PayloadBuffer) -> Self {
        output.bytes
    }
}

impl Write for PayloadBuffer {
    /// Enforce the wire ceiling before growing or copying any incoming output chunk.
    fn write(&mut self, value: &[u8]) -> StdResult<usize> {
        let required = self
            .bytes
            .len()
            .checked_add(value.len())
            .filter(|length| *length <= self.limit)
            .ok_or_else(|| {
                IoError::new(
                    StdErrorKind::FileTooLarge,
                    "encoded uplink exceeds configured payload ceiling",
                )
            })?;
        if required > self.bytes.capacity() {
            let capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(64)
                .max(required)
                .min(self.limit);
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(|_| StdErrorKind::OutOfMemory)?;
            if self.bytes.capacity() > self.limit {
                return Err(StdErrorKind::OutOfMemory.into());
            }
        }
        self.bytes.extend_from_slice(value);
        Ok(value.len())
    }

    /// In-memory output has no buffered I/O to flush.
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

/// Declarative mapping configuration for `mapped_json`.
///
/// JSON shape:
/// - `{ "out.path": "<jmespath expr>", ... }`
pub type MappedJsonConfig = BTreeMap<String, String>;

/// Declarative uplink payload mode configured per event class.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum UplinkPayloadConfig {
    /// Serialize a stable envelope JSON (recommended default).
    #[default]
    EnvelopeJson,
    /// Telemetry/attributes optimized `{ts_ms, values:{k:sample}}`.
    Kv {
        /// Include configured point data type metadata on each entry.
        #[serde(rename = "includeMeta", default)]
        include_meta: bool,
    },
    /// Rows array friendly for lakes / TSDB ingestion.
    TimeseriesRows {
        /// Include configured point data type metadata on each row.
        #[serde(rename = "includeMeta", default)]
        include_meta: bool,
    },
    /// Declarative mapping: output a custom JSON object built from pre-compiled JMESPath expressions.
    MappedJson {
        /// Ordered output-path to JMESPath expression rules.
        config: MappedJsonConfig,
        /// Explicit whole-mapping resource limits.
        #[serde(default)]
        limits: MappingLimits,
    },
}

/// Uplink event class discriminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UplinkEventKind {
    /// Device connected lifecycle event.
    DeviceConnected,
    /// Device disconnected lifecycle event.
    DeviceDisconnected,
    /// Telemetry batch event.
    Telemetry,
    /// Scoped attributes batch event.
    Attributes,
}

impl UplinkEventKind {
    /// Stable snake_case wire string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            UplinkEventKind::DeviceConnected => "device_connected",
            UplinkEventKind::DeviceDisconnected => "device_disconnected",
            UplinkEventKind::Telemetry => "telemetry",
            UplinkEventKind::Attributes => "attributes",
        }
    }
}

impl Serialize for UplinkEventKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for UplinkEventKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "device_connected" => Ok(UplinkEventKind::DeviceConnected),
            "device_disconnected" => Ok(UplinkEventKind::DeviceDisconnected),
            "telemetry" => Ok(UplinkEventKind::Telemetry),
            "attributes" => Ok(UplinkEventKind::Attributes),
            other => Err(DeserializeError::custom(format!(
                "unknown event_kind: {other}"
            ))),
        }
    }
}

/// Borrowed render context for hot-path uplink processing.
#[derive(Debug, Clone)]
pub struct RenderContext<'a> {
    /// Application identifier.
    pub app_id: i32,
    /// Shared application name.
    pub app_name: Arc<str>,
    /// Shared plugin type string.
    pub plugin_type: Arc<str>,
    /// Uplink event kind.
    pub event_kind: UplinkEventKind,
    /// Batch timestamp.
    pub ts: DateTime<Utc>,
    /// Device identifier.
    pub device_id: i32,
    /// Borrowed device name slice.
    pub device_name: &'a str,
    /// Optional borrowed device type slice.
    pub device_type: Option<&'a str>,
    /// Optional channel name metadata text.
    pub channel_name: Option<MetadataText>,
    /// Original execution control, never serialized as business metadata.
    pub control: MappingControl,
}

/// Serialize the render context as flat template variables.
impl Serialize for RenderContext<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("app_id", &self.app_id.to_string())?;
        map.serialize_entry("app_name", self.app_name.as_ref())?;
        map.serialize_entry("plugin_type", self.plugin_type.as_ref())?;
        map.serialize_entry("event_kind", self.event_kind.as_str())?;
        map.serialize_entry("ts_ms", &self.ts.timestamp_millis().to_string())?;
        map.serialize_entry("ts_origin", "batch")?;
        map.serialize_entry("device_id", &self.device_id.to_string())?;
        map.serialize_entry("device_name", self.device_name)?;
        if let Some(dt) = self.device_type {
            map.serialize_entry("device_type", dt)?;
        }
        if let Some(ch) = &self.channel_name {
            map.serialize_entry("channel_name", ch.as_ref())?;
        }
        map.serialize_entry("yyyy", &format!("{:04}", self.ts.year()))?;
        map.serialize_entry("MM", &format!("{:02}", self.ts.month()))?;
        map.serialize_entry("dd", &format!("{:02}", self.ts.day()))?;
        map.serialize_entry("HH", &format!("{:02}", self.ts.hour()))?;
        map.end()
    }
}

/// Build a borrowed render context directly from a [`DeliveryView`].
pub fn build_context<'a>(
    app_id: i32,
    app_name: &Arc<str>,
    plugin_type: &Arc<str>,
    event_kind: UplinkEventKind,
    view: DeliveryView<'a>,
    runtime: &Arc<dyn NorthwardRuntimeApi>,
    control: MappingControl,
) -> Option<RenderContext<'a>> {
    match view {
        DeliveryView::DeviceConnected(d) => Some(RenderContext {
            app_id,
            app_name: Arc::clone(app_name),
            plugin_type: Arc::clone(plugin_type),
            event_kind,
            ts: Utc::now(),
            device_id: d.device_id,
            device_name: d.device_name,
            device_type: Some(d.device_type),
            channel_name: None,
            control,
        }),
        DeliveryView::DeviceDisconnected(d) => Some(RenderContext {
            app_id,
            app_name: Arc::clone(app_name),
            plugin_type: Arc::clone(plugin_type),
            event_kind,
            ts: Utc::now(),
            device_id: d.device_id,
            device_name: d.device_name,
            device_type: Some(d.device_type),
            channel_name: None,
            control,
        }),
        DeliveryView::Telemetry(t) => {
            let ch = t
                .values
                .get(0)
                .and_then(|pv| rendering_metadata(runtime.as_ref(), pv.point_id))
                .map(|m| m.channel_name.clone());
            Some(RenderContext {
                app_id,
                app_name: Arc::clone(app_name),
                plugin_type: Arc::clone(plugin_type),
                event_kind,
                ts: t.timestamp,
                device_id: t.device_id,
                device_name: t.device_name,
                device_type: None,
                channel_name: ch,
                control,
            })
        }
        DeliveryView::Attributes(a) => {
            let ch = a
                .first_sample()
                .and_then(|pv| rendering_metadata(runtime.as_ref(), pv.point_id))
                .map(|m| m.channel_name.clone());
            Some(RenderContext {
                app_id,
                app_name: Arc::clone(app_name),
                plugin_type: Arc::clone(plugin_type),
                event_kind,
                ts: a.timestamp,
                device_id: a.device_id,
                device_name: a.device_name,
                device_type: None,
                channel_name: ch,
                control,
            })
        }
        _ => None,
    }
}

/// Immutable canonical samples retained beside every user-defined state mapping.
#[derive(Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum CanonicalSamples<'a> {
    /// Telemetry point state for one device.
    Telemetry {
        device_id: i32,
        device_name: &'a str,
        values: SampleSliceView<'a>,
    },
    /// Attribute point state with the original scope retained.
    Attributes {
        device_id: i32,
        device_name: &'a str,
        client: SampleSliceView<'a>,
        shared: SampleSliceView<'a>,
        server: SampleSliceView<'a>,
    },
}

/// Breaking state-mapping envelope; user output never owns canonical metadata keys.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MappedSampleEnvelope<'a> {
    /// User mapping output, which may have any JSON shape.
    mapped: Value,
    /// Complete original samples and their scope.
    samples: CanonicalSamples<'a>,
    /// Canonical sample boot contract.
    sample_contract: &'static str,
}

pub(super) fn encode_mapped_output(
    mapped: Value,
    view: DeliveryView<'_>,
    output: &mut impl Write,
) -> Result<(), EncodeError> {
    let samples = match view {
        DeliveryView::Telemetry(data) => CanonicalSamples::Telemetry {
            device_id: data.device_id,
            device_name: data.device_name,
            values: data.values,
        },
        DeliveryView::Attributes(data) => CanonicalSamples::Attributes {
            device_id: data.device_id,
            device_name: data.device_name,
            client: data.client_attributes,
            shared: data.shared_attributes,
            server: data.server_attributes,
        },
        _ => return serde_json::to_writer(output, &mapped).map_err(EncodeError::Json),
    };
    serde_json::to_writer(
        output,
        &MappedSampleEnvelope {
            mapped,
            samples,
            sample_contract: sdk::SDK_BOOT_CONTRACT,
        },
    )
    .map_err(EncodeError::Json)
}

/// Caller-owned output remains live until the real writer returns, including control failure.
pub(super) struct ControlledWriter<'a, W: Write> {
    pub(super) output: &'a mut W,
    pub(super) control: &'a MappingControl,
}

impl<W: Write> Write for ControlledWriter<'_, W> {
    fn write(&mut self, value: &[u8]) -> StdResult<usize> {
        self.control.check_io()?;
        let written = self.output.write(value)?;
        self.control.check_io()?;
        Ok(written)
    }

    fn flush(&mut self) -> StdResult<()> {
        self.control.check_io()?;
        self.output.flush()
    }
}

#[cfg(test)]
mod sample_mapping_tests {
    use super::{
        compiled::{CompiledUplinkPayload, CompiledUplinkRoute, UplinkRouteSpec},
        encode_mapped_output, PayloadBuffer, UplinkEventKind, UplinkPayloadConfig,
    };
    use crate::mapping::{
        build_mapping_input,
        control::MappingControl,
        dependency::{RootFlags, SampleFilter},
        CompiledMappedJson, MappedJsonSpec, MappedRule, MappingLimits,
    };
    use chrono::Utc;
    use ng_gateway_models::{
        sample::{PointSample, QualityValidity, RawQuality},
        value::NGValue,
    };
    use ng_gateway_sdk::{
        admission::ByteBudget,
        delivery_view::DeliveryView,
        northward::{
            model::{AttributeData, TelemetryData},
            NorthwardData,
        },
    };
    use serde_json::Value;
    use std::{collections::BTreeMap, error::Error, sync::Arc};

    #[test]
    fn custom_mapping_cannot_replace_canonical_attribute_scope_or_quality(
    ) -> Result<(), Box<dyn Error>> {
        let mut sample = PointSample::observed(
            1,
            Arc::from("large"),
            NGValue::Int128(i128::MAX),
            Utc::now(),
        );
        sample.source_quality.validity = QualityValidity::Invalid;
        sample.source_quality.raw = Some(RawQuality {
            protocol: Arc::from("iec61850-quality"),
            bytes: Arc::from([0x40, 0x04]),
            bit_len: 14,
        });
        let mut attributes = AttributeData::new_client_attributes(1, "device", vec![sample]);
        attributes
            .shared_attributes
            .push(PointSample::uninitialized(
                2,
                Arc::from("shared"),
                Utc::now(),
            ));
        let data = NorthwardData::Attributes(attributes);
        let mut bytes = PayloadBuffer::new(16384);
        encode_mapped_output(
            serde_json::json!({"samples":"user-owned"}),
            DeliveryView::from_data(&data),
            &mut bytes,
        )?;
        let decoded: Value = serde_json::from_slice(bytes.as_ref())?;
        assert_eq!(decoded["mapped"]["samples"], "user-owned");
        assert_eq!(decoded["samples"]["kind"], "attributes");
        assert_eq!(
            decoded["samples"]["client"][0]["value"],
            i128::MAX.to_string()
        );
        assert_eq!(
            decoded["samples"]["client"][0]["sourceQuality"]["raw"]["bitLen"],
            14
        );
        assert_eq!(decoded["samples"]["shared"][0]["freshness"], "unknown");
        assert_eq!(decoded["sampleContract"], "boot");
        Ok(())
    }

    #[test]
    fn mapped_json_preserves_wide_integer_type_and_exact_value_in_canonical_samples(
    ) -> Result<(), Box<dyn Error>> {
        for value in [
            NGValue::Int64(i64::MIN),
            NGValue::UInt64(u64::MAX),
            NGValue::Int128(i128::MAX),
        ] {
            let sample = PointSample::observed(7, Arc::from("wide"), value, Utc::now());
            let data = NorthwardData::Attributes(AttributeData::new_client_attributes(
                1,
                "device",
                vec![sample.clone()],
            ));
            let mut bytes = PayloadBuffer::new(16384);
            encode_mapped_output(
                serde_json::json!({"projected":"custom"}),
                DeliveryView::from_data(&data),
                &mut bytes,
            )?;
            let json: Value = serde_json::from_slice(bytes.as_ref())?;
            let restored: PointSample =
                serde_json::from_value(json["samples"]["client"][0].clone())?;
            assert_eq!(restored, sample);
            assert!(json["samples"]["client"][0]["value"].is_string());
        }
        Ok(())
    }

    #[test]
    fn mapped_sample_fields_match_canonical_json_types_and_float_precision(
    ) -> Result<(), Box<dyn Error>> {
        let now = Utc::now();
        let values = [
            NGValue::Boolean(true),
            NGValue::Int8(-1),
            NGValue::UInt8(255),
            NGValue::Int16(i16::MIN),
            NGValue::UInt16(u16::MAX),
            NGValue::Int32(i32::MIN),
            NGValue::UInt32(u32::MAX),
            NGValue::Int64(i64::MIN),
            NGValue::UInt64(u64::MAX),
            NGValue::Int128(i128::MIN),
            NGValue::Float32(0.1),
            NGValue::Float32(-0.0),
            NGValue::Float32(f32::from_bits(0x7fc01234)),
            NGValue::Float64(f64::NEG_INFINITY),
            NGValue::String(Arc::from("value")),
            NGValue::Binary((&[0xab, 13]).into()),
            NGValue::Timestamp(123),
        ];
        let samples = values
            .into_iter()
            .enumerate()
            .map(|(i, value)| PointSample::observed(i as i32 + 1, Arc::from("key"), value, now))
            .collect();
        let data = NorthwardData::Telemetry(TelemetryData::new_with_ts(1, "meter", now, samples));
        let ctl = MappingControl::default();
        let spec = MappedJsonSpec {
            rules: vec![
                MappedRule {
                    out_path: "all".into(),
                    expr: "data.Telemetry.values".into(),
                },
                MappedRule {
                    out_path: "selected".into(),
                    expr: "data.Telemetry.values[?valueType == `9`].value".into(),
                },
            ],
            limits: MappingLimits::default(),
        };
        let rules = CompiledMappedJson::compile(&spec, &ctl)?;
        let canonical = build_mapping_input("kafka", 1, "app", &data, &spec.limits, &ctl)?;
        let projected =
            rules.apply_delivery_view("kafka", 1, "app", DeliveryView::from_data(&data), &ctl)?;
        assert_eq!(projected, rules.apply(&canonical, &ctl)?);
        assert_eq!(projected["selected"][0], 0.1);
        Ok(())
    }

    #[test]
    fn ast_dependency_pruning_and_conservative_fallback_match_full_evaluation_exactly(
    ) -> Result<(), Box<dyn Error>> {
        let now = Utc::now();
        let samples = vec![
            PointSample::observed(101, Arc::from("temp"), NGValue::Float64(23.5), now),
            PointSample::observed(102, Arc::from("pressure"), NGValue::Int64(i64::MAX), now),
            PointSample::observed(103, Arc::from("counter"), NGValue::UInt64(u64::MAX), now),
            PointSample::observed(104, Arc::from("energy"), NGValue::Int128(i128::MIN), now),
            PointSample::observed(
                105,
                Arc::from("quote\"key"),
                NGValue::String(Arc::from("line1\n\"line2\"\\")),
                now,
            ),
        ];
        let data = NorthwardData::Telemetry(TelemetryData::new_with_ts(7, "dev-7", now, samples));
        let view = DeliveryView::from_data(&data);
        let control = MappingControl::default();

        // 1. Pruned case: selects only `temp` and `energy` by `pointKey`, plus `device.name`.
        let pruned_spec = MappedJsonSpec {
            rules: vec![
                MappedRule {
                    out_path: "dev".into(),
                    expr: "device.name".into(),
                },
                MappedRule {
                    out_path: "t".into(),
                    expr: "data.Telemetry.values[?pointKey=='temp'].value | [0]".into(),
                },
                MappedRule {
                    out_path: "e".into(),
                    expr: "data.Telemetry.values[?pointKey=='energy'].value | [0]".into(),
                },
            ],
            limits: MappingLimits::default(),
        };
        let pruned = CompiledMappedJson::compile(&pruned_spec, &control)?;
        assert!(!pruned.dependency().needs_all_roots);
        assert!(pruned.dependency().roots.contains(RootFlags::DEVICE));
        assert!(pruned.dependency().roots.contains(RootFlags::DATA));
        assert!(!pruned.dependency().roots.contains(RootFlags::APP));
        match &pruned.dependency().telemetry_values {
            SampleFilter::Selected { keys, .. } => {
                assert_eq!(keys.len(), 2);
                assert!(keys.contains("temp"));
                assert!(keys.contains("energy"));
            }
            other => panic!("expected pruned Selected filter, got {other:?}"),
        }
        let direct_pruned = pruned.apply_delivery_view("kafka", 1, "app", view, &control)?;
        let legacy_input = build_mapping_input(
            "kafka",
            1,
            "app",
            &data,
            &MappingLimits::default(),
            &control,
        )?;
        let legacy_pruned = pruned.apply(&legacy_input, &control)?;
        assert_eq!(direct_pruned, legacy_pruned);
        assert_eq!(direct_pruned["e"], i128::MIN.to_string());

        // 2. Conservative fallback cases (`length`, wildcard `[*]`, root `@`): must NOT prune!
        let fallback_spec = MappedJsonSpec {
            rules: vec![
                MappedRule {
                    out_path: "count".into(),
                    expr: "length(data.Telemetry.values)".into(),
                },
                MappedRule {
                    out_path: "allKeys".into(),
                    expr: "data.Telemetry.values[*].pointKey".into(),
                },
                MappedRule {
                    out_path: "rootKeys".into(),
                    expr: "length(keys(@))".into(),
                },
            ],
            limits: MappingLimits::default(),
        };
        let fallback = CompiledMappedJson::compile(&fallback_spec, &control)?;
        assert!(fallback.dependency().needs_all_roots);
        assert_eq!(fallback.dependency().telemetry_values, SampleFilter::All);
        let direct_fallback = fallback.apply_delivery_view("kafka", 1, "app", view, &control)?;
        let legacy_fallback = fallback.apply(&legacy_input, &control)?;
        assert_eq!(direct_fallback, legacy_fallback);
        assert_eq!(direct_fallback["count"], 5);

        // 3. Activation-time route compilation: compiles ONCE, folds static app constants!
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let mut cfg = BTreeMap::new();
        cfg.insert(
            "t".to_string(),
            "data.Telemetry.values[?pointKey=='temp'].value | [0]".to_string(),
        );
        let route = CompiledUplinkRoute::compile(
            42,
            "my-app",
            "kafka",
            UplinkRouteSpec {
                enabled: true,
                event_kind: UplinkEventKind::Telemetry,
                topic: "ng.{{plugin_type}}.{{app_id}}.{{event_kind}}",
                key: "{{app_name}}:{{device_id}}",
                payload: &UplinkPayloadConfig::MappedJson {
                    config: cfg,
                    limits: MappingLimits::default(),
                },
            },
            &budget,
        )?;
        assert_eq!(route.compile_count(), 1);
        assert!(route.topic.is_static());
        assert!(!route.key.is_static());
        assert!(matches!(
            route.payload,
            CompiledUplinkPayload::MappedJson { .. }
        ));
        Ok(())
    }
}
