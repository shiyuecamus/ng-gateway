//! Pure output views for the four metrics scopes.

use super::{
    super::connection::{ConnectionStateView, DecimalU64},
    DecimalI64,
};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

/// Preserve the signed whole seconds and fractional nanoseconds of a measured interval.
#[derive(Default, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct MetricsDuration {
    /// Whole seconds in canonical decimal text.
    pub seconds: DecimalI64,
    /// Signed fractional nanoseconds.
    pub nanoseconds: i32,
}

impl From<Duration> for MetricsDuration {
    fn from(value: Duration) -> Self {
        Self {
            seconds: DecimalI64(value.num_seconds()),
            nanoseconds: value.subsec_nanos(),
        }
    }
}

/// The gateway's operational state at the selected observation.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(rename_all = "snake_case")]
pub enum GatewayStateView {
    /// Startup has not started.
    Uninitialized,
    /// Gateway dependencies are being started.
    Initializing,
    /// The gateway is processing its configured workload.
    Running,
    /// The gateway is entering its paused state.
    Pausing,
    /// The gateway is temporarily paused.
    Paused,
    /// The gateway is retiring its active owners.
    Stopping,
    /// The gateway has stopped.
    Stopped,
    /// The current lifecycle failure.
    Error {
        /// Operator-facing diagnostic from the gateway state.
        message: String,
        /// Whether the original failure is marked recoverable.
        recoverable: bool,
    },
    /// The gateway is in maintenance mode.
    Maintenance,
}

/// The current runtime state of an initialized device.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeviceRuntimeView {
    /// The device is not collecting.
    Inactive,
    /// The device is operational.
    Active,
    /// The device is in an error state.
    Error,
    /// The device is in maintenance mode.
    Maintenance,
}

/// Gateway-wide counts, resource usage and collection rates.
#[derive(Default, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct GatewayMetricsView {
    /// System uptime.
    pub uptime: MetricsDuration,
    /// Channel metrics.
    pub total_channels: DecimalU64,
    /// Connected channels.
    pub connected_channels: DecimalU64,
    /// Device metrics.
    pub total_devices: DecimalU64,
    /// Active devices.
    pub active_devices: DecimalU64,
    /// Total data points.
    pub total_data_points: DecimalU64,
    /// Collection metrics.
    pub total_collections: DecimalU64,
    /// Successful collections.
    pub successful_collections: DecimalU64,
    /// Failed collections.
    pub failed_collections: DecimalU64,
    /// Timeout collections.
    pub timeout_collections: DecimalU64,
    /// Average collection time in milliseconds.
    pub average_collection_time_ms: f64,
    /// Number of active collection tasks.
    pub active_tasks: DecimalU64,
    /// Performance metrics.
    /// Gateway process RSS memory in bytes (best-effort).
    pub memory_usage: DecimalU64,
    /// Cpu usage.
    pub cpu_usage: f64,
    /// Network bytes sent.
    pub network_bytes_sent: DecimalU64,
    /// Network bytes received.
    pub network_bytes_received: DecimalU64,
    /// Error metrics.
    pub total_errors: DecimalU64,
    /// Error rate (errors per minute).
    pub error_rate: f64,
    /// Last update timestamp.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub last_update: Option<DateTime<Utc>>,
}

/// A complete observation of gateway and subsystem metrics.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct GatewayStatusView {
    /// Gateway running state.
    pub state: GatewayStateView,
    /// Gateway-level aggregated metrics snapshot.
    pub metrics: GatewayMetricsView,
    /// Southward (data collection) subsystem metrics snapshot.
    pub southward_metrics: SouthwardMetricsView,
    /// Northward (data forwarding) subsystem metrics snapshot.
    pub northward_metrics: NorthwardMetricsView,
    /// Collection engine metrics snapshot.
    pub collector_metrics: CollectorMetricsView,
    /// Gateway version.
    pub version: String,
    /// System information snapshot.
    pub system_info: SystemInfoView,
}

