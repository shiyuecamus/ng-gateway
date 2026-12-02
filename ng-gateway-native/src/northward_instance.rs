//! The original application's native service providers and their shared lifetime.

use crate::{
    extension::ExtensionStoreProvider, ingress::NorthwardIngressProvider,
    observer::ObserverProvider, point_metadata::PointMetadataProvider,
    runtime_changes::RuntimeChangeProvider,
};
use ng_gateway_domain::json_bound::value_bound_from_slice;
use ng_gateway_models::sample::PointSample;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::northward::NorthwardData;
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
    /// Bound the closed typed decoder and the payload that remains after JSON scratch drops.
    pub(crate) fn measure(
        original: &ByteBudget,
        wire: &[u8],
        data: &NorthwardData,
    ) -> Option<Self> {
        // Match the original JSON receiver's Serde scratch and diagnostic envelope.
        let scratch = wire.len().checked_mul(10)?.checked_add(4096)?;
        let measurement = original.reserve(scratch)?;
        let graph = value_bound_from_slice(wire, 0).ok()?;
        drop(measurement);
        let typed = match data {
            NorthwardData::Telemetry(telemetry) => sample_bytes(&telemetry.values)?,
            NorthwardData::Attributes(attributes) => [
                &attributes.client_attributes,
                &attributes.shared_attributes,
                &attributes.server_attributes,
            ]
            .into_iter()
            .try_fold(0usize, |bytes, samples| {
                bytes.checked_add(sample_bytes(samples)?)
            })?,
            NorthwardData::WritePointResponse(response) => {
                let text = response
                    .device_name
                    .len()
                    .checked_add(response.point_key.len())?;
                text.checked_add(6 * size_of::<usize>())?
            }
            NorthwardData::DeviceConnected(_)
            | NorthwardData::DeviceDisconnected(_)
            | NorthwardData::RpcResponse(_)
            | NorthwardData::Alarm(_) => 0,
        };
        let retained = graph.retained.checked_add(typed)?.max(wire.len());
        let peak = graph
            .peak
            .checked_add(scratch)?
            .checked_add(typed.checked_mul(2)?)?
            .max(retained);
        Some(Self { peak, retained })
    }
}

fn sample_bytes(samples: &[PointSample]) -> Option<usize> {
    if samples.is_empty() {
        return Some(0);
    }
    let capacity = samples.len().max(4).checked_next_power_of_two()?;
    let storage = capacity.checked_mul(size_of::<PointSample>())?;
    samples.iter().try_fold(storage, |bytes, sample| {
        bytes.checked_add(sample.retained_heap_bytes()?)
    })
}
