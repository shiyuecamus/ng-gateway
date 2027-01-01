//! Release performance profiler for delivery WebSocket observation, shared permission-projected
//! body caching, and per-connection batch framing across 0 / 1 / 32 / 128 subscribers.

use super::{
    common::Batch,
    shared_cache::SharedWsBodyCache,
    transfer::{Audience, Transfer},
};
use crate::streams::traffic::StreamTraffic;
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    authentication::EffectivePermissionProjection,
    ports::observation::{ObservedDeviceState, ObservedSampleVisitor},
};
use ng_gateway_models::{key::SnapshotScope, sample::PointSample, value::NGValue};
use ng_gateway_runtime::admission::ByteBudget;
use serde_json::{json, Value as JsonValue};
use std::{env, error::Error, str, sync::Arc, time::Instant};
use uuid::Uuid;

struct ProfileObservedState {
    device_id: i32,
    channel_id: i32,
    device_name: String,
    activation_generation: u64,
    version: u64,
    last_update: DateTime<Utc>,
    telemetry: Vec<(Arc<str>, PointSample)>,
}

impl ProfileObservedState {
    fn new(point_count: usize, version: u64) -> Result<Self, Box<dyn Error>> {
        let now = Utc::now();
        let mut telemetry = Vec::with_capacity(point_count);
        for idx in 0..point_count {
            let key: Arc<str> = Arc::from(format!("pt_{idx:03}"));
            let value = match idx {
                0 => NGValue::Int64(9_007_199_254_740_995 + i64::try_from(version)?),
                1 => NGValue::UInt64(u64::MAX),
                _ => NGValue::Float64(10.0 + (idx as f64) + (version as f64) * 0.1),
            };
            let sample =
                PointSample::observed(i32::try_from(idx + 1)?, Arc::clone(&key), value, now);
            telemetry.push((key, sample));
        }
        Ok(Self {
            device_id: 101,
            channel_id: 1,
            device_name: "delivery-meter-101".into(),
            activation_generation: 1,
            version,
            last_update: now,
            telemetry,
        })
    }
}

impl ObservedDeviceState for ProfileObservedState {
    fn device_id(&self) -> i32 {
        self.device_id
    }

    fn channel_id(&self) -> i32 {
        self.channel_id
    }

    fn device_name(&self) -> &str {
        &self.device_name
    }

    fn activation_generation(&self) -> u64 {
        self.activation_generation
    }

    fn version(&self) -> u64 {
        self.version
    }

    fn last_update(&self) -> Option<DateTime<Utc>> {
        Some(self.last_update)
    }

    fn version_header_bytes(&self) -> Option<usize> {
        None
    }

    fn scope_count(&self, scope: SnapshotScope) -> usize {
        if scope == SnapshotScope::Telemetry {
            self.telemetry.len()
        } else {
            0
        }
    }

    fn visit_from(&self, start: u32, visit: &mut ObservedSampleVisitor<'_>) -> usize {
        let mut inspected = 0;
        for (index, (_, sample)) in self.telemetry.iter().enumerate().skip(start as usize) {
            inspected += 1;
            if visit(index as u32, SnapshotScope::Telemetry, sample).is_break() {
                break;
            }
        }
        inspected
    }
}

struct LatencySummary {
    p50_ns: u64,
    p95_ns: u64,
    p99_ns: u64,
    ops_per_sec: f64,
}

fn summarize_latencies(
    mut samples_ns: Vec<u64>,
    total_elapsed_ns: u64,
    total_ops: usize,
) -> LatencySummary {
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
        (total_ops as f64) * 1_000_000_000.0 / (total_elapsed_ns as f64)
    };
    LatencySummary {
        p50_ns: pick(50),
        p95_ns: pick(95),
        p99_ns: pick(99),
        ops_per_sec,
    }
}

fn emit_record(record: JsonValue) {
    println!("DELIVERY_WS_JSON:{record}");
}