/// System resource observations at the snapshot time.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct SystemInfoView {
    /// Operating system type (e.g., "Linux", "Windows", "macOS").
    pub os_type: String,
    /// Operating system architecture (e.g., "x86_64", "aarch64").
    pub os_arch: String,
    /// Hostname.
    pub hostname: Option<String>,
    /// Number of CPU cores.
    pub cpu_cores: DecimalU64,
    /// Total memory in bytes.
    pub total_memory: DecimalU64,
    /// Used memory in bytes.
    pub used_memory: DecimalU64,
    /// Memory usage percentage (0-100).
    pub memory_usage_percent: f64,
    /// CPU usage percentage (0-100).
    pub cpu_usage_percent: f64,
    /// Total disk space in bytes.
    pub total_disk: DecimalU64,
    /// Used disk space in bytes.
    pub used_disk: DecimalU64,
    /// Disk usage percentage (0-100).
    pub disk_usage_percent: f64,
}

/// Cumulative operations and transport metrics for one channel.
#[derive(Default, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ChannelMetricsView {
    /// Total southward I/O operations (collect + control-plane), best-effort.
    pub total_operations: DecimalU64,
    /// Successful operations.
    pub successful_operations: DecimalU64,
    /// Failed operations.
    pub failed_operations: DecimalU64,
    /// Average response time.
    pub average_response_time: MetricsDuration,
    /// Last operation time.
    pub last_operation_time: MetricsDuration,
    /// Bytes sent.
    pub bytes_sent: DecimalU64,
    /// Bytes received.
    pub bytes_received: DecimalU64,
    /// Reconnection count.
    pub reconnection_count: u32,
    /// Total points read successfully by collection (cumulative).
    pub point_read_success_total: DecimalU64,
    /// Total points read failed by collection (cumulative).
    pub point_read_fail_total: DecimalU64,
    /// Total points read timed out by collection (cumulative).
    pub point_read_timeout_total: DecimalU64,
    /// Total times the channel entered `Failed(_)` (cumulative).
    pub connect_failed_count: DecimalU64,
    /// Total disconnect transitions from `Connected` (cumulative).
    pub disconnect_count: DecimalU64,
    /// Last connection state change time (best-effort).
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub last_state_change_at: Option<DateTime<Utc>>,
    /// Total successful publish attempts from driver (cumulative).
    pub report_publish_success_total: DecimalU64,
    /// Total dropped publish attempts due to backpressure (QueueFull) (cumulative).
    pub report_publish_dropped_total: DecimalU64,
    /// Total failed publish attempts (Closed/other) (cumulative).
    pub report_publish_fail_total: DecimalU64,
    /// Last successfully published report time (best-effort).
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub last_report_at: Option<DateTime<Utc>>,
}

/// Write and execute activity for one channel.
#[derive(Default, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ControlMetricsView {
    /// Write success total.
    pub write_success_total: DecimalU64,
    /// Write fail total.
    pub write_fail_total: DecimalU64,
    /// Write timeout total.
    pub write_timeout_total: DecimalU64,
    /// Average queue wait time (ms), derived from histogram sum/count (best-effort).
    pub write_queue_wait_avg_ms: f64,
    /// Average driver execution time (ms), derived from histogram sum/count (best-effort).
    pub write_execute_avg_ms: f64,
    /// Execute success total.
    pub execute_success_total: DecimalU64,
    /// Execute fail total.
    pub execute_fail_total: DecimalU64,
    /// Execute timeout total.
    pub execute_timeout_total: DecimalU64,
    /// Average driver execution time (ms), derived from histogram sum/count (best-effort).
    pub execute_avg_ms: f64,
}

/// One permitted device row with its current collection metrics.
#[derive(Serialize)]
#[cfg_attr(
    test,
    derive(Default, schemars::JsonSchema),
    schemars(deny_unknown_fields)
)]
pub struct DeviceStatsView<'a> {
    /// Device id.
    pub device_id: i32,
    /// Channel id.
    pub channel_id: i32,
    /// Device name.
    pub device_name: &'a str,
    /// Device type.
    pub device_type: &'a str,
    /// Administrative status of the device.
    pub status: i32,
    /// Runtime state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_state: Option<DeviceRuntimeView>,
    /// Collect success total.
    pub collect_success_total: DecimalU64,
    /// Collect fail total.
    pub collect_fail_total: DecimalU64,
    /// Collect timeout total.
    pub collect_timeout_total: DecimalU64,
    /// EWMA of collection latency (best-effort), milliseconds.
    pub avg_collect_latency_ms: DecimalU64,
    /// Last collection latency (best-effort), milliseconds.
    pub last_collect_latency_ms: DecimalU64,
    /// Report success total.
    pub report_success_total: DecimalU64,
    /// Report dropped total.
    pub report_dropped_total: DecimalU64,
    /// Report fail total.
    pub report_fail_total: DecimalU64,
    /// Unix timestamp in milliseconds (best-effort).
    pub last_report_ms: DecimalU64,
    /// Unix timestamp in milliseconds (best-effort).
    pub last_activity_ms: DecimalU64,
}

