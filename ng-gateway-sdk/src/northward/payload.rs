use crate::{
    northward::{
        codec::{encode_uplink, EncodeError, NorthwardUplinkFormat},
        mapping::{build_mapping_input, CompiledMappedJson, MappedJsonSpec, MappedRule},
        runtime_api::NorthwardRuntimeApi,
        NorthwardData,
    },
    sample::PointSample,
};
use chrono::{DateTime, Datelike, Timelike, Utc};
use serde::{ser::SerializeMap, Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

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
    MappedJson { config: MappedJsonConfig },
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
    pub channel_name: Option<Arc<str>>,
}

impl RenderContext<'_> {
    /// Convert the context into string properties for headers / message properties.
    ///
    /// # Notes
    /// This allocates `String` values because downstream transports typically require owned
    /// strings. Prefer using this only when the platform actually uses headers/properties.
    pub fn to_properties_map(&self) -> HashMap<String, String> {
        // Pre-allocate to reduce per-message allocations on hot paths.
        let mut props = HashMap::with_capacity(8);
        props.insert("app_id".to_string(), self.app_id.to_string());
        props.insert("app_name".to_string(), self.app_name.as_ref().to_string());
        props.insert(
            "plugin_type".to_string(),
            self.plugin_type.as_ref().to_string(),
        );
        props.insert(
            "event_kind".to_string(),
            self.event_kind.as_str().to_string(),
        );
        props.insert("ts_ms".to_string(), self.ts.timestamp_millis().to_string());
        // Broker timestamps describe the batch envelope; each sample retains its dataTime.
        props.insert("ts_origin".to_string(), "batch".to_string());
        props.insert("device_id".to_string(), self.device_id.to_string());
        props.insert("device_name".to_string(), self.device_name.to_string());
        if let Some(dt) = self.device_type {
            props.insert("device_type".to_string(), dt.to_string());
        }
        if let Some(ch) = &self.channel_name {
            props.insert("channel_name".to_string(), ch.as_ref().to_string());
        }
        props
    }
}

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
/// - `channel_name` is captured as `Arc<str>` to keep the reference alive without cloning strings.
pub fn build_context<'a>(
    app_id: i32,
    app_name: &Arc<str>,
    plugin_type: &Arc<str>,
    event_kind: UplinkEventKind,
    data: &'a NorthwardData,
    runtime: &Arc<dyn NorthwardRuntimeApi>,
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
        }),
        NorthwardData::Telemetry(t) => {
            let ch = t
                .values
                .first()
                .and_then(|pv| runtime.get_point_meta(pv.point_id))
                .map(|m| Arc::clone(&m.channel_name));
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
            })
        }
        NorthwardData::Attributes(a) => {
            let first = a
                .client_attributes
                .first()
                .or(a.shared_attributes.first())
                .or(a.server_attributes.first());
            let ch = first
                .and_then(|pv| runtime.get_point_meta(pv.point_id))
                .map(|m| Arc::clone(&m.channel_name));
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
) -> Result<Vec<u8>, EncodeError> {
    match mode {
        UplinkPayloadConfig::EnvelopeJson => encode_uplink(
            NorthwardUplinkFormat::EnvelopeJson,
            &ctx.plugin_type,
            ctx.app_id,
            &ctx.app_name,
            data,
            runtime.as_ref(),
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
        ),
        UplinkPayloadConfig::MappedJson { config } => {
            let v = encode_mapped_json(ctx, data, config)?;
            encode_mapped_output(v, data)
        }
    }
}

fn encode_mapped_json(
    ctx: &RenderContext<'_>,
    data: &NorthwardData,
    cfg: &MappedJsonConfig,
) -> Result<Value, EncodeError> {
    let rules: Vec<MappedRule> = cfg
        .iter()
        .map(|(out_path, expr)| MappedRule {
            out_path: out_path.clone(),
            expr: expr.clone(),
        })
        .collect();
    let spec = MappedJsonSpec { rules };
    let compiled = CompiledMappedJson::compile(&spec)?;

    let input = build_mapping_input(
        ctx.plugin_type.as_ref(),
        ctx.app_id,
        ctx.app_name.as_ref(),
        data,
    );
    Ok(compiled.apply(&input)?)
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

fn encode_mapped_output(mapped: Value, data: &NorthwardData) -> Result<Vec<u8>, EncodeError> {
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
        _ => return serde_json::to_vec(&mapped).map_err(EncodeError::Json),
    };
    serde_json::to_vec(&MappedSampleEnvelope {
        mapped,
        samples,
        sample_contract: crate::sdk::SDK_BOOT_CONTRACT,
    })
    .map_err(EncodeError::Json)
}

#[cfg(test)]
mod sample_mapping_tests {
    use super::encode_mapped_output;
    use crate::{
        northward::{model::AttributeData, NorthwardData},
        sample::{PointSample, QualityValidity, RawQuality},
        value::NGValue,
    };
    use chrono::Utc;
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
        let bytes = encode_mapped_output(
            serde_json::json!({"samples":"user-owned"}),
            &NorthwardData::Attributes(attributes),
        )?;
        let decoded: serde_json::Value = serde_json::from_slice(&bytes)?;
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
            let bytes = encode_mapped_output(serde_json::json!({"projected":"custom"}), &data)?;
            let json: serde_json::Value = serde_json::from_slice(&bytes)?;
            let restored: PointSample =
                serde_json::from_value(json["samples"]["client"][0].clone())?;
            assert_eq!(restored, sample);
            assert!(json["samples"]["client"][0]["value"].is_string());
        }
        Ok(())
    }
}
