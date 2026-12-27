#![forbid(unsafe_code)]
#[cfg(feature = "modbus")]
use crate::protocol::modbus::{self, ModbusChannelRuntimeArgs};
#[cfg(feature = "opcua")]
use crate::protocol::opcua::{self, OpcuaChannelRuntimeArgs};
use serde_json::Value;
use tracing::Level;
mod control_api;
mod ingress;
mod metrics;
mod protocol;
mod scenarios;
mod stats;

use anyhow::{anyhow, Context, Error as AnyhowError, Result as AnyhowResult};
use clap::{Parser, ValueEnum};
use control_api::{ControlApi, Target};
use metrics::{sample_for, MetricsSummary};
use ng_gateway_sdk::northward::NorthwardData;
use protocol::ChannelRuntime;
use scenarios::{Scenario, ScenarioKind, MAX_SCENARIO_ID};
use stats::{fmt_duration_ms, DurationStats, MAX_SAMPLES};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::OpenOptions,
    io::{BufWriter, Write as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::watch::{self, Receiver},
    task::JoinSet,
    time::{self, MissedTickBehavior},
};

// ───────────────────────────────────────────────────────────────────────────
// CLI
// ───────────────────────────────────────────────────────────────────────────

/// Benchmark tool for ng-gateway southward drivers (Modbus / OPC UA).
///
/// # Goals
/// - Reproduce realistic collection schedules (1s / 100ms).
/// - Measure end-to-end `collect_data` duration and payload size.
/// - Provide basic CPU / memory / network summaries.
/// - Observe durable host controls under local collection load (scenario 7).
/// - Observe durable host controls without local collection (scenario 8).
#[derive(Debug, Parser)]
#[command(author, version, about)]
struct Cli {
    /// Protocol under test.
    ///
    /// NOTE:
    /// `ng-gateway-bench` links drivers as Rust dependencies. Under the workspace release profile
    /// (LTO enabled), linking multiple drivers into one binary will fail due to duplicate C-ABI
    /// symbols (e.g. `create_driver_factory`).
    ///
    /// Therefore we only support running **one** protocol per built binary.
    ///
    /// For scenario 8 (API-only) the protocol is informational only (appears in output tables).
    #[arg(long, value_enum, default_value = "modbus")]
    protocol: ProtocolOpt,

    /// Scenario id (1..=8).
    ///
    /// Use `--all-scenarios` to run all applicable scenarios.
    #[arg(long)]
    scenario: Option<u8>,

    /// Run all scenarios.
    ///
    /// All eight scenarios require explicit host control arguments when requested together.
    #[arg(long, default_value_t = false)]
    all_scenarios: bool,

    /// Warmup seconds before recording stats (scenarios 1–7).
    #[arg(long, default_value_t = 5)]
    warmup_secs: u64,

    /// Measurement seconds (scenarios 1–7).
    #[arg(long, default_value_t = 20)]
    duration_secs: u64,

    /// Write original nanosecond samples into a new JSON file.
    #[arg(long)]
    raw_latency: Option<PathBuf>,

    /// System sampler interval in milliseconds (scenarios 1–7).
    #[arg(long, default_value_t = 500)]
    sample_interval_ms: u64,

    // ──────────── Modbus defaults ────────────
    #[arg(long)]
    modbus_host: Option<String>,
    #[arg(long, default_value_t = 502)]
    modbus_port: u16,
    #[arg(long, default_value_t = 1)]
    modbus_slave_id: u8,
    /// Maximum Modbus slave id used when generating per-device slave ids.
    #[arg(long, default_value_t = 10)]
    modbus_slave_id_max: u8,
    /// Base register address.
    #[arg(long, default_value_t = 0)]
    modbus_address_base: u16,
    /// Address step per Float32 point (default 2 => 2 registers per float).
    #[arg(long, default_value_t = 2)]
    modbus_address_step: u16,
    /// TCP pool size per channel.
    #[arg(long, default_value_t = 10)]
    modbus_tcp_pool_size: u16,

