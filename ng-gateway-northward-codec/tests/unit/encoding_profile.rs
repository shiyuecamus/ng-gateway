//! Release performance profiler for delivery D2 borrowed NGB3 views and activation-compiled codecs.
//!
//! Invoked by `cargo xtask verify performance --suite components` against the compiled Release
//! test binary so every measurement reflects real workspace optimization flags,
//! physical `ByteBudget` leases, single-compile activation plans, and D2 zero-materialization views.

use super::{
    compiled::{CompiledUplinkPlan, UplinkRouteSpec, UplinkRoutesSpec},
    PayloadBuffer, RenderContext, UplinkEventKind, UplinkPayloadConfig,
};
use crate::{
    codec::{encode_uplink, NorthwardUplinkFormat},
    mapping::{control::MappingControl, MappingLimits},
};
use chrono::Utc;
use ng_gateway_models::{sample::PointSample, value::NGValue};
use ng_gateway_sdk::{
    admission::ByteBudget,
    delivery_view::{BorrowedValue, DeliveryView},
    error::{NorthwardError, NorthwardResult},
    ffi::northward_binary::{
        decode_owned, encode_into, encoded_len, validate_slice, ValidatedBinaryFrame,
    },
    measurement::{HostAllocationScope, ObservedAllocator},
    northward::{
        model::{PointSnapshot, TelemetryData},
        runtime_api::{NorthwardRuntimeApi, PointChanges, PointList, ScopeChanges},
        NorthwardData,
    },
};
use serde_json::{json, Value as JsonValue};
use std::{
    alloc::System,
    collections::{BTreeMap, HashMap},
    env,
    error::Error,
    sync::Arc,
    time::Instant,
};

// The production codec keeps the allocator of its host. Only this libtest
// executable enables the SDK's original-thread allocation meter.
#[global_allocator]
static ALLOCATOR: ObservedAllocator<System> = ObservedAllocator::host(System);

/// Minimal read-only runtime API used for steady-state encoding without I/O noise.
struct ProfileRuntimeApi;

impl NorthwardRuntimeApi for ProfileRuntimeApi {
    fn get_point_meta(&self, _point_id: i32) -> NorthwardResult<Option<PointSnapshot>> {
        Ok(None)
    }

