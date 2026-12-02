//! Borrow or move admitted observations into the private metrics wire views.

use crate::api::boot::page_projection::connection_state;
use ng_gateway_contracts::management::{
    connection::DecimalU64,
    metrics::snapshot::{
        AppMetricsView, AppStatsView, ChannelMetricsView, ChannelStatsView, CollectorMetricsView,
        ControlMetricsView, DeviceRuntimeView, DeviceStatsView, GatewayMetricsView,
        GatewayStateView, GatewayStatusView, NorthwardMetricsView, SouthwardMetricsView,
        SystemInfoView,
    },
};
use ng_gateway_domain::{
    core::metrics::{
        ChannelStatsSnapshot, DeviceStatsSnapshot, GatewayStatusSnapshot, NorthwardAppStatsSnapshot,
    },
    enums::core::GatewayState,
};
use ng_gateway_sdk::southward::types::DeviceState;
use serde::{ser::SerializeSeq, Serialize, Serializer};

/// Compose the management view without duplicating any owned status strings.
pub(super) fn gateway(snapshot: GatewayStatusSnapshot) -> GatewayStatusView {
    let state = match snapshot.state {
        GatewayState::Uninitialized => GatewayStateView::Uninitialized,
        GatewayState::Initializing => GatewayStateView::Initializing,
        GatewayState::Running => GatewayStateView::Running,
        GatewayState::Pausing => GatewayStateView::Pausing,
        GatewayState::Paused => GatewayStateView::Paused,
        GatewayState::Stopping => GatewayStateView::Stopping,
        GatewayState::Stopped => GatewayStateView::Stopped,
        GatewayState::Error {
            message,
            recoverable,
        } => GatewayStateView::Error {
            message,
            recoverable,
        },
        GatewayState::Maintenance => GatewayStateView::Maintenance,
    };
    GatewayStatusView {
        state,
        metrics: GatewayMetricsView {
            uptime: snapshot.metrics.uptime.into(),
            total_channels: DecimalU64(snapshot.metrics.total_channels as u64),
            connected_channels: DecimalU64(snapshot.metrics.connected_channels as u64),
            total_devices: DecimalU64(snapshot.metrics.total_devices as u64),
            active_devices: DecimalU64(snapshot.metrics.active_devices as u64),
            total_data_points: DecimalU64(snapshot.metrics.total_data_points as u64),
            total_collections: DecimalU64(snapshot.metrics.total_collections),
            successful_collections: DecimalU64(snapshot.metrics.successful_collections),
            failed_collections: DecimalU64(snapshot.metrics.failed_collections),
            timeout_collections: DecimalU64(snapshot.metrics.timeout_collections),
            average_collection_time_ms: snapshot.metrics.average_collection_time_ms,
            active_tasks: DecimalU64(snapshot.metrics.active_tasks as u64),
            memory_usage: DecimalU64(snapshot.metrics.memory_usage),
            cpu_usage: snapshot.metrics.cpu_usage,
            network_bytes_sent: DecimalU64(snapshot.metrics.network_bytes_sent),
            network_bytes_received: DecimalU64(snapshot.metrics.network_bytes_received),
            total_errors: DecimalU64(snapshot.metrics.total_errors),
            error_rate: snapshot.metrics.error_rate,
            last_update: snapshot.metrics.last_update,
        },
        southward_metrics: SouthwardMetricsView {
            total_channels: DecimalU64(snapshot.southward_metrics.total_channels as u64),
            connected_channels: DecimalU64(snapshot.southward_metrics.connected_channels as u64),
            total_devices: DecimalU64(snapshot.southward_metrics.total_devices as u64),
            active_devices: DecimalU64(snapshot.southward_metrics.active_devices as u64),
            total_data_points: DecimalU64(snapshot.southward_metrics.total_data_points as u64),
            total_actions: DecimalU64(snapshot.southward_metrics.total_actions as u64),
            average_points_per_device: snapshot.southward_metrics.average_points_per_device,
            last_update: snapshot.southward_metrics.last_update,
        },
        northward_metrics: NorthwardMetricsView {
            total_apps: DecimalU64(snapshot.northward_metrics.total_apps),
            active_apps: DecimalU64(snapshot.northward_metrics.active_apps),
            total_events_received: DecimalU64(snapshot.northward_metrics.total_events_received),
            total_data_routed: DecimalU64(snapshot.northward_metrics.total_data_routed),
            routing_errors: DecimalU64(snapshot.northward_metrics.routing_errors),
            last_update: snapshot.northward_metrics.last_update,
        },
        collector_metrics: CollectorMetricsView {
            total_collections: DecimalU64(snapshot.collector_metrics.total_collections),
            successful_collections: DecimalU64(snapshot.collector_metrics.successful_collections),
            failed_collections: DecimalU64(snapshot.collector_metrics.failed_collections),
            timeout_collections: DecimalU64(snapshot.collector_metrics.timeout_collections),
            average_collection_time_ms: snapshot.collector_metrics.average_collection_time_ms,
            active_tasks: DecimalU64(snapshot.collector_metrics.active_tasks as u64),
            batch_efficiency: snapshot.collector_metrics.batch_efficiency,
            current_permits: DecimalU64(snapshot.collector_metrics.current_permits as u64),
            available_permits: DecimalU64(snapshot.collector_metrics.available_permits as u64),
            retries_total: DecimalU64(snapshot.collector_metrics.retries_total),
            retries_timeout_total: DecimalU64(snapshot.collector_metrics.retries_timeout_total),
            retries_error_total: DecimalU64(snapshot.collector_metrics.retries_error_total),
        },
        version: snapshot.version,
        system_info: SystemInfoView {
            os_type: snapshot.system_info.os_type,
            os_arch: snapshot.system_info.os_arch,
            hostname: snapshot.system_info.hostname,
            cpu_cores: DecimalU64(snapshot.system_info.cpu_cores as u64),
            total_memory: DecimalU64(snapshot.system_info.total_memory),
            used_memory: DecimalU64(snapshot.system_info.used_memory),
            memory_usage_percent: snapshot.system_info.memory_usage_percent,
            cpu_usage_percent: snapshot.system_info.cpu_usage_percent,
            total_disk: DecimalU64(snapshot.system_info.total_disk),
            used_disk: DecimalU64(snapshot.system_info.used_disk),
            disk_usage_percent: snapshot.system_info.disk_usage_percent,
        },
    }
}