    // ──────────── OPC UA defaults ────────────
    #[arg(long)]
    opcua_endpoint: Option<String>,
    #[arg(long, default_value = "SimulationServer@shiyuecamus-MacBook-Pro")]
    opcua_application_name: String,
    #[arg(
        long,
        default_value = "urn:shiyuecamus-MacBook-Pro.local:0PCUA:SimulationServer"
    )]
    opcua_application_uri: String,
    /// Explicit engineering namespace URI for OPC UA collection point identities.
    #[arg(long)]
    opcua_namespace_uri: Option<String>,
    /// Numeric NodeId start within the explicitly supplied namespace URI.
    #[arg(long, default_value_t = 1002)]
    opcua_node_id_start: u32,

    // ──────────── Authenticated host controls (scenarios 7 and 8) ────────────
    /// Gateway API base URL for scenarios 7 and 8.
    ///
    /// Required for scenarios 7 and 8.  The gateway must be running and reachable.
    /// Example: `http://192.168.1.11:8978`
    #[arg(long)]
    api_base_url: Option<String>,
    /// Username for gateway API login.
    #[arg(long)]
    api_username: Option<String>,
    /// Password for gateway API login.
    #[arg(long)]
    api_password: Option<String>,
    /// Exact reviewed channel/device/point@revision tuples, repeated or comma-separated.
    #[arg(long = "control-target", value_delimiter = ',')]
    control_targets: Vec<Target>,
    /// Explicit JSON value sent to each named point, converted by the host's real point type.
    #[arg(long)]
    control_value_json: Option<String>,
    /// Number of sequential host control requests.
    #[arg(long, default_value_t = 100)]
    control_iterations: usize,
    /// Host operation deadline in milliseconds, separate from observation time.
    #[arg(long, default_value_t = 3000)]
    control_timeout_ms: u64,
    /// Total HTTP admission and durable-state observation budget per request.
    #[arg(long, default_value_t = 10000)]
    control_observe_timeout_ms: u64,
    /// Delay between reads of a pending durable operation.
    #[arg(long, default_value_t = 100)]
    control_poll_ms: u64,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ProtocolOpt {
    Modbus,
    Opcua,
}

