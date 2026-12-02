#[cfg(feature = "phase01-observation")]
mod mapping_observer;

use crate::{
    codec::{encode_uplink, rendering_metadata, EncodeError, NorthwardUplinkFormat},
    mapping::{
        build_mapping_input, control::MappingControl, CompiledMappedJson, MappedJsonSpec,
        MappedRule, MappingLimits,
    },
};
use chrono::{DateTime, Datelike, Timelike, Utc};
use ng_gateway_models::sample::PointSample;
use ng_gateway_sdk::northward::{
    model::MetadataText, runtime_api::NorthwardRuntimeApi, NorthwardData,
};
use serde::{ser::SerializeMap, Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};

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
impl std::io::Write for PayloadBuffer {
    /// Enforce the wire ceiling before growing or copying any incoming output chunk.
    fn write(&mut self, value: &[u8]) -> std::io::Result<usize> {
        let required = self
            .bytes
            .len()
            .checked_add(value.len())
            .filter(|length| *length <= self.limit)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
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
                .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
            if self.bytes.capacity() > self.limit {
                return Err(std::io::ErrorKind::OutOfMemory.into());
            }
        }
        self.bytes.extend_from_slice(value);
        Ok(value.len())
    }
    /// In-memory output has no buffered I/O to flush.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Declarative mapping configuration for `mapped_json`.
///
/// JSON shape:
/// - `{ "out.path": "<jmespath expr>", ... }`
pub type MappedJsonConfig = BTreeMap<String, String>;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum UplinkPayloadConfig {
    /// Serialize a stable envelope JSON (recommended default).
    #[default]
    EnvelopeJson,
    /// Telemetry/attributes optimized {ts, values:{k:v}}.
    Kv {
        #[serde(rename = "includeMeta", default)]
        include_meta: bool,
    },
    /// Rows array friendly for lakes / TSDB ingestion.
    TimeseriesRows {
        #[serde(rename = "includeMeta", default)]
        include_meta: bool,
    },
    /// Declarative mapping: output a custom JSON object built from expressions.
    MappedJson {
        config: MappedJsonConfig,
        #[serde(default)]
        limits: MappingLimits,
    },
}

#[derive(Debug, Clone, Copy)]
pub enum UplinkEventKind {
    DeviceConnected,
    DeviceDisconnected,
    Telemetry,
    Attributes,
}

impl UplinkEventKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            UplinkEventKind::DeviceConnected => "device_connected",
            UplinkEventKind::DeviceDisconnected => "device_disconnected",
            UplinkEventKind::Telemetry => "telemetry",
            UplinkEventKind::Attributes => "attributes",
        }
    }
}

impl Serialize for UplinkEventKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for UplinkEventKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "device_connected" => Ok(UplinkEventKind::DeviceConnected),
            "device_disconnected" => Ok(UplinkEventKind::DeviceDisconnected),
            "telemetry" => Ok(UplinkEventKind::Telemetry),
            "attributes" => Ok(UplinkEventKind::Attributes),
            other => Err(serde::de::Error::custom(format!(
                "unknown event_kind: {other}"
            ))),
        }
    }
}

/// Borrowed render context for hot-path uplink processing.
///
/// This avoids per-message cloning of `String` fields (app/device names) when the caller
/// already owns them (e.g. plugin state or the incoming `NorthwardData`).
///
/// # Notes
/// - This type is intended for high-throughput paths (topic/key templates and payload encoding).
/// - It is safe to serialize; any required owned data (e.g. `channel_name`) is held by `Arc<str>`.
#[derive(Debug, Clone)]
pub struct RenderContext<'a> {
    pub app_id: i32,
    pub app_name: Arc<str>,
    pub plugin_type: Arc<str>,
    pub event_kind: UplinkEventKind,
    pub ts: DateTime<Utc>,
    pub device_id: i32,
    pub device_name: &'a str,
    pub device_type: Option<&'a str>,
    pub channel_name: Option<MetadataText>,
    /// Original execution control, never serialized as business metadata.
    pub control: MappingControl,
}

mod properties;

/// Serialize the render context as flat template variables.
impl Serialize for RenderContext<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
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
        // time partitions (UTC)
        map.serialize_entry("yyyy", &format!("{:04}", self.ts.year()))?;
        map.serialize_entry("MM", &format!("{:02}", self.ts.month()))?;
        map.serialize_entry("dd", &format!("{:02}", self.ts.day()))?;
        map.serialize_entry("HH", &format!("{:02}", self.ts.hour()))?;
        map.end()
    }
}