    fn get_point_meta_by_path(
        &self,
        _channel_name: &str,
        _device_name: &str,
        _point_key: &str,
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

struct LatencySummary {
    p50_ns: u64,
    p95_ns: u64,
    p99_ns: u64,
    ops_per_sec: f64,
}

fn summarize_latencies(mut samples_ns: Vec<u64>, total_elapsed_ns: u64) -> LatencySummary {
    samples_ns.sort_unstable();
    let pick = |pct: usize| -> u64 {
        if samples_ns.is_empty() {
            return 0;
        }
        let rank = (samples_ns.len() * pct).div_ceil(100).max(1);
        samples_ns[rank.min(samples_ns.len()) - 1]
    };
    let ops_per_sec = if total_elapsed_ns == 0 {
        0.0
    } else {
        (samples_ns.len() as f64) * 1_000_000_000.0 / (total_elapsed_ns as f64)
    };
    LatencySummary {
        p50_ns: pick(50),
        p95_ns: pick(95),
        p99_ns: pick(99),
        ops_per_sec,
    }
}

fn emit_record(record: JsonValue) {
    println!("DELIVERY_CODEC_JSON:{record}");
}

fn build_wire_telemetry(sample_count: usize) -> Result<(NorthwardData, Vec<u8>), Box<dyn Error>> {
    let now = Utc::now();
    let mut samples = Vec::with_capacity(sample_count);
    for idx in 0..sample_count {
        let key: Arc<str> = match idx {
            0 => Arc::from("temp"),
            1 => Arc::from("pressure"),
            2 => Arc::from("wide_i64"),
            3 => Arc::from("wide_u64"),
            _ => Arc::from(format!("metric_{idx:04}")),
        };
        let value = match idx {
            2 => NGValue::Int64(9_007_199_254_740_997),
            3 => NGValue::UInt64(u64::MAX),
            _ => NGValue::Float64(23.5 + (idx as f64) * 0.05),
        };
        samples.push(PointSample::observed(
            i32::try_from(idx + 1)?,
            key,
            value,
            now,
        ));
    }
    let data = NorthwardData::Telemetry(TelemetryData {
        device_id: 42,
        device_name: "turbine-042".into(),
        timestamp: now,
        values: samples,
        metadata: HashMap::new(),
    });
    let view = DeliveryView::from_data(&data);
    let len = encoded_len(view, 4 * 1024 * 1024).map_err(|e| format!("encoded_len: {e:?}"))?;
    let mut wire = Vec::with_capacity(len);
    encode_into(view, 4 * 1024 * 1024, &mut wire).map_err(|e| format!("encode_into: {e:?}"))?;
    Ok((data, wire))
}

fn profile_d2_borrowed_vs_owned(run_id: usize) -> Result<(), Box<dyn Error>> {
    let (_data, wire) = build_wire_telemetry(1_000)?;
    let runtime = ProfileRuntimeApi;
    let iterations = 50usize;

    // Verify byte-for-byte JSON output equivalence between owned and borrowed views first.
    let owned_once = decode_owned(&wire).map_err(|e| format!("decode_owned: {e:?}"))?;
    let mut owned_json = PayloadBuffer::new(2 * 1024 * 1024);
    encode_uplink(
        NorthwardUplinkFormat::EnvelopeJson,
        "kafka",
        1,
        "delivery-d2",
        DeliveryView::from_data(&owned_once),
        &runtime,
        &mut owned_json,
    )?;

    let layout_once = validate_slice(&wire).map_err(|e| format!("validate_slice: {e:?}"))?;
    let frame_once =
        ValidatedBinaryFrame::from_validated(wire.clone().into_boxed_slice(), layout_once);
    let mut borrowed_json = PayloadBuffer::new(2 * 1024 * 1024);
    encode_uplink(
        NorthwardUplinkFormat::EnvelopeJson,
        "kafka",
        1,
        "delivery-d2",
        frame_once.view(),
        &runtime,
        &mut borrowed_json,
    )?;
    let json_byte_identical = owned_json.as_ref() == borrowed_json.as_ref();
    assert!(
        json_byte_identical,
        "D2 borrowed view must match owned JSON byte-for-byte"
    );

    // Measure owned decode + full scan.
    let mut owned_lat = Vec::with_capacity(iterations);
    let mut owned_sum = 0.0f64;
    let owned_allocations = HostAllocationScope::begin();
    let owned_start = Instant::now();
    for _ in 0..iterations {
        let t0 = Instant::now();
        let owned = decode_owned(&wire).map_err(|e| format!("decode_owned: {e:?}"))?;
        if let NorthwardData::Telemetry(tel) = owned {
            for sample in &tel.values {
                if let Some(NGValue::Float64(v)) = sample.value {
                    owned_sum += v;
                }
            }
        }
        owned_lat.push(u64::try_from(t0.elapsed().as_nanos())?);
    }
    let owned_counts = owned_allocations.finish().counts;
    let owned_total = u64::try_from(owned_start.elapsed().as_nanos())?;
    let owned_summary = summarize_latencies(owned_lat, owned_total);

    // Measure D2 single-copy validate + borrowed view scan (0 PointSample / 0 Arc<str> allocations).
    let mut borrowed_lat = Vec::with_capacity(iterations);
    let mut borrowed_sum = 0.0f64;
    let borrowed_allocations = HostAllocationScope::begin();
    let borrowed_start = Instant::now();
    for _ in 0..iterations {
        let t0 = Instant::now();
        let layout = validate_slice(&wire).map_err(|e| format!("validate_slice: {e:?}"))?;
        let frame = ValidatedBinaryFrame::from_validated(wire.clone().into_boxed_slice(), layout);
        if let DeliveryView::Telemetry(tel) = frame.view() {
            for sample in tel.values.iter() {
                if let Some(BorrowedValue::Float64(v)) = sample.value {
                    borrowed_sum += v;
                }
            }
        }
        borrowed_lat.push(u64::try_from(t0.elapsed().as_nanos())?);
    }
    let borrowed_counts = borrowed_allocations.finish().counts;
    let borrowed_total = u64::try_from(borrowed_start.elapsed().as_nanos())?;
    let borrowed_summary = summarize_latencies(borrowed_lat, borrowed_total);

    assert!((owned_sum - borrowed_sum).abs() < 1e-6);
    let speedup = (owned_summary.p50_ns as f64) / (borrowed_summary.p50_ns.max(1) as f64);

    emit_record(json!({
        "run": run_id,
        "workload": "d2_borrowed_vs_owned_1000",
        "samples": 1000,
        "wire_bytes": wire.len(),
        "owned_p50_ns": owned_summary.p50_ns,
        "owned_p99_ns": owned_summary.p99_ns,
        "borrowed_p50_ns": borrowed_summary.p50_ns,
        "borrowed_p99_ns": borrowed_summary.p99_ns,
        "speedup": (speedup * 100.0).round() / 100.0,
        "iterations": iterations,
        "owned_allocations": owned_counts.requests, "owned_allocated_bytes": owned_counts.bytes,
        "borrowed_allocations": borrowed_counts.requests, "borrowed_allocated_bytes": borrowed_counts.bytes,
        "json_byte_identical": json_byte_identical
    }));
    Ok(())
}

fn profile_compiled_mode(
    run_id: usize,
    workload: &str,
    sample_count: usize,
    payload_cfg: UplinkPayloadConfig,
    expected_compile_count: u64,
) -> Result<(), Box<dyn Error>> {
    let (_data, wire) = build_wire_telemetry(sample_count)?;
    let layout = validate_slice(&wire).map_err(|e| format!("validate_slice: {e:?}"))?;
    let frame = ValidatedBinaryFrame::from_validated(wire.into_boxed_slice(), layout);
    let view = frame.view();
    let runtime = ProfileRuntimeApi;
    let budget = ByteBudget::try_new(8 * 1024 * 1024)?;
    let baseline = budget.used_bytes();

    let empty_route = |kind: UplinkEventKind| UplinkRouteSpec {
        enabled: false,
        event_kind: kind,
        topic: "ng.{{plugin_type}}.{{app_id}}",
        key: "{{device_id}}",
        payload: &UplinkPayloadConfig::EnvelopeJson,
    };

    let plan = CompiledUplinkPlan::compile(
        42,
        "delivery-app",
        "kafka",
        UplinkRoutesSpec {
            enabled: true,
            device_connected: empty_route(UplinkEventKind::DeviceConnected),
            device_disconnected: empty_route(UplinkEventKind::DeviceDisconnected),
            telemetry: UplinkRouteSpec {
                enabled: true,
                event_kind: UplinkEventKind::Telemetry,
                topic: "ng.{{plugin_type}}.{{app_id}}.{{event_kind}}",
                key: "{{app_name}}:{{device_name}}",
                payload: &payload_cfg,
            },
            attributes: empty_route(UplinkEventKind::Attributes),
        },
        &budget,
    )?;
    let compile_count = plan.total_compile_count();
    assert_eq!(compile_count, expected_compile_count);
    let peak_retained = budget.used_bytes().saturating_sub(baseline);

    let route = plan
        .select(view)
        .ok_or("compiled telemetry route must be selected")?;
    assert!(
        route.topic.is_static(),
        "app-invariant topic must constant-fold"
    );

    let ctx = RenderContext {
        plugin_type: Arc::from("kafka"),
        app_id: 42,
        app_name: Arc::from("delivery-app"),
        event_kind: UplinkEventKind::Telemetry,
        ts: Utc::now(),
        device_id: 42,
        device_name: "turbine-042",
        device_type: None,
        channel_name: None,
        control: MappingControl::default(),
    };

    let iterations = 400usize;
    let mut tpl_lat = Vec::with_capacity(iterations);
    let mut enc_lat = Vec::with_capacity(iterations);
    let mut last_output_bytes = 0usize;
    let mut total_bytes = 0usize;

    let wall_start = Instant::now();
    for _ in 0..iterations {
        let t_tpl = Instant::now();
        let topic = route.render_topic(&ctx, 1024)?;
        let key = route.render_key(&ctx, 1024)?;
        assert_eq!(&*topic, "ng.kafka.42.telemetry");
        assert_eq!(&*key, "delivery-app:turbine-042");
        tpl_lat.push(u64::try_from(t_tpl.elapsed().as_nanos())?);

        let t_enc = Instant::now();
        let mut out = PayloadBuffer::new(2 * 1024 * 1024);
        route.payload.encode(&ctx, view, &runtime, &mut out)?;
        let exact = out.into_exact_vec();
        last_output_bytes = exact.len();
        total_bytes = total_bytes.saturating_add(exact.len());
        enc_lat.push(u64::try_from(t_enc.elapsed().as_nanos())?);
    }
    let wall_ns = u64::try_from(wall_start.elapsed().as_nanos())?;
    let tpl_summary = summarize_latencies(tpl_lat, wall_ns);
    let enc_summary = summarize_latencies(enc_lat, wall_ns);
    let throughput_mb_s = if wall_ns == 0 {
        0.0
    } else {
        (total_bytes as f64) * 1_000_000_000.0 / (wall_ns as f64) / (1024.0 * 1024.0)
    };

    // Assert zero hot-path re-compilations and full ByteBudget reclamation on drop.
    assert_eq!(plan.total_compile_count(), expected_compile_count);
    drop(plan);
    let post_drop_leak = budget.used_bytes().saturating_sub(baseline);
    assert_eq!(
        post_drop_leak, 0,
        "compiled plan ByteBudget must return to baseline"
    );

    emit_record(json!({
        "run": run_id,
        "workload": workload,
        "samples": sample_count,
        "compile_count": compile_count,
        "template_p99_ns": tpl_summary.p99_ns,
        "encode_p50_ns": enc_summary.p50_ns,
        "encode_p95_ns": enc_summary.p95_ns,
        "encode_p99_ns": enc_summary.p99_ns,
        "ops_per_sec": (enc_summary.ops_per_sec * 100.0).round() / 100.0,
        "output_bytes": last_output_bytes,
        "throughput_mb_per_sec": (throughput_mb_s * 100.0).round() / 100.0,
        "peak_retained_bytes": peak_retained,
        "post_drop_leak_bytes": post_drop_leak
    }));
    Ok(())
}

#[test]
#[ignore = "Release delivery codec performance profiler invoked by xtask verify performance --suite components"]
fn delivery_codec_and_d2_performance_matrix() -> Result<(), Box<dyn Error>> {
    let run_id = env::var("NG_DELIVERY_PERF_RUN")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1);

    profile_d2_borrowed_vs_owned(run_id)?;
    profile_compiled_mode(
        run_id,
        "compiled_envelope_json_64",
        64,
        UplinkPayloadConfig::EnvelopeJson,
        0,
    )?;
    profile_compiled_mode(
        run_id,
        "compiled_kv_64",
        64,
        UplinkPayloadConfig::Kv {
            include_meta: false,
        },
        0,
    )?;
    profile_compiled_mode(
        run_id,
        "compiled_timeseries_rows_64",
        64,
        UplinkPayloadConfig::TimeseriesRows {
            include_meta: false,
        },
        0,
    )?;

    let mut mapped_cfg = BTreeMap::new();
    mapped_cfg.insert("dev".to_string(), "device.name".to_string());
    mapped_cfg.insert(
        "temp".to_string(),
        "data.Telemetry.values[?pointKey=='temp'].value | [0]".to_string(),
    );
    mapped_cfg.insert(
        "wide_i64".to_string(),
        "data.Telemetry.values[?pointKey=='wide_i64'].value | [0]".to_string(),
    );
    mapped_cfg.insert(
        "wide_u64".to_string(),
        "data.Telemetry.values[?pointKey=='wide_u64'].value | [0]".to_string(),
    );

    profile_compiled_mode(
        run_id,
        "compiled_mapped_json_64",
        64,
        UplinkPayloadConfig::MappedJson {
            config: mapped_cfg.clone(),
            limits: MappingLimits::default(),
        },
        1,
    )?;
    profile_compiled_mode(
        run_id,
        "compiled_mapped_json_256",
        256,
        UplinkPayloadConfig::MappedJson {
            config: mapped_cfg,
            limits: MappingLimits::default(),
        },
        1,
    )?;
    Ok(())
}