impl ProtocolOpt {
    fn label(self) -> &'static str {
        match self {
            Self::Modbus => "modbus",
            Self::Opcua => "opcua",
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Main
// ───────────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> AnyhowResult<()> {
    tracing_subscriber::fmt().with_max_level(Level::INFO).init();

    let cli = Cli::parse();
    let mut rows: Vec<BenchRow> = Vec::new();

    // Resolve scenario set.
    let scenarios: Vec<Scenario> = if cli.all_scenarios {
        (1u8..=MAX_SCENARIO_ID)
            .filter_map(Scenario::from_id)
            .collect()
    } else {
        let id = cli.scenario.ok_or(anyhow!(
            "missing --scenario (1..={MAX_SCENARIO_ID}) or set --all-scenarios"
        ))?;
        vec![Scenario::from_id(id).ok_or(anyhow!("invalid scenario id: {id}"))?]
    };

    // Pre-authenticate if any API scenario is requested (reuse token).
    let need_api = scenarios.iter().any(|s| s.kind != ScenarioKind::Collect);
    let api_client = if need_api {
        validate_control_args(&cli)?;
        Some(
            ControlApi::login(
                cli.api_base_url
                    .as_deref()
                    .ok_or_else(|| anyhow!("--api-base-url is required"))?,
                cli.api_username
                    .as_deref()
                    .ok_or_else(|| anyhow!("--api-username is required"))?,
                cli.api_password
                    .as_deref()
                    .ok_or_else(|| anyhow!("--api-password is required"))?,
            )
            .await?,
        )
    } else {
        None
    };

    // Run all requested scenarios sequentially.
    for scenario in scenarios.iter() {
        let row = match scenario.kind {
            ScenarioKind::Collect | ScenarioKind::CollectAndDownlink => {
                run_driver_scenario(&cli, scenario, cli.protocol, api_client.as_ref()).await?
            }
            ScenarioKind::ApiWritePoint => {
                let client = api_client
                    .as_ref()
                    .ok_or(anyhow!("--api-base-url is required for scenario 8"))?;
                run_api_scenario(&cli, scenario, client).await?
            }
        };
        rows.push(row);
    }

    if let Some(path) = cli.raw_latency.as_deref() {
        write_raw_latency(path, &rows)?;
    }

    // ── Output ──
    let has_collect = rows.iter().any(|r| r.collect.is_some());
    let has_downlink = rows.iter().any(|r| r.downlink.is_some());

    if has_collect {
        print_collect_table(&rows);
    }
    if has_downlink {
        print_downlink_table(&rows);
    }

    Ok(())
}

// ───────────────────────────────────────────────────────────────────────────
// Scenario runners
// ───────────────────────────────────────────────────────────────────────────

/// Scenarios 1–7: build local channel runtimes, collect, optionally write.
async fn run_driver_scenario(
    cli: &Cli,
    scenario: &Scenario,
    protocol: ProtocolOpt,
    api_client: Option<&ControlApi>,
) -> AnyhowResult<BenchRow> {
    let warmup = Duration::from_secs(cli.warmup_secs);
    let duration = Duration::from_secs(cli.duration_secs);
    let sample_interval = Duration::from_millis(cli.sample_interval_ms.max(1));

    let channels = build_channels(cli, scenario, protocol)
        .await
        .context("build_channels")?;
    let measured = async {
        for ch in channels.iter() {
            ch.start().await.context("driver.start")?;
        }

        // Warmup phase (no stats).
        run_collect_phase(&channels, scenario.period_ms, warmup, None).await?;

        // Measurement phase.
        let (controls_done, completion) =
            watch::channel(scenario.kind != ScenarioKind::CollectAndDownlink);
        let collect_fut =
            run_collect_phase(&channels, scenario.period_ms, duration, Some(completion));
        let metrics_fut = sample_for(duration, sample_interval);

        let (collect_stats, point_count, cycle_count, metrics, downlink) = match scenario.kind {
            ScenarioKind::Collect => {
                let ((s, p, c), m) = tokio::try_join!(collect_fut, metrics_fut)?;
                (s, p, c, m, None)
            }
            ScenarioKind::CollectAndDownlink => {
                let downlink_fut = async {
                    // Let collectors enter steady state before measuring downlink.
                    time::sleep(Duration::from_secs(1)).await;
                    let measured = run_api_downlink_phase(
                        api_client.ok_or_else(|| {
                            anyhow!("scenario 7 requires authenticated host controls")
                        })?,
                        cli,
                    )
                    .await;
                    controls_done.send_replace(true);
                    measured
                };
                let ((s, p, c), m, d) = tokio::try_join!(collect_fut, metrics_fut, downlink_fut)?;
                (s, p, c, m, Some(d))
            }
            // ApiWritePoint handled in run_api_scenario.
            ScenarioKind::ApiWritePoint => {
                return Err(anyhow!(
                    "API-only scenario cannot build local collection runtimes"
                ))
            }
        };

        Ok(BenchRow {
            protocol: protocol.label().to_string(),
            scenario_id: scenario.id,
            collect: Some(CollectInfo {
                channel_count: scenario.channel_count,
                devices_per_channel: scenario.devices_per_channel,
                points_per_device: scenario.points_per_device,
                period_ms: scenario.period_ms,
                total_points: scenario.total_points,
                point_type: "Float32".to_string(),
                sampled_points: point_count,
                cycles: cycle_count,
                collection_latency: collect_stats,
                avg_cpu_pct: metrics.avg_process_cpu_pct as f64,
                peak_rss_bytes: metrics.peak_process_rss_bytes,
                net_rx_bps: metrics.avg_net_rx_bps,
                net_tx_bps: metrics.avg_net_tx_bps,
            }),
            downlink,
        })
    }
    .await;
    let mut cleanup = Vec::new();
    for channel in channels.iter().rev() {
        if let Err(error) = channel.stop().await {
            cleanup.push(error.to_string());
        }
    }
    if !cleanup.is_empty() {
        return Err(anyhow!(
            "benchmark cleanup failed: {}; measurement: {:?}",
            cleanup.join("; "),
            measured.as_ref().err()
        ));
    }
    measured
}

/// Scenario 8: pure HTTP API write-point latency test.
async fn run_api_scenario(
    cli: &Cli,
    scenario: &Scenario,
    api_client: &ControlApi,
) -> AnyhowResult<BenchRow> {
    let downlink = run_api_downlink_phase(api_client, cli).await?;

    Ok(BenchRow {
        protocol: cli.protocol.label().to_string(),
        scenario_id: scenario.id,
        collect: None,
        downlink: Some(downlink),
    })
}

// ───────────────────────────────────────────────────────────────────────────
// Channel builder
// ───────────────────────────────────────────────────────────────────────────

async fn build_channels(
    cli: &Cli,
    scenario: &Scenario,
    protocol: ProtocolOpt,
) -> AnyhowResult<Vec<Arc<ChannelRuntime>>> {
    let mut channels = Vec::with_capacity(scenario.channel_count);
    for ch_idx in 0..scenario.channel_count {
        let ch = match protocol {
            ProtocolOpt::Modbus => {
                #[cfg(feature = "modbus")]
                {
                    modbus::build_modbus_channel_runtime(ModbusChannelRuntimeArgs {
                        channel_idx: ch_idx,
                        devices_per_channel: scenario.devices_per_channel,
                        points_per_device: scenario.points_per_device,
                        period_ms: scenario.period_ms,
                        host: cli
                            .modbus_host
                            .clone()
                            .ok_or_else(|| anyhow!("--modbus-host is required for collection"))?,
                        port: cli.modbus_port,
                        slave_id_base: cli.modbus_slave_id,
                        slave_id_max: cli.modbus_slave_id_max,
                        address_base: cli.modbus_address_base,
                        address_step: cli.modbus_address_step,
                        tcp_pool_size: cli.modbus_tcp_pool_size,
                    })
                    .await
                    .map_err(|e| anyhow!(e))?
                }
                #[cfg(not(feature = "modbus"))]
                {
                    return Err(anyhow!(
                        "Modbus benchmark is not enabled. Rebuild with `--features modbus`."
                    ));
                }
            }
            ProtocolOpt::Opcua => {
                #[cfg(feature = "opcua")]
                {
                    opcua::build_opcua_channel_runtime(OpcuaChannelRuntimeArgs {
                        channel_idx: ch_idx,
                        devices_per_channel: scenario.devices_per_channel,
                        points_per_device: scenario.points_per_device,
                        period_ms: scenario.period_ms,
                        endpoint_url: cli.opcua_endpoint.clone().ok_or_else(|| {
                            anyhow!("--opcua-endpoint is required for collection")
                        })?,
                        application_name: cli.opcua_application_name.clone(),
                        application_uri: cli.opcua_application_uri.clone(),
                        node_id_start: cli.opcua_node_id_start,
                        namespace_uri: cli.opcua_namespace_uri.clone().ok_or_else(|| {
                            anyhow!("--opcua-namespace-uri is required for collection")
                        })?,
                    })
                    .await
                    .map_err(|e| anyhow!(e))?
                }
                #[cfg(not(feature = "opcua"))]
                {
                    return Err(anyhow!(
                        "OPC UA benchmark is not enabled. Rebuild with `--features opcua`."
                    ));
                }
            }
        };
        channels.push(Arc::new(ch));
    }
    Ok(channels)
}

// ───────────────────────────────────────────────────────────────────────────
// Collection phase
// ───────────────────────────────────────────────────────────────────────────

/// Run collection tasks for all channels for the given duration.
///
/// Returns: (duration_stats, collected_point_values, cycles_executed_total).
async fn run_collect_phase(
    channels: &[Arc<ChannelRuntime>],
    period_ms: u32,
    duration: Duration,
    controls_done: Option<Receiver<bool>>,
) -> AnyhowResult<(DurationStats, usize, u64)> {
    let period = Duration::from_millis(period_ms.max(1) as u64);
    let end_at = Instant::now()
        .checked_add(duration)
        .context("measurement duration exceeds the monotonic clock")?;
    let max_per_channel = MAX_SAMPLES / channels.len().max(1);
    if max_per_channel == 0 {
        return Err(anyhow!("too many channels for one latency measurement"));
    }
    let record_latency = controls_done.is_some();

    let mut handles = JoinSet::new();
    for ch in channels.iter() {
        let ch = Arc::clone(ch);
        let controls_done = controls_done.clone();
        handles.spawn(async move {
            let mut stats = DurationStats::bounded(max_per_channel);
            let mut collected_points: usize = 0;
            let mut cycles: u64 = 0;

            let mut ticker = time::interval(period);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

            while Instant::now() < end_at
                || controls_done
                    .as_ref()
                    .is_some_and(|done| !*done.borrow() && done.has_changed().is_ok())
            {
                let scheduled = ticker.tick().await;
                let res = ch.collect_once().await;
                let elapsed = scheduled.elapsed();

                if let Ok(list) = res {
                    collected_points =
                        collected_points.saturating_add(count_point_values(list.data()));
                }
                if record_latency {
                    stats.record(elapsed)?;
                }
                cycles = cycles.saturating_add(1);
            }

            Ok::<_, AnyhowError>((stats, collected_points, cycles))
        });
    }

    let mut agg = DurationStats::default();
    let mut points: usize = 0;
    let mut cycles: u64 = 0;

    while let Some(joined) = handles.join_next().await {
        let (s, p, c) = joined.context("join collect task")??;
        agg.merge_from(s)?;
        points = points.saturating_add(p);
        cycles = cycles.saturating_add(c);
    }

    Ok((agg, points, cycles))
}

fn count_point_values(list: &[NorthwardData]) -> usize {
    list.iter()
        .map(|d| match d {
            NorthwardData::Telemetry(t) => t.values.len(),
            NorthwardData::Attributes(a) => {
                a.client_attributes.len() + a.shared_attributes.len() + a.server_attributes.len()
            }
            _ => 0,
        })
        .sum()
}

/// Validate the complete caller intent before opening any driver or HTTP connection.
fn validate_control_args(cli: &Cli) -> AnyhowResult<()> {
    if cli.control_targets.is_empty()
        || cli
            .control_targets
            .iter()
            .map(|t| t.point)
            .collect::<BTreeSet<_>>()
            .len()
            != cli.control_targets.len()
    {
        return Err(anyhow!(
            "--control-target requires distinct persisted point IDs bound to a reviewed revision"
        ));
    }
    let value = cli
        .control_value_json
        .as_deref()
        .ok_or_else(|| anyhow!("--control-value-json is required"))?;
    if value.len() > 64 * 1024 {
        return Err(anyhow!(
            "control value exceeds the benchmark's 64 KiB request budget"
        ));
    }
    serde_json::from_str::<Value>(value).context("invalid control JSON value")?;
    if cli.control_iterations == 0
        || cli.control_timeout_ms == 0
        || u32::try_from(cli.control_timeout_ms).is_err()
        || cli.control_poll_ms == 0
        || cli.control_observe_timeout_ms <= cli.control_timeout_ms
        || cli.control_poll_ms > cli.control_observe_timeout_ms
        || Instant::now()
            .checked_add(Duration::from_millis(cli.control_observe_timeout_ms))
            .is_none()
    {
        return Err(anyhow!("control counts and deadlines must be positive; observation budget must exceed the operation deadline"));
    }
    Ok(())
}

/// Report durable states separately; API admission never increments service acceptance.
async fn run_api_downlink_phase(api: &ControlApi, cli: &Cli) -> AnyhowResult<DownlinkStats> {
    validate_control_args(cli)?;
    let value: Value = serde_json::from_str(
        cli.control_value_json
            .as_deref()
            .ok_or_else(|| anyhow!("--control-value-json is required"))?,
    )?;
    let mut admission = DurationStats::default();
    let mut outcomes = DurationStats::default();
    let mut states = BTreeMap::<String, u64>::new();
    for index in 0..cli.control_iterations {
        let target = cli.control_targets[index % cli.control_targets.len()];
        let observation = api
            .measure(
                target,
                &value,
                Duration::from_millis(cli.control_timeout_ms),
                Duration::from_millis(cli.control_observe_timeout_ms),
                Duration::from_millis(cli.control_poll_ms),
            )
            .await;
        if let Some(elapsed) = observation.admission {
            admission.record(elapsed)?;
        }
        let label = if observation.observed_outcome {
            outcomes.record(observation.elapsed)?;
            let state = observation
                .state
                .ok_or_else(|| anyhow!("observed outcome omitted its durable state"))?;
            serde_json::to_value(state)?
                .as_str()
                .ok_or_else(|| anyhow!("invalid state encoding"))?
                .to_string()
        } else if observation.operation_id.is_some() {
            "outcomeNotObserved".into()
        } else {
            "admissionNotConfirmed".into()
        };
        *states.entry(label).or_default() += 1;
        if let Some(error) = observation.error {
            tracing::warn!(point_id=target.point, operation_id=?observation.operation_id,
                idempotency_key=%observation.idempotency_key, %error, "Control outcome was not confirmed");
        }
    }
    Ok(DownlinkStats {
        point_count: cli.control_targets.len(),
        iterations: cli.control_iterations as u64,
        states,
        admission,
        outcomes,
    })
}

// ───────────────────────────────────────────────────────────────────────────
// Data models
// ───────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct DownlinkStats {
    point_count: usize,
    iterations: u64,
    states: BTreeMap<String, u64>,
    admission: DurationStats,
    outcomes: DurationStats,
}