async fn profile_ws_subscriber_scale(
    run_id: usize,
    workload: &str,
    subscribers: usize,
    point_count: usize,
    is_delta: bool,
) -> Result<(), Box<dyn Error>> {
    let budget = ByteBudget::try_new(32 * 1024 * 1024)?;
    let cache = Arc::new(SharedWsBodyCache::new(&budget, 8 * 1024 * 1024)?);
    let baseline = budget.used_bytes();
    let traffic = Arc::new(StreamTraffic::default());

    let mut guards = Vec::with_capacity(subscribers);
    let mut request_ids = Vec::with_capacity(subscribers);
    for idx in 0..subscribers {
        guards.push(cache.register_subscriber());
        request_ids.push(format!("sub-{idx:03}"));
    }

    let ticks = 120usize;
    let mut tick_latencies = Vec::with_capacity(ticks);
    let mut body_bytes = 0usize;
    let mut peak_retained = 0usize;

    let wall_start = Instant::now();
    for tick in 0..ticks {
        let version = 10 + u64::try_from(tick * 2 + 2)?;
        let base_version = is_delta.then_some(version - 2);
        let state: Arc<dyn ObservedDeviceState> =
            Arc::new(ProfileObservedState::new(point_count, version)?);
        let t0 = Instant::now();
        for (idx, req_id) in request_ids.iter().enumerate() {
            let mut transfer = Transfer::new(Arc::clone(&state), base_version)?;
            let mut batch = Batch::new(
                u64::try_from(tick + 1)?,
                1024 * 1024,
                Arc::clone(&traffic),
                &budget,
            )?;
            let advance = transfer
                .append(
                    &mut batch,
                    &cache,
                    Audience {
                        request_id: req_id,
                        subscription_id: Uuid::new_v4(),
                        selection: [0; 32],
                        single_part: false,
                        permission: EffectivePermissionProjection {
                            allowed: true,
                            policy_generation: 1_i64.try_into()?,
                            cache_projection_key: [0x5a; 32],
                        },
                    },
                    4096,
                )
                .await?
                .ok_or("missing fragment")?;
            let frame = batch.finish()?;
            body_bytes = frame.bytes.len();
            if idx == 0 {
                assert!(str::from_utf8(&frame.bytes)?.contains(req_id));
            }
            assert_eq!(
                transfer
                    .acknowledge(advance)
                    .ok_or("incomplete transfer")?
                    .version,
                version
            );
        }
        tick_latencies.push(u64::try_from(t0.elapsed().as_nanos())?);
        peak_retained = peak_retained.max(budget.used_bytes().saturating_sub(baseline));
    }
    let wall_ns = u64::try_from(wall_start.elapsed().as_nanos())?;
    let total_serializations = usize::try_from(cache.stats().misses)?;
    let stats = cache.stats();

    let expected_serializations = if subscribers == 0 { 0 } else { ticks };
    assert_eq!(
        total_serializations, expected_serializations,
        "each tick must serialize 0 times for 0 WS and exactly once across 1/32/128 WS"
    );
    let expected_hits = if subscribers <= 1 {
        0
    } else {
        u64::try_from(ticks * (subscribers - 1))?
    };
    assert_eq!(stats.hits, expected_hits);

    // Drop all subscribers and assert immediate 100% cache & ByteBudget reclamation.
    drop(guards);
    assert_eq!(cache.stats().entries, 0);
    let post_drop_leak = budget.used_bytes().saturating_sub(baseline);
    assert_eq!(
        post_drop_leak, 0,
        "dropping final WS subscriber must reclaim 100% cache bytes"
    );

    let total_deliveries = ticks * subscribers.max(1);
    let summary = summarize_latencies(tick_latencies, wall_ns, total_deliveries);

    emit_record(json!({
        "run": run_id,
        "workload": workload,
        "subscribers": subscribers,
        "points": point_count,
        "ticks": ticks,
        "serializations_total": total_serializations,
        "serializations_per_tick": total_serializations / ticks,
        "cache_hits_total": stats.hits,
        "tick_p50_ns": summary.p50_ns,
        "tick_p95_ns": summary.p95_ns,
        "tick_p99_ns": summary.p99_ns,
        "ops_per_sec": (summary.ops_per_sec * 100.0).round() / 100.0,
        "body_bytes": body_bytes,
        "peak_retained_bytes": peak_retained,
        "post_drop_leak_bytes": post_drop_leak
    }));
    Ok(())
}