/// Build a borrowed render context from northward data.
///
/// # Notes
/// - Telemetry/Attributes do not carry `device_type`. We keep it `None` for now.
/// - `channel_name` retains the original metadata text through encoding.
pub fn build_context<'a>(
    app_id: i32,
    app_name: &Arc<str>,
    plugin_type: &Arc<str>,
    event_kind: UplinkEventKind,
    data: &'a NorthwardData,
    runtime: &Arc<dyn NorthwardRuntimeApi>,
    control: MappingControl,
) -> Option<RenderContext<'a>> {
    match data {
        NorthwardData::DeviceConnected(d) => Some(RenderContext {
            app_id,
            app_name: Arc::clone(app_name),
            plugin_type: Arc::clone(plugin_type),
            event_kind,
            ts: Utc::now(),
            device_id: d.device_id,
            device_name: d.device_name.as_str(),
            device_type: Some(d.device_type.as_str()),
            channel_name: None,
            control,
        }),
        NorthwardData::DeviceDisconnected(d) => Some(RenderContext {
            app_id,
            app_name: Arc::clone(app_name),
            plugin_type: Arc::clone(plugin_type),
            event_kind,
            ts: Utc::now(),
            device_id: d.device_id,
            device_name: d.device_name.as_str(),
            device_type: Some(d.device_type.as_str()),
            channel_name: None,
            control,
        }),
        NorthwardData::Telemetry(t) => {
            let ch = t
                .values
                .first()
                .and_then(|pv| rendering_metadata(runtime.as_ref(), pv.point_id))
                .map(|m| m.channel_name.clone());
            Some(RenderContext {
                app_id,
                app_name: Arc::clone(app_name),
                plugin_type: Arc::clone(plugin_type),
                event_kind,
                ts: t.timestamp,
                device_id: t.device_id,
                device_name: t.device_name.as_str(),
                device_type: None,
                channel_name: ch,
                control,
            })
        }
        NorthwardData::Attributes(a) => {
            let first = a
                .client_attributes
                .first()
                .or(a.shared_attributes.first())
                .or(a.server_attributes.first());
            let ch = first
                .and_then(|pv| rendering_metadata(runtime.as_ref(), pv.point_id))
                .map(|m| m.channel_name.clone());
            Some(RenderContext {
                app_id,
                app_name: Arc::clone(app_name),
                plugin_type: Arc::clone(plugin_type),
                event_kind,
                ts: a.timestamp,
                device_id: a.device_id,
                device_name: a.device_name.as_str(),
                device_type: None,
                channel_name: ch,
                control,
            })
        }
        _ => None,
    }
}

/// Encode an uplink payload from the borrowed runtime context.
pub fn encode_uplink_payload(
    mode: &UplinkPayloadConfig,
    ctx: &RenderContext<'_>,
    data: &NorthwardData,
    runtime: &Arc<dyn NorthwardRuntimeApi>,
    output: &mut impl std::io::Write,
) -> Result<(), EncodeError> {
    ctx.control.check()?;
    let mut controlled = ControlledWriter {
        output,
        control: &ctx.control,
    };
    let output = &mut controlled;
    match mode {
        UplinkPayloadConfig::EnvelopeJson => encode_uplink(
            NorthwardUplinkFormat::EnvelopeJson,
            &ctx.plugin_type,
            ctx.app_id,
            &ctx.app_name,
            data,
            runtime.as_ref(),
            output,
        ),
        UplinkPayloadConfig::Kv { include_meta } => encode_uplink(
            NorthwardUplinkFormat::Kv {
                include_meta: *include_meta,
            },
            &ctx.plugin_type,
            ctx.app_id,
            &ctx.app_name,
            data,
            runtime.as_ref(),
            output,
        ),
        UplinkPayloadConfig::TimeseriesRows { include_meta } => encode_uplink(
            NorthwardUplinkFormat::TimeseriesRows {
                include_meta: *include_meta,
            },
            &ctx.plugin_type,
            ctx.app_id,
            &ctx.app_name,
            data,
            runtime.as_ref(),
            output,
        ),
        UplinkPayloadConfig::MappedJson { config, limits } => {
            #[cfg(feature = "phase01-observation")]
            let mut observation = mapping_observer::MappingObservation::new(ctx.app_id, data)
                .map_err(serde_json::Error::io)?;
            let mapped = encode_mapped_json(
                ctx,
                data,
                config,
                limits,
                #[cfg(feature = "phase01-observation")]
                &mut observation,
            );
            #[cfg(feature = "phase01-observation")]
            {
                let mut measured = mapping_observer::Output {
                    writer: output,
                    written: 0,
                };
                let result =
                    mapped.and_then(|value| encode_mapped_output(value, data, &mut measured));
                observation
                    .finish(result.is_ok(), measured.written)
                    .map_err(serde_json::Error::io)?;
                result
            }
            #[cfg(not(feature = "phase01-observation"))]
            mapped.and_then(|value| encode_mapped_output(value, data, output))
        }
    }
}