/// Collection performance info (scenarios 1–7).
#[derive(Debug, Clone)]
struct CollectInfo {
    channel_count: usize,
    devices_per_channel: usize,
    points_per_device: usize,
    period_ms: u32,
    total_points: usize,
    point_type: String,
    sampled_points: usize,
    cycles: u64,
    collection_latency: DurationStats,
    avg_cpu_pct: f64,
    peak_rss_bytes: u64,
    net_rx_bps: f64,
    net_tx_bps: f64,
}

#[derive(Debug, Clone)]
struct BenchRow {
    protocol: String,
    scenario_id: u8,
    /// Present for scenarios 1–7 (driver-based collection).
    collect: Option<CollectInfo>,
    /// Present for scenarios 7 & 8 (downlink / API write).
    downlink: Option<DownlinkStats>,
}

// ───────────────────────────────────────────────────────────────────────────
// Output
// ───────────────────────────────────────────────────────────────────────────

/// Preserve original latency samples without allocating a second JSON data tree.
fn write_raw_latency(path: &Path, rows: &[BenchRow]) -> AnyhowResult<()> {
    #[derive(serde::Serialize)]
    struct Series<'a> {
        scenario: u8,
        protocol: &'a str,
        collection_nanoseconds: Option<&'a [u64]>,
        admission_nanoseconds: Option<&'a [u64]>,
        outcome_nanoseconds: Option<&'a [u64]>,
        collection_cycles: Option<u64>,
        collected_points: Option<usize>,
    }

    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .with_context(|| format!("create raw latency file {}", path.display()))?;
    let mut output = BufWriter::new(file);
    let series = rows
        .iter()
        .map(|row| Series {
            scenario: row.scenario_id,
            protocol: &row.protocol,
            collection_nanoseconds: row
                .collect
                .as_ref()
                .map(|data| data.collection_latency.nanos()),
            admission_nanoseconds: row.downlink.as_ref().map(|data| data.admission.nanos()),
            outcome_nanoseconds: row.downlink.as_ref().map(|data| data.outcomes.nanos()),
            collection_cycles: row.collect.as_ref().map(|data| data.cycles),
            collected_points: row.collect.as_ref().map(|data| data.sampled_points),
        })
        .collect::<Vec<_>>();
    serde_json::to_writer(&mut output, &series)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