async fn profile_policy_churn_and_projection_isolation(
    run_id: usize,
) -> Result<(), Box<dyn Error>> {
    let budget = ByteBudget::try_new(32 * 1024 * 1024)?;
    let cache = Arc::new(SharedWsBodyCache::new(&budget, 8 * 1024 * 1024)?);
    let baseline = budget.used_bytes();
    let mut guards = Vec::with_capacity(128);
    for _ in 0..128 {
        guards.push(cache.register_subscriber());
    }

    let state: Arc<dyn ObservedDeviceState> = Arc::new(ProfileObservedState::new(32, 100)?);
    let traffic = Arc::new(StreamTraffic::default());
    let churn_rounds = 40i64;
    let mut round_lat = Vec::with_capacity(usize::try_from(churn_rounds)?);
    let wall_start = Instant::now();

    for policy_gen in 1..=churn_rounds {
        let t0 = Instant::now();
        // 64 subscribers share projection A; 64 subscribers share projection B.
        for sub in 0..128usize {
            let proj = if sub < 64 { [0x11; 32] } else { [0x22; 32] };
            let mut transfer = Transfer::new(Arc::clone(&state), Some(98))?;
            let mut batch = Batch::new(1, 1024 * 1024, Arc::clone(&traffic), &budget)?;
            let advance = transfer
                .append(
                    &mut batch,
                    &cache,
                    Audience {
                        request_id: "churn",
                        subscription_id: Uuid::new_v4(),
                        selection: [0; 32],
                        single_part: false,
                        permission: EffectivePermissionProjection {
                            allowed: true,
                            policy_generation: policy_gen.try_into()?,
                            cache_projection_key: proj,
                        },
                    },
                    4096,
                )
                .await?
                .ok_or("missing churn")?;
            let _frame = batch.finish()?;
            assert!(transfer.acknowledge(advance).is_some());
        }
        cache.invalidate_for_policy_generation((policy_gen + 1).try_into()?);
        assert_eq!(cache.stats().entries, 0);
        round_lat.push(u64::try_from(t0.elapsed().as_nanos())?);
    }
    let wall_ns = u64::try_from(wall_start.elapsed().as_nanos())?;
    let total_serializations = usize::try_from(cache.stats().misses)?;
    assert_eq!(
        total_serializations,
        usize::try_from(churn_rounds * 2)?,
        "2 distinct projections across 128 subscribers must serialize exactly 2x per policy generation"
    );

    drop(guards);
    let post_drop_leak = budget.used_bytes().saturating_sub(baseline);
    assert_eq!(post_drop_leak, 0);
    let summary = summarize_latencies(round_lat, wall_ns, usize::try_from(churn_rounds)? * 128);

    emit_record(json!({
        "run": run_id,
        "workload": "ws_policy_churn_128",
        "subscribers": 128,
        "distinct_projections": 2,
        "policy_rotations": churn_rounds,
        "serializations_total": total_serializations,
        "serializations_per_tick": total_serializations / usize::try_from(churn_rounds)?,
        "tick_p50_ns": summary.p50_ns,
        "tick_p95_ns": summary.p95_ns,
        "tick_p99_ns": summary.p99_ns,
        "ops_per_sec": (summary.ops_per_sec * 100.0).round() / 100.0,
        "post_drop_leak_bytes": post_drop_leak
    }));
    Ok(())
}

#[tokio::test]
#[ignore = "Release delivery WS observation performance profiler invoked by xtask verify performance --suite components"]
async fn delivery_ws_subscriber_matrix() -> Result<(), Box<dyn Error>> {
    let run_id = env::var("NG_DELIVERY_PERF_RUN")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1);

    for subscribers in [0usize, 1, 32, 128] {
        profile_ws_subscriber_scale(
            run_id,
            &format!("ws_sparse_delta_{subscribers}"),
            subscribers,
            2,
            true,
        )
        .await?;
        profile_ws_subscriber_scale(
            run_id,
            &format!("ws_full_snapshot_{subscribers}"),
            subscribers,
            128,
            false,
        )
        .await?;
    }
    profile_policy_churn_and_projection_isolation(run_id).await?;
    Ok(())
}