/// Compose one authorized channel observation.
pub(super) fn channel(snapshot: ChannelStatsSnapshot) -> ChannelStatsView {
    ChannelStatsView {
        channel_id: snapshot.channel_id,
        name: snapshot.name,
        driver_name: snapshot.driver_name,
        state: connection_state(snapshot.state),
        device_count: DecimalU64(snapshot.device_count as u64),
        metrics: ChannelMetricsView {
            total_operations: DecimalU64(snapshot.metrics.total_operations),
            successful_operations: DecimalU64(snapshot.metrics.successful_operations),
            failed_operations: DecimalU64(snapshot.metrics.failed_operations),
            average_response_time: snapshot.metrics.average_response_time.into(),
            last_operation_time: snapshot.metrics.last_operation_time.into(),
            bytes_sent: DecimalU64(snapshot.metrics.bytes_sent),
            bytes_received: DecimalU64(snapshot.metrics.bytes_received),
            reconnection_count: snapshot.metrics.reconnection_count,
            point_read_success_total: DecimalU64(snapshot.metrics.point_read_success_total),
            point_read_fail_total: DecimalU64(snapshot.metrics.point_read_fail_total),
            point_read_timeout_total: DecimalU64(snapshot.metrics.point_read_timeout_total),
            connect_failed_count: DecimalU64(snapshot.metrics.connect_failed_count),
            disconnect_count: DecimalU64(snapshot.metrics.disconnect_count),
            last_state_change_at: snapshot.metrics.last_state_change_at,
            report_publish_success_total: DecimalU64(snapshot.metrics.report_publish_success_total),
            report_publish_dropped_total: DecimalU64(snapshot.metrics.report_publish_dropped_total),
            report_publish_fail_total: DecimalU64(snapshot.metrics.report_publish_fail_total),
            last_report_at: snapshot.metrics.last_report_at,
        },
        control_metrics: snapshot.control_metrics.map(|metrics| ControlMetricsView {
            write_success_total: DecimalU64(metrics.write_success_total),
            write_fail_total: DecimalU64(metrics.write_fail_total),
            write_timeout_total: DecimalU64(metrics.write_timeout_total),
            write_queue_wait_avg_ms: metrics.write_queue_wait_avg_ms,
            write_execute_avg_ms: metrics.write_execute_avg_ms,
            execute_success_total: DecimalU64(metrics.execute_success_total),
            execute_fail_total: DecimalU64(metrics.execute_fail_total),
            execute_timeout_total: DecimalU64(metrics.execute_timeout_total),
            execute_avg_ms: metrics.execute_avg_ms,
        }),
        created_at: snapshot.created_at,
        last_activity: snapshot.last_activity,
    }
}