fn print_collect_table(rows: &[BenchRow]) {
    let collect_rows: Vec<_> = rows.iter().filter(|r| r.collect.is_some()).collect();
    if collect_rows.is_empty() {
        return;
    }

    println!();
    println!("数据采集性能测试（Markdown 表格）");
    println!();
    println!("| 场景 | 协议 | Channel数量 | 每个Channel设备数 | 每个设备点位数 | 采集频率 | 总计点位 | 点位类型 | 实际采集周期 | 实际采集点值 | 周期平均耗时 | 周期 p50/p95/p99 | 周期最大耗时 | 内存使用(peak RSS) | CPU 使用(avg) | 网络带宽消耗 |");
    println!("|---:|---|---:|---:|---:|---|---:|---|---:|---:|---|---|---|---|---|---|");

    for r in collect_rows {
        let Some(c) = r.collect.as_ref() else {
            continue;
        };
        let mem = MetricsSummary::fmt_mib(c.peak_rss_bytes);
        let cpu = format!("{:.2}%", c.avg_cpu_pct);
        let rx = MetricsSummary::fmt_kb_per_sec(c.net_rx_bps);
        let tx = MetricsSummary::fmt_kb_per_sec(c.net_tx_bps);
        let bw = format!("receive：{} transmit：{}", rx, tx);
        let freq = format!("{} ms", c.period_ms);
        let percentile = c
            .collection_latency
            .percentiles()
            .map(fmt_duration_ms)
            .join(" / ");
        println!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            r.scenario_id,
            r.protocol,
            c.channel_count,
            c.devices_per_channel,
            c.points_per_device,
            freq,
            c.total_points,
            c.point_type,
            c.cycles,
            c.sampled_points,
            fmt_duration_ms(c.collection_latency.avg()),
            percentile,
            fmt_duration_ms(c.collection_latency.max()),
            mem,
            cpu,
            bw
        );
    }
}

