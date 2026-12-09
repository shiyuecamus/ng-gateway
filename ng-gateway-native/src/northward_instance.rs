//! The original application's native service providers and their shared lifetime.

use crate::{
    extension::ExtensionStoreProvider, ingress::NorthwardIngressProvider,
    observer::ObserverProvider, point_metadata::PointMetadataProvider,
    runtime_changes::RuntimeChangeProvider,
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    delivery_view::DeliveryView, ffi::northward_binary::ValidatedBinaryFrame,
    northward::NorthwardData,
};
use std::mem::size_of;

/// Installed capability owners retained by the host through creation and the live instance.
pub struct NorthwardServices {
    pub app_id: i32,
    pub extension: ExtensionStoreProvider,
    pub metadata: PointMetadataProvider,
    pub changes: RuntimeChangeProvider,
    pub observer: ObserverProvider,
    pub ingress: NorthwardIngressProvider,
}

pub(crate) struct DeliveryQuote {
    pub(crate) peak: usize,
    pub(crate) retained: usize,
}

impl DeliveryQuote {
    /// Bound the ABI v3 plugin receiving working peak and final retained footprint.
    ///
    /// Hot-path frames (`Telemetry`, `Attributes`, `DeviceConnected`, `DeviceDisconnected`)
    /// are validated in-place with zero allocations and copied once into one exact-sized
    /// [`ValidatedBinaryFrame`], eliminating materialized `Vec<PointSample>` overhead (D2).
    pub(crate) fn measure(
        original: &ByteBudget,
        wire: &[u8],
        view: DeliveryView<'_>,
    ) -> Option<Self> {
        let (retained, peak) = match view {
            DeliveryView::Telemetry(_)
            | DeliveryView::Attributes(_)
            | DeliveryView::DeviceConnected(_)
            | DeliveryView::DeviceDisconnected(_) => {
                let retained = size_of::<ValidatedBinaryFrame>().checked_add(wire.len())?;
                let peak = retained.checked_add(1024)?;
                (retained, peak)
            }
            DeliveryView::WritePointResponse(response) => {
                let text = response
                    .device_name
                    .len()
                    .checked_add(response.point_key.len())?;
                let typed = text
                    .checked_add(6 * size_of::<usize>())?
                    .checked_add(wire.len().checked_mul(2)?)?;
                let retained = size_of::<NorthwardData>()
                    .checked_add(typed)?
                    .max(wire.len());
                let peak = retained
                    .checked_add(wire.len().checked_add(4096)?)?
                    .checked_add(typed)?;
                (retained, peak)
            }
            DeliveryView::RpcResponse(_) | DeliveryView::Alarm(_) => {
                let typed = wire.len().checked_mul(4)?;
                let retained = size_of::<NorthwardData>()
                    .checked_add(typed)?
                    .max(wire.len());
                let peak = retained
                    .checked_add(wire.len().checked_add(4096)?)?
                    .checked_add(typed)?;
                (retained, peak)
            }
        };
        if peak > original.limit() {
            return None;
        }
        Some(Self { peak, retained })
    }
}
