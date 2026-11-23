//! Protocol adapters for benchmark harness.
//!
//! This module provides a unified way to create driver instances, build runtime
//! device/point topologies, and run collection operations across different
//! southward protocols (e.g. Modbus, OPC UA).

#[cfg(feature = "modbus")]
pub mod modbus;
#[cfg(feature = "opcua")]
pub mod opcua;

use ng_gateway_sdk::{
    error::DriverResult,
    southward::{Driver, RuntimeDevice, RuntimePoint},
};
use std::{
    fmt::{self, Debug, Formatter},
    sync::Arc,
};

/// A pre-built grouping item for `collect_data`: (device, points_of_device).
///
/// # Rationale
/// This type alias keeps signatures readable and avoids `clippy::type_complexity`
/// in the benchmark harness code.
pub type PointsByDeviceItem = (Arc<dyn RuntimeDevice>, Arc<[Arc<dyn RuntimePoint>]>);

/// Points grouped by device for efficient `collect_data` calls.
pub type PointsByDevice = Vec<PointsByDeviceItem>;

/// A single channel runtime unit under test: driver + runtime objects.
pub struct ChannelRuntime {
    /// Channel index in the benchmark scenario (0-based).
    pub channel_idx: usize,
    /// The driver instance for this channel.
    pub driver: ng_gateway_runtime::allocation::Shared<dyn Driver>,
    /// Business devices attached to this channel.
    pub devices: Vec<Arc<dyn RuntimeDevice>>,
    /// Points grouped by device id, pre-built as Arc slices for collect calls.
    pub points_by_device: PointsByDevice,
}

impl Debug for ChannelRuntime {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelRuntime")
            .field("channel_idx", &self.channel_idx)
            .field("devices", &self.devices.len())
            .field("points_by_device", &self.points_by_device.len())
            .finish()
    }
}

impl ChannelRuntime {
    /// Start the driver.
    pub async fn start(&self) -> DriverResult<()> {
        self.driver.start().await
    }

    /// Stop the driver.
    pub async fn stop(&self) -> DriverResult<()> {
        self.driver.stop().await
    }

    /// Perform one collection cycle for this channel.
    pub async fn collect_once(
        &self,
    ) -> DriverResult<ng_gateway_sdk::collection::CollectionOutcome> {
        let context = ng_gateway_sdk::collection::CollectionContext::new(
            ng_gateway_sdk::collection::CollectionIdentity {
                generation: ng_gateway_sdk::ingress::IngressGeneration {
                    config_epoch: 1,
                    session_epoch: 1,
                },
                attempt: 1,
            },
            ng_gateway_sdk::collection::plan::CollectionPlan::from_items(
                &self.points_by_device,
                ng_gateway_runtime::admission::ByteBudget::try_new(16 * 1024 * 1024)
                    .map_err(|_| ng_gateway_sdk::error::DriverError::ServiceUnavailable)?,
            )?,
            std::time::Instant::now() + std::time::Duration::from_secs(30),
            tokio_util::sync::CancellationToken::new(),
        )?;
        self.driver
            .collect_data(&self.points_by_device, context)
            .await
    }
}
