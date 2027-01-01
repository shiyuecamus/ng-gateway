//! Contracts for authenticated gateway metrics subscriptions.

pub mod snapshot;

use self::snapshot::{AppStatsView, ChannelStatsView, GatewayStatusView};
use super::connection::DecimalU64;
use serde::{Deserialize, Serialize, Serializer};
use uuid::Uuid;

/// The resource scope of an authenticated metrics subscription.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum MetricsScope {
    /// The complete gateway.
    Global,
    /// One southward channel.
    Channel,
    /// One northward application.
    App,
    /// Device rows belonging to one channel.
    Device,
}

/// Change the selection on a metrics connection.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum MetricsRequest {
    /// Start or update the selected subscription.
    Subscribe {
        /// Identity used to reject stale snapshots after a selection changes.
        request_id: String,
        /// Resource selected by this request.
        scope: MetricsScope,
        /// Resource identity for the three scoped subscriptions.
        id: Option<i32>,
        /// Requested update cadence in milliseconds.
        interval_ms: Option<DecimalU64>,
    },
    /// Remove the selected subscription or clear all selections.
    Unsubscribe {
        /// Identity of the subscription update.
        request_id: String,
        /// Scope to remove when provided.
        scope: Option<MetricsScope>,
        /// Scoped resource to remove when provided.
        id: Option<i32>,
    },
}

/// Signed metrics values keep their exact decimal representation on the wire.
#[derive(Default)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(transparent))]
pub struct DecimalI64(
    #[cfg_attr(test, schemars(schema_with = "super::schema::size_schema"))] pub i64,
);

impl Serialize for DecimalI64 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

/// Resource-specific data that belongs to one metrics snapshot.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "scope", rename_all = "lowercase")]
pub enum MetricsPayload<DeviceRows> {
    /// Gateway-wide status and counters.
    Global {
        /// Current gateway view.
        data: GatewayStatusView,
    },
    /// Metrics for the selected southward channel.
    Channel {
        /// Selected channel identity.
        id: i32,
        /// Current channel view.
        data: ChannelStatsView,
    },
    /// Metrics for the selected northward application.
    App {
        /// Selected application identity.
        id: i32,
        /// Current application view.
        data: AppStatsView,
    },
    /// Per-device metrics within the selected channel.
    Device {
        /// Channel identity used for the device selection.
        id: i32,
        /// Rows borrowed by the live serializer.
        data: DeviceRows,
    },
}

/// Subscription acknowledgments and coalesced snapshots for an authorized connection.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MetricsResponse<'a, DeviceRows> {
    /// Acknowledge a successfully applied selection change.
    Subscribed {
        /// Request that changed the selection.
        request_id: &'a str,
        #[cfg_attr(test, schemars(with = "String"))]
        subscription_id: Uuid,
        /// Affected scope, absent when all selections are removed.
        scope: Option<MetricsScope>,
        /// Selected resource identity when applicable.
        id: Option<i32>,
    },
    /// Report the latest state for one selected resource.
    Snapshot {
        /// Selection that owns this observation.
        request_id: &'a str,
        #[cfg_attr(test, schemars(with = "String"))]
        subscription_id: Uuid,
        /// One independent, fully applied snapshot per transfer.
        #[cfg_attr(test, schemars(with = "String"))]
        transfer_id: Uuid,
        /// Gateway observation time as Unix milliseconds.
        ts: DecimalI64,
        /// Scope, resource identity and matching data.
        #[serde(flatten)]
        payload: &'a MetricsPayload<DeviceRows>,
    },
}

#[cfg(test)]
mod tests {
    use super::{
        snapshot::{
            AppMetricsView, AppStatsView, ChannelStatsView, DeviceRuntimeView, DeviceStatsView,
            GatewayMetricsView, GatewayStateView, GatewayStatusView, NorthwardMetricsView,
            SystemInfoView,
        },
        DecimalI64, DecimalU64, MetricsPayload, MetricsRequest, MetricsResponse, MetricsScope,
        Uuid,
    };
    use crate::management::{
        connection::{fixtures::state, StreamRequest},
        schema,
    };
    use chrono::{DateTime, Duration};
    use schemars::JsonSchema;
    use serde::Serialize;
    use serde_json::{json, Error as JsonError, Value};
    use std::{env, error::Error, path::Path};

    #[derive(JsonSchema, Serialize)]
    #[schemars(deny_unknown_fields)]
    struct DeviceRows {
        rows: Vec<DeviceStatsView<'static>>,
    }

