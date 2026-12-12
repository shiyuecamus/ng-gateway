//! Read-only observation of the original Gateway runtime and installed resources.

use crate::{
    core::metrics::{
        ChannelStatsSnapshot, DeviceStatsSnapshot, GatewayStatusSnapshot, NorthwardAppStatsSnapshot,
    },
    error::NGResult,
    web::PrometheusTextPayload,
};
use async_trait::async_trait;
use std::num::NonZeroU64;

/// Runtime metrics for gateway, channel, device and application subscriptions.
#[async_trait]
pub trait MetricsSource: Send + Sync + 'static {
    /// Export Prometheus metrics in text exposition format.
    ///
    /// Scrape-time resource sampling and encoding must use bounded work.
    async fn export_prometheus_metrics(&self) -> NGResult<PrometheusTextPayload>;

    /// Sample the current gateway state and aggregated statistics.
    async fn gateway_snapshot(&self) -> GatewayStatusSnapshot;

    /// Check whether a channel is installed in the current runtime.
    fn has_channel(&self, channel_id: i32) -> bool;

    /// Check whether an application is installed in the current runtime.
    fn has_app(&self, app_id: i32) -> bool;

    /// Capture the actor incarnation that supplies the application measurement.
    fn app_incarnation(&self, app_id: i32) -> Option<NonZeroU64>;

    /// Commit a ready transport write while all sampled application registrations are pinned.
    fn admit_apps(&self, apps: &[(i32, NonZeroU64)], commit: &mut dyn FnMut()) -> bool;

    /// Sample one installed channel.
    fn channel_snapshot(&self, channel_id: i32) -> Option<ChannelStatsSnapshot>;

    /// Sample one installed application.
    fn app_snapshot(&self, app_id: i32) -> Option<NorthwardAppStatsSnapshot>;

    /// Sample device rows within the caller's entry limit.
    fn device_snapshots(
        &self,
        channel_id: i32,
        max_entries: usize,
    ) -> Option<Vec<DeviceStatsSnapshot>>;
}