/// Compose one authorized application observation.
pub(super) fn app(snapshot: NorthwardAppStatsSnapshot) -> AppStatsView {
    AppStatsView {
        app_id: snapshot.app_id,
        plugin_id: snapshot.plugin_id,
        name: snapshot.name,
        actor_state: snapshot.actor_state as u8,
        connection_state: connection_state(snapshot.connection_state),
        metrics: AppMetricsView {
            messages_sent: DecimalU64(snapshot.metrics.messages_sent),
            messages_dropped: DecimalU64(snapshot.metrics.messages_dropped),
            errors: DecimalU64(snapshot.metrics.errors),
            retries: DecimalU64(snapshot.metrics.retries),
            last_sent: snapshot.metrics.last_sent,
            last_error: snapshot.metrics.last_error,
            avg_latency_ms: snapshot.metrics.avg_latency_ms,
        },
    }
}

/// Serialize a bounded row set directly from its retained data.
#[derive(Serialize)]
pub(super) struct DeviceRows<'a> {
    /// The selected rows already admitted by the metrics owner.
    #[serde(serialize_with = "serialize_rows")]
    pub rows: &'a [DeviceStatsSnapshot],
}

fn serialize_rows<S: Serializer>(
    rows: &[DeviceStatsSnapshot],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut sequence = serializer.serialize_seq(Some(rows.len()))?;
    for row in rows {
        let runtime_state = row.runtime_state.map(|state| match state {
            DeviceState::Inactive => DeviceRuntimeView::Inactive,
            DeviceState::Active => DeviceRuntimeView::Active,
            DeviceState::Error => DeviceRuntimeView::Error,
            DeviceState::Maintenance => DeviceRuntimeView::Maintenance,
        });
        sequence.serialize_element(&DeviceStatsView {
            device_id: row.device_id,
            channel_id: row.channel_id,
            device_name: &row.device_name,
            device_type: &row.device_type,
            status: row.status,
            runtime_state,
            collect_success_total: DecimalU64(row.metrics.collect_success_total),
            collect_fail_total: DecimalU64(row.metrics.collect_fail_total),
            collect_timeout_total: DecimalU64(row.metrics.collect_timeout_total),
            avg_collect_latency_ms: DecimalU64(row.metrics.avg_collect_latency_ms),
            last_collect_latency_ms: DecimalU64(row.metrics.last_collect_latency_ms),
            report_success_total: DecimalU64(row.metrics.report_success_total),
            report_dropped_total: DecimalU64(row.metrics.report_dropped_total),
            report_fail_total: DecimalU64(row.metrics.report_fail_total),
            last_report_ms: DecimalU64(row.metrics.last_report_ms),
            last_activity_ms: DecimalU64(row.metrics.last_activity_ms),
        })?;
    }
    sequence.end()
}