fn print_downlink_table(rows: &[BenchRow]) {
    println!("\n持久控制结果（服务接受不代表现场值已到位）\n");
    println!("| 场景 | 协议 | 明确点位数 | 请求数 | 持久结果分类 | 登记平均耗时 | 结果最小/平均/p50/p95/p99/最大耗时 | 未观测结果数 | ");
    println!("|---:|---|---:|---:|---|---|---|---:|");
    for row in rows {
        let Some(data) = &row.downlink else {
            continue;
        };
        let states = data
            .states
            .iter()
            .map(|(state, count)| format!("{state}: {count}"))
            .collect::<Vec<_>>()
            .join(", ");
        let unobserved = data.states.get("outcomeNotObserved").copied().unwrap_or(0)
            + data
                .states
                .get("admissionNotConfirmed")
                .copied()
                .unwrap_or(0);
        let [p50, p95, p99] = data.outcomes.percentiles();
        let latency = [
            data.outcomes.min(),
            data.outcomes.avg(),
            p50,
            p95,
            p99,
            data.outcomes.max(),
        ]
        .map(fmt_duration_ms)
        .join(" / ");
        println!(
            "| {} | {} | {} | {} | {} | {} | {} | {} |",
            row.scenario_id,
            row.protocol,
            data.point_count,
            data.iterations,
            states,
            fmt_duration_ms(data.admission.avg()),
            latency,
            unobserved
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::anyhow::Result as AnyhowResult;

    #[test]
    fn control_workloads_require_explicit_persisted_ids_and_values_without_legacy_mapping(
    ) -> AnyhowResult<()> {
        let missing = Cli::try_parse_from(["bench", "--scenario", "7"])?;
        assert!(validate_control_args(&missing).is_err());
        assert!(missing.modbus_host.is_none() && missing.opcua_endpoint.is_none());
        assert!(
            Cli::try_parse_from(["bench", "--scenario", "7", "--downlink-points", "5"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["bench", "--scenario", "8", "--api-device-id-start", "1"])
                .is_err()
        );
        let valid = Cli::try_parse_from([
            "bench",
            "--scenario",
            "8",
            "--control-target",
            "1/7/17@1,2/9/81@9007199254740993",
            "--control-value-json",
            "true",
        ])?;
        validate_control_args(&valid)?;
        assert_eq!(
            valid.control_targets,
            vec!["1/7/17@1".parse()?, "2/9/81@9007199254740993".parse()?]
        );
        for rejected in [
            "17",
            "01/7/17@1",
            "1/7/17@0",
            "1/0/17@1",
            "1/7/17@9223372036854775808",
            "1/7/17@9.0",
        ] {
            assert!(Cli::try_parse_from([
                "bench",
                "--scenario",
                "7",
                "--control-target",
                rejected
            ])
            .is_err());
        }
        assert!(
            Cli::try_parse_from(["bench", "--scenario", "7", "--control-point-id", "17"]).is_err()
        );
        let duplicate = Cli::try_parse_from([
            "bench",
            "--scenario",
            "8",
            "--control-target",
            "1/7/17@1,2/9/17@2",
            "--control-value-json",
            "true",
        ])?;
        assert!(validate_control_args(&duplicate).is_err());
        Ok(())
    }
}
