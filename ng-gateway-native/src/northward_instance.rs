//! The original application's native service providers and their shared lifetime.

use crate::{
    extension::ExtensionStoreProvider, ingress::NorthwardIngressProvider,
    observer::ObserverProvider, point_metadata::PointMetadataProvider,
    runtime_changes::RuntimeChangeProvider,
};
use ng_gateway_domain::json_bound::{prefix_graph_bound, ValueBound};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    delivery_view::DeliveryView,
    ffi::northward_binary::{control_body, ValidatedBinaryFrame},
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

/// A syntactic prefix bound is available before an owned serde decode may
/// allocate arrays or maps. Also account for number text, typed strings and
/// simultaneous parser/enum buffering. The hot borrowed binary path skips it.
pub(crate) fn decoded_storage<T>(json: &[u8]) -> Option<ValueBound> {
    let graph = prefix_graph_bound(json)?;
    let variable = json.len().checked_mul(8)?.checked_add(size_of::<T>())?;
    let retained = graph.retained.checked_add(variable)?;
    let peak = graph.peak.checked_add(retained)?.checked_add(4096)?;
    Some(ValueBound { retained, peak })
}

pub(crate) struct DeliveryQuote {
    pub(crate) peak: usize,
    pub(crate) retained: usize,
}

impl DeliveryQuote {
    /// Bound the ABI v5 plugin receiving working peak and final retained footprint.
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
            DeliveryView::WritePointResponse(_)
            | DeliveryView::RpcResponse(_)
            | DeliveryView::Alarm(_) => {
                let charge = decoded_storage::<NorthwardData>(control_body(wire).ok()?)?;
                (charge.retained, charge.peak)
            }
        };
        if peak > original.limit() {
            return None;
        }
        Some(Self { peak, retained })
    }
}
