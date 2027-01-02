//! Shared output ceilings, borrowed samples and exact wire-contract regression cases.
use super::*;
use crate::{
    mapping::control::MappingControl,
    payload::{
        compiled::{CompiledUplinkPayload, CompiledUplinkPlan, UplinkRouteSpec, UplinkRoutesSpec},
        ExprDialect, PayloadBuffer, RenderContext, UplinkEventKind, UplinkPayloadConfig,
    },
};
use ng_gateway_models::{sample::PointSample, value::NGValue};
use ng_gateway_sdk::{
    admission::ByteBudget,
    delivery_view::{BorrowedValue, DeliveryView},
    error::{NorthwardError, NorthwardResult},
    ffi::northward_binary::{
        decode_owned, encode_into, encoded_len, validate_slice, ValidatedBinaryFrame,
    },
    northward::{
        model::{PointSnapshot, TelemetryData},
        runtime_api::{PointChanges, PointList, ScopeChanges},
        NorthwardData,
    },
};
use serde_json::Map;

use std::{
    error::Error,
    io::{ErrorKind as StdErrorKind, Result as StdResult, Write},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

/// Observe enrichment calls without supplying host metadata, authority or persistence.
#[derive(Default)]
struct Runtime {
    calls: AtomicUsize,
}
impl NorthwardRuntimeApi for Runtime {
    fn get_point_meta(&self, _: i32) -> NorthwardResult<Option<PointSnapshot>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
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

/// Preserve all four modes while refusing the first chunk which exceeds the actual receiver.
#[test]
fn all_four_formats_obey_exact_and_one_byte_short_output_ceilings() -> Result<(), Box<dyn Error>> {
    let data = NorthwardData::Telemetry(TelemetryData::new(
        1,
        "device",
        vec![PointSample::observed(
            1,
            Arc::from("large"),
            NGValue::Int128(i128::MAX),
            Utc::now(),
        )],
    ));
    let runtime: Arc<dyn NorthwardRuntimeApi> = Arc::new(Runtime::default());
    let view = DeliveryView::from_data(&data);
    let ctx = RenderContext::new(
        1,
        &Arc::from("app"),
        &Arc::from("pulsar"),
        view,
        MappingControl::default(),
    )
    .ok_or("context")?;
    let modes = [
        UplinkPayloadConfig::EnvelopeJson,
        UplinkPayloadConfig::Kv { include_meta: true },
        UplinkPayloadConfig::TimeseriesRows { include_meta: true },
        UplinkPayloadConfig::MappedJson {
            expr_dialect: ExprDialect::JqV1,
            limits: Default::default(),
            config: [("selected".into(), ".device.name".into())]
                .into_iter()
                .collect(),
        },
    ];
    for mode in modes {
        let compiled = CompiledUplinkPayload::compile(&mode, &MappingControl::default())?;
        let mut expected = Vec::new();
        compiled.encode(&ctx, view, runtime.as_ref(), &mut expected)?;
        let mut exact = PayloadBuffer::new(expected.len());
        compiled.encode(&ctx, view, runtime.as_ref(), &mut exact)?;
        assert_eq!(exact.as_ref(), expected);
        let limit = expected.len().checked_sub(1).ok_or("empty output")?;
        let mut bounded = PayloadBuffer::new(limit);
        let error = compiled.encode(&ctx, view, runtime.as_ref(), &mut bounded);
        assert!(
            matches!(error, Err(EncodeError::Json(ref json)) if json.io_error_kind() == Some(StdErrorKind::FileTooLarge))
        );
        assert!(matches!(
            error.map_err(NorthwardError::from),
            Err(NorthwardError::UnsentPayloadTooLarge)
        ));
        assert!(bounded.as_ref().len() <= limit);
        let mut recovered = PayloadBuffer::new(expected.len());
        compiled.encode(&ctx, view, runtime.as_ref(), &mut recovered)?;
        assert_eq!(recovered.as_ref(), expected);
    }
    Ok(())
}

/// The receiving writer's original error wins before row metadata work or Vec expansion.
#[test]
fn refused_row_receiver_stops_before_any_sample_enrichment() -> Result<(), Box<dyn Error>> {
    struct Refuse;
    impl Write for Refuse {
        fn write(&mut self, _: &[u8]) -> StdResult<usize> {
            Err(StdErrorKind::OutOfMemory.into())
        }
        fn flush(&mut self) -> StdResult<()> {
            Ok(())
        }
    }
    let runtime = Runtime::default();
    let data = NorthwardData::Telemetry(TelemetryData::new(
        1,
        "device",
        (0..1024)
            .map(|id| PointSample::observed(id, Arc::from("point"), NGValue::Int32(id), Utc::now()))
            .collect(),
    ));
    let error = encode_uplink(
        NorthwardUplinkFormat::TimeseriesRows { include_meta: true },
        "pulsar",
        1,
        "app",
        DeliveryView::from_data(&data),
        &runtime,
        &mut Refuse,
    )
    .err()
    .ok_or("receiver accepted output")?;
    assert_eq!(runtime.calls.load(Ordering::Relaxed), 0);
    assert!(matches!(
        NorthwardError::from(error),
        NorthwardError::MemoryAdmission {
            kind: StdErrorKind::OutOfMemory
        }
    ));
    Ok(())
}

/// Observe sample-key aliases during real serialization without an allocator shim.
struct ObserveKey {
    key: Arc<str>,
    maximum: usize,
    bytes: Vec<u8>,
}
impl Write for ObserveKey {
    fn write(&mut self, value: &[u8]) -> StdResult<usize> {
        self.maximum = self.maximum.max(Arc::strong_count(&self.key));
        self.bytes.extend_from_slice(value);
        Ok(value.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

/// KV and rows must serialize their original samples, not a cloned PointSample collection.
#[test]
fn kv_and_rows_keep_samples_borrowed_through_the_receiving_writer() -> Result<(), Box<dyn Error>> {
    let key: Arc<str> = Arc::from("point");
    let data = NorthwardData::Telemetry(TelemetryData::new(
        1,
        "device",
        vec![PointSample::observed(
            1,
            Arc::clone(&key),
            NGValue::Int32(7),
            Utc::now(),
        )],
    ));
    for format in [
        NorthwardUplinkFormat::Kv { include_meta: true },
        NorthwardUplinkFormat::TimeseriesRows { include_meta: true },
    ] {
        let mut sink = ObserveKey {
            key: Arc::clone(&key),
            maximum: 0,
            bytes: Vec::new(),
        };
        let original = Arc::strong_count(&key);
        encode_uplink(
            format,
            "pulsar",
            1,
            "app",
            DeliveryView::from_data(&data),
            &Runtime::default(),
            &mut sink,
        )?;
        assert_eq!(sink.maximum, original);
        let _: Value = serde_json::from_slice(&sink.bytes)?;
    }
    Ok(())
}

/// Preserve KV last-write-wins ordering and the complete latest exact numeric sample.
#[test]
fn duplicate_kv_keys_keep_the_last_complete_sample() -> Result<(), Box<dyn Error>> {
    let data = NorthwardData::Telemetry(TelemetryData::new(
        1,
        "device",
        vec![
            PointSample::observed(1, Arc::from("same"), NGValue::Int32(7), Utc::now()),
            PointSample::observed(9, Arc::from("same"), NGValue::Int128(i128::MAX), Utc::now()),
        ],
    ));
    let mut bytes = PayloadBuffer::new(16384);
    encode_uplink(
        NorthwardUplinkFormat::Kv {
            include_meta: false,
        },
        "pulsar",
        1,
        "app",
        DeliveryView::from_data(&data),
        &Runtime::default(),
        &mut bytes,
    )?;
    let value: Value = serde_json::from_slice(bytes.as_ref())?;
    assert_eq!(value["values"].as_object().map(Map::len), Some(1));
    assert_eq!(value["values"]["same"]["pointId"], 9);
    assert_eq!(value["values"]["same"]["value"], i128::MAX.to_string());
    assert!(value["values"]["same"].get("sourceQuality").is_some());
    Ok(())
}

fn telemetry_frame(count: usize) -> Result<Vec<u8>, Box<dyn Error>> {
    let now = Utc::now();
    let mut samples = Vec::with_capacity(count);
    for index in 0..count {
        let key = match index {
            0 => Arc::from("temp"),
            1 => Arc::from("pressure"),
            2 => Arc::from("wide_i64"),
            3 => Arc::from("wide_u64"),
            _ => Arc::from(format!("metric_{index:04}")),
        };
        let value = match index {
            2 => NGValue::Int64(9_007_199_254_740_997),
            3 => NGValue::UInt64(u64::MAX),
            _ => NGValue::Float64(23.5 + (index as f64) * 0.05),
        };
        samples.push(PointSample::observed(
            i32::try_from(index + 1)?,
            key,
            value,
            now,
        ));
    }
    let data =
        NorthwardData::Telemetry(TelemetryData::new_with_ts(42, "turbine-042", now, samples));
    let view = DeliveryView::from_data(&data);
    let limit = 4 * 1024 * 1024;
    let len = encoded_len(view, limit)?;
    let mut wire = Vec::with_capacity(len);
    encode_into(view, limit, &mut wire)?;
    assert_eq!(wire.len(), len);
    Ok(wire)
}

#[test]
fn borrowed_and_owned_frames_match_in_json_and_sample_values() -> Result<(), Box<dyn Error>> {
    let wire = telemetry_frame(1_000)?;
    let owned = decode_owned(&wire)?;
    let frame = ValidatedBinaryFrame::parse(wire.clone().into_boxed_slice())?;
    let encode = |view| {
        let mut out = PayloadBuffer::new(2 * 1024 * 1024);
        encode_uplink(
            NorthwardUplinkFormat::EnvelopeJson,
            "kafka",
            1,
            "delivery-d2",
            view,
            &Runtime::default(),
            &mut out,
        )?;
        Ok::<_, EncodeError>(out)
    };
    assert_eq!(
        encode(DeliveryView::from_data(&owned))?.as_ref(),
        encode(frame.view())?.as_ref()
    );
    let mut owned_sum = 0.0_f64;
    let mut borrowed_sum = 0.0_f64;
    for _ in 0..50 {
        let NorthwardData::Telemetry(data) = decode_owned(&wire)? else {
            return Err("expected owned telemetry".into());
        };
        let layout = validate_slice(&wire)?;
        let frame = ValidatedBinaryFrame::from_validated(wire.clone().into_boxed_slice(), layout);
        let DeliveryView::Telemetry(view) = frame.view() else {
            return Err("expected borrowed telemetry".into());
        };
        assert_eq!(data.values.len(), 1_000);
        assert_eq!(view.values.len(), data.values.len());
        let mut samples = view.values.iter();
        for original in &data.values {
            let borrowed = samples.next().ok_or("missing borrowed sample")?;
            assert_eq!(original.point_id, borrowed.point_id);
            match (&original.value, borrowed.value) {
                (Some(NGValue::Float64(left)), Some(BorrowedValue::Float64(right))) => {
                    assert_eq!(*left, right);
                    owned_sum += *left;
                    borrowed_sum += right;
                }
                (Some(NGValue::Int64(left)), Some(BorrowedValue::Int64(right))) => {
                    assert_eq!(*left, right);
                    assert_eq!(right, 9_007_199_254_740_997);
                }
                (Some(NGValue::UInt64(left)), Some(BorrowedValue::UInt64(right))) => {
                    assert_eq!(*left, right);
                    assert_eq!(right, u64::MAX);
                }
                _ => return Err("unexpected telemetry sample types".into()),
            }
        }
        assert!(samples.next().is_none());
    }
    assert!(owned_sum > 0.0);
    assert!((owned_sum - borrowed_sum).abs() < 1e-6);
    Ok(())
}

/// Check the first delivery semantically before comparing subsequent deliveries byte for byte.
fn check_telemetry_payload(
    payload: &UplinkPayloadConfig,
    count: usize,
    bytes: &[u8],
) -> Result<(), Box<dyn Error>> {
    let output: Value = serde_json::from_slice(bytes)?;
    let samples = match payload {
        UplinkPayloadConfig::EnvelopeJson => {
            assert_eq!(output["event"]["kind"], "telemetry");
            assert_eq!(output["envelope"]["device"]["name"], "turbine-042");
            &output["payload"]["data"]["values"]
        }
        UplinkPayloadConfig::Kv { .. } => {
            let values = &output["values"];
            assert_eq!(values.as_object().map(Map::len), Some(count));
            assert_eq!(values["temp"]["value"], 23.5);
            assert_eq!(values["wide_i64"]["value"], "9007199254740997");
            assert_eq!(values["wide_u64"]["value"], u64::MAX.to_string());
            return Ok(());
        }
        UplinkPayloadConfig::TimeseriesRows { .. } => {
            assert!(output[0]["ts_ms"].is_i64());
            &output
        }
        UplinkPayloadConfig::MappedJson { .. } => {
            assert_eq!(
                output["mapped"],
                serde_json::json!({
                    "dev": "turbine-042",
                    "temp": 23.5,
                    "wide_i64": "9007199254740997",
                    "wide_u64": u64::MAX.to_string()
                })
            );
            &output["samples"]["values"]
        }
    };
    assert_eq!(samples.as_array().map(Vec::len), Some(count));
    assert_eq!(samples[0]["pointKey"], "temp");
    assert_eq!(samples[0]["value"], 23.5);
    assert_eq!(samples[2]["value"], "9007199254740997");
    assert_eq!(samples[3]["value"], u64::MAX.to_string());
    Ok(())
}

#[test]
fn compiled_routes_reuse_mappings_and_release_their_budget() -> Result<(), Box<dyn Error>> {
    let mapped = UplinkPayloadConfig::MappedJson {
        expr_dialect: ExprDialect::JqV1,
        config: [
            ("dev", ".device.name"),
            (
                "temp",
                r#"[.data.Telemetry.values[] | select(.pointKey == "temp") | .value][0]"#,
            ),
            (
                "wide_i64",
                r#"[.data.Telemetry.values[] | select(.pointKey == "wide_i64") | .value][0]"#,
            ),
            (
                "wide_u64",
                r#"[.data.Telemetry.values[] | select(.pointKey == "wide_u64") | .value][0]"#,
            ),
        ]
        .into_iter()
        .map(|(name, expr)| (name.into(), expr.into()))
        .collect(),
        limits: Default::default(),
    };
    let budget = ByteBudget::try_new(8 * 1024 * 1024)?;
    let baseline = budget.used_bytes();
    let disabled = |event_kind| UplinkRouteSpec {
        enabled: false,
        event_kind,
        topic: "ng.{{plugin_type}}.{{app_id}}",
        key: "{{device_id}}",
        payload: &UplinkPayloadConfig::EnvelopeJson,
    };
    for (count, payload, compilations) in [
        (64, &UplinkPayloadConfig::EnvelopeJson, 0),
        (
            64,
            &UplinkPayloadConfig::Kv {
                include_meta: false,
            },
            0,
        ),
        (
            64,
            &UplinkPayloadConfig::TimeseriesRows {
                include_meta: false,
            },
            0,
        ),
        (64, &mapped, 1),
        (256, &mapped, 1),
    ] {
        let frame = ValidatedBinaryFrame::parse(telemetry_frame(count)?.into_boxed_slice())?;
        let view = frame.view();
        let plan = CompiledUplinkPlan::compile(
            42,
            "delivery-app",
            "kafka",
            UplinkRoutesSpec {
                enabled: true,
                device_connected: disabled(UplinkEventKind::DeviceConnected),
                device_disconnected: disabled(UplinkEventKind::DeviceDisconnected),
                telemetry: UplinkRouteSpec {
                    enabled: true,
                    event_kind: UplinkEventKind::Telemetry,
                    topic: "ng.{{plugin_type}}.{{app_id}}.{{event_kind}}",
                    key: "{{app_name}}:{{device_name}}",
                    payload,
                },
                attributes: disabled(UplinkEventKind::Attributes),
            },
            &budget,
        )?;
        assert_eq!(plan.total_compile_count(), compilations);
        let route = plan.select(view).ok_or("missing telemetry route")?;
        assert!(route.topic.is_static());
        let ctx = RenderContext::new(
            42,
            &Arc::from("delivery-app"),
            &Arc::from("kafka"),
            view,
            MappingControl::default(),
        )
        .ok_or("missing telemetry context")?;
        let runtime = Runtime::default();
        let encode = || -> Result<_, Box<dyn Error>> {
            assert_eq!(route.render_topic(&ctx, 1024)?, "ng.kafka.42.telemetry");
            assert_eq!(route.render_key(&ctx, 1024)?, "delivery-app:turbine-042");
            let mut out = PayloadBuffer::new(2 * 1024 * 1024);
            route.payload.encode(&ctx, view, &runtime, &mut out)?;
            Ok(out.into_exact_vec())
        };
        let first = encode()?;
        check_telemetry_payload(payload, count, &first)?;
        for _ in 1..400 {
            assert_eq!(first, encode()?);
        }
        assert_eq!(runtime.calls.load(Ordering::Relaxed), 0);
        assert_eq!(plan.total_compile_count(), compilations);
        drop(plan);
        assert_eq!(budget.used_bytes(), baseline);
    }
    Ok(())
}