fn encode_mapped_json(
    ctx: &RenderContext<'_>,
    data: &NorthwardData,
    cfg: &MappedJsonConfig,
    limits: &MappingLimits,
    #[cfg(feature = "phase01-observation")] observation: &mut mapping_observer::MappingObservation,
) -> Result<Value, EncodeError> {
    limits.validate_config(cfg)?;
    let rules: Vec<MappedRule> = cfg
        .iter()
        .map(|(out_path, expr)| MappedRule {
            out_path: out_path.clone(),
            expr: expr.clone(),
        })
        .collect();
    let spec = MappedJsonSpec {
        rules,
        limits: limits.clone(),
    };
    #[cfg(feature = "phase01-observation")]
    let clock = observation.start.map(|_| std::time::Instant::now());
    let compiled = CompiledMappedJson::compile(&spec, &ctx.control);
    #[cfg(feature = "phase01-observation")]
    observation.compiled(clock);
    let compiled = compiled?;

    let input = build_mapping_input(
        ctx.plugin_type.as_ref(),
        ctx.app_id,
        ctx.app_name.as_ref(),
        data,
        limits,
        &ctx.control,
    )?;
    Ok(compiled.apply(&input, &ctx.control)?)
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
        values: &'a [PointSample],
    },
    /// Attribute point state with the original scope retained.
    Attributes {
        device_id: i32,
        device_name: &'a str,
        client: &'a [PointSample],
        shared: &'a [PointSample],
        server: &'a [PointSample],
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

fn encode_mapped_output(
    mapped: Value,
    data: &NorthwardData,
    output: &mut impl std::io::Write,
) -> Result<(), EncodeError> {
    let samples = match data {
        NorthwardData::Telemetry(data) => CanonicalSamples::Telemetry {
            device_id: data.device_id,
            device_name: &data.device_name,
            values: &data.values,
        },
        NorthwardData::Attributes(data) => CanonicalSamples::Attributes {
            device_id: data.device_id,
            device_name: &data.device_name,
            client: &data.client_attributes,
            shared: &data.shared_attributes,
            server: &data.server_attributes,
        },
        _ => return serde_json::to_writer(output, &mapped).map_err(EncodeError::Json),
    };
    serde_json::to_writer(
        output,
        &MappedSampleEnvelope {
            mapped,
            samples,
            sample_contract: ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT,
        },
    )
    .map_err(EncodeError::Json)
}

/// Caller-owned output remains live until the real writer returns, including control failure.
pub(super) struct ControlledWriter<'a, W: std::io::Write> {
    pub(super) output: &'a mut W,
    pub(super) control: &'a MappingControl,
}
impl<W: std::io::Write> std::io::Write for ControlledWriter<'_, W> {
    fn write(&mut self, value: &[u8]) -> std::io::Result<usize> {
        self.control.check_io()?;
        let written = self.output.write(value)?;
        self.control.check_io()?;
        Ok(written)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.control.check_io()?;
        self.output.flush()
    }
}

#[cfg(test)]
mod sample_mapping_tests {
    use super::{encode_mapped_output, PayloadBuffer};
    use chrono::Utc;
    use ng_gateway_models::{
        sample::{PointSample, QualityValidity, RawQuality},
        value::NGValue,
    };
    use ng_gateway_sdk::northward::{model::AttributeData, NorthwardData};
    use std::{error::Error, sync::Arc};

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
        let mut bytes = PayloadBuffer::new(16384);
        encode_mapped_output(
            serde_json::json!({"samples":"user-owned"}),
            &NorthwardData::Attributes(attributes),
            &mut bytes,
        )?;
        let decoded: serde_json::Value = serde_json::from_slice(bytes.as_ref())?;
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
            encode_mapped_output(serde_json::json!({"projected":"custom"}), &data, &mut bytes)?;
            let json: serde_json::Value = serde_json::from_slice(bytes.as_ref())?;
            let restored: PointSample =
                serde_json::from_value(json["samples"]["client"][0].clone())?;
            assert_eq!(restored, sample);
            assert!(json["samples"]["client"][0]["value"].is_string());
        }
        Ok(())
    }
}