/// Topology totals across southward channels.
#[derive(Default, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct SouthwardMetricsView {
    /// Channel metrics.
    pub total_channels: DecimalU64,
    /// Connected channels.
    pub connected_channels: DecimalU64,
    /// Device metrics.
    pub total_devices: DecimalU64,
    /// Active devices.
    pub active_devices: DecimalU64,
    /// Total data points.
    pub total_data_points: DecimalU64,
    /// Total actions.
    pub total_actions: DecimalU64,
    /// Average points per device.
    pub average_points_per_device: f64,
    /// Last update.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub last_update: Option<DateTime<Utc>>,
}

/// Collection work and retry totals from the collector.
#[derive(Default, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct CollectorMetricsView {
    /// Total number of collections started.
    pub total_collections: DecimalU64,
    /// Total number of successful collections.
    pub successful_collections: DecimalU64,
    /// Total number of failed collections.
    pub failed_collections: DecimalU64,
    /// Total number of timeouts.
    pub timeout_collections: DecimalU64,
    /// Average collection time in milliseconds.
    pub average_collection_time_ms: f64,
    /// Number of active collection tasks.
    pub active_tasks: DecimalU64,
    /// Batch processing efficiency.
    pub batch_efficiency: f64,
    /// Current semaphore permits.
    pub current_permits: DecimalU64,
    /// Available semaphore permits.
    pub available_permits: DecimalU64,
    /// Total retries performed by the collector (cumulative).
    pub retries_total: DecimalU64,
    /// Retries triggered by timeouts (cumulative).
    pub retries_timeout_total: DecimalU64,
    /// Retries triggered by driver errors (cumulative).
    pub retries_error_total: DecimalU64,
}

/// Publication activity for one installed application.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AppMetricsView {
    /// Messages sent.
    pub messages_sent: DecimalU64,
    /// Messages dropped.
    pub messages_dropped: DecimalU64,
    /// Errors.
    pub errors: DecimalU64,
    /// Retries.
    pub retries: DecimalU64,
    /// Last sent.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub last_sent: Option<DateTime<Utc>>,
    /// Last error.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub last_error: Option<DateTime<Utc>>,
    /// Avg latency ms.
    pub avg_latency_ms: f64,
}

/// Publication and routing totals across northward applications.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct NorthwardMetricsView {
    /// Total apps.
    pub total_apps: DecimalU64,
    /// Active apps.
    pub active_apps: DecimalU64,
    /// Total events received.
    pub total_events_received: DecimalU64,
    /// Total data routed.
    pub total_data_routed: DecimalU64,
    /// Routing errors.
    pub routing_errors: DecimalU64,
    /// Last update.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub last_update: Option<DateTime<Utc>>,
}

/// An authorized channel's identity, connection health and metrics.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ChannelStatsView {
    /// Channel ID.
    pub channel_id: i32,
    /// Channel name.
    pub name: String,
    /// Driver name.
    pub driver_name: String,
    /// Connection state.
    pub state: ConnectionStateView,
    /// Number of devices on this channel.
    pub device_count: DecimalU64,
    /// Performance metrics snapshot.
    pub metrics: ChannelMetricsView,
    /// Optional control-plane metrics snapshot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control_metrics: Option<ControlMetricsView>,
    /// Timestamps.
    #[cfg_attr(test, schemars(with = "String"))]
    pub created_at: DateTime<Utc>,
    /// Last activity.
    #[cfg_attr(test, schemars(with = "String"))]
    pub last_activity: DateTime<Utc>,
}

/// An authorized application's connection health and publication metrics.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AppStatsView {
    /// App ID.
    pub app_id: i32,
    /// Plugin ID.
    pub plugin_id: i32,
    /// App name.
    pub name: String,
    /// App actor state (lifecycle: starting/running/stopping).
    pub actor_state: u8,
    /// Unified connection state snapshot for this app (plugin supervision loop).
    pub connection_state: ConnectionStateView,
    /// Performance metrics snapshot.
    pub metrics: AppMetricsView,
}