    fn gateway_view() -> GatewayStatusView {
        GatewayStatusView {
            state: GatewayStateView::Running,
            metrics: GatewayMetricsView {
                uptime: Duration::milliseconds(1500).into(),
                total_collections: DecimalU64(u64::MAX),
                network_bytes_sent: DecimalU64(9_007_199_254_740_993),
                ..Default::default()
            },
            southward_metrics: Default::default(),
            northward_metrics: NorthwardMetricsView {
                total_apps: DecimalU64(1),
                active_apps: DecimalU64(1),
                total_events_received: DecimalU64(2),
                total_data_routed: DecimalU64(2),
                routing_errors: DecimalU64(0),
                last_update: None,
            },
            collector_metrics: Default::default(),
            version: "wire-fixture".into(),
            system_info: SystemInfoView {
                os_type: "fixture".into(),
                os_arch: "fixture".into(),
                hostname: None,
                cpu_cores: DecimalU64(4),
                total_memory: DecimalU64(9_007_199_254_740_993),
                used_memory: DecimalU64(1024),
                memory_usage_percent: 10.0,
                cpu_usage_percent: 20.0,
                total_disk: DecimalU64(2048),
                used_disk: DecimalU64(1024),
                disk_usage_percent: 50.0,
            },
        }
    }

    fn snapshots() -> Result<Vec<Value>, JsonError> {
        let now = DateTime::UNIX_EPOCH;
        [
            MetricsPayload::Global {
                data: gateway_view(),
            },
            MetricsPayload::Channel {
                id: 7,
                data: ChannelStatsView {
                    channel_id: 7,
                    name: "meter".into(),
                    driver_name: "fixture".into(),
                    state: state(),
                    device_count: DecimalU64(1),
                    metrics: Default::default(),
                    control_metrics: None,
                    created_at: now,
                    last_activity: now,
                },
            },
            MetricsPayload::App {
                id: 8,
                data: AppStatsView {
                    app_id: 8,
                    plugin_id: 1,
                    name: "export".into(),
                    actor_state: 2,
                    connection_state: state(),
                    metrics: AppMetricsView {
                        messages_sent: DecimalU64(9_007_199_254_740_993),
                        messages_dropped: DecimalU64(0),
                        errors: DecimalU64(0),
                        retries: DecimalU64(0),
                        last_sent: Some(now),
                        last_error: None,
                        avg_latency_ms: 0.5,
                    },
                },
            },
            MetricsPayload::Device {
                id: 7,
                data: DeviceRows {
                    rows: vec![DeviceStatsView {
                        device_id: 11,
                        channel_id: 7,
                        device_name: "meter",
                        device_type: "fixture",
                        runtime_state: Some(DeviceRuntimeView::Active),
                        collect_success_total: DecimalU64(u64::MAX),
                        ..Default::default()
                    }],
                },
            },
        ]
        .into_iter()
        .map(|payload| {
            serde_json::to_value(MetricsResponse::Snapshot {
                request_id: "metrics",
                subscription_id: Uuid::from_u128(1),
                transfer_id: Uuid::from_u128(2),
                ts: DecimalI64(i64::MIN),
                payload: &payload,
            })
        })
        .collect()
    }

    #[test]
    fn metrics_matches_wire() -> Result<(), Box<dyn Error>> {
        let request: MetricsRequest = serde_json::from_value(json!({
            "type":"subscribe","request_id":"metrics","scope":"channel","id":7,
            "interval_ms":"18446744073709551615"
        }))?;
        assert!(matches!(request, MetricsRequest::Subscribe {
            request_id, scope: MetricsScope::Channel, id: Some(7), interval_ms: Some(DecimalU64(u64::MAX))
        } if request_id == "metrics"));
        for invalid in [
            json!({"type":"subscribe","requestId":"legacy","scope":"global"}),
            json!({"type":"subscribe","request_id":"metrics","scope":"global","interval_ms":200}),
            json!({"type":"subscribe","request_id":"metrics","scope":"global","principal":1}),
        ] {
            assert!(serde_json::from_value::<MetricsRequest>(invalid).is_err());
        }

        let frames = snapshots()?;
        assert_eq!(frames[0]["ts"], i64::MIN.to_string());
        assert_eq!(
            frames[0]["data"]["metrics"]["total_collections"],
            u64::MAX.to_string()
        );
        assert_eq!(
            frames[0]["data"]["metrics"]["uptime"],
            json!({"seconds":"1","nanoseconds":500_000_000})
        );
        assert_eq!(frames[1]["id"], 7);
        assert_eq!(
            frames[2]["data"]["connection_state"]["attempt"],
            u64::MAX.to_string()
        );
        assert_eq!(frames[3]["data"]["rows"][0]["runtime_state"], "active");
        let ack = serde_json::to_value(MetricsResponse::<DeviceRows>::Subscribed {
            request_id: "metrics",
            subscription_id: Uuid::from_u128(1),
            scope: None,
            id: None,
        })?;
        let (mut input, mut output) =
            schema::roots::<StreamRequest<MetricsRequest>, MetricsResponse<'_, DeviceRows>>()?;
        input["title"] = json!("WsMetricsRequest");
        output["title"] = json!("WsMetricsView");
        if let Some(path) = env::var_os("NG_GATEWAY_METRICS_STREAM_SCHEMA_OUTPUT") {
            schema::write(
                Path::new(&path),
                &input,
                &output,
                &json!({ "ack": ack, "snapshots": frames }),
            )?;
        }
        Ok(())
    }
}
