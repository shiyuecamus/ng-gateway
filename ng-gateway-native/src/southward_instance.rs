//! Pack the installed channel's original native models and host services.

use crate::{
    budget::HostBudgetProvider, ethernet_capture::EthernetCaptureProvider,
    observer::ObserverProvider, operation::NativeObject, plugin_identity::resident::ResidentImage,
    revocation::RevocationProvider, sample_batch::SampleBatchProvider,
    sample_generation::SampleGenerationProvider, transport_meter::TransportMeterProvider,
};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::ffi::abi::{
    NgNativeObject, NgSouthwardDevice, NG_OBJECT_DRIVER_CHANNEL, NG_OBJECT_DRIVER_DEVICE,
    NG_OBJECT_DRIVER_POINT, NG_STATUS_INVALID_BUFFER, NG_STATUS_RESOURCE_LIMIT,
};
use std::sync::Arc;

/// Actual original channel services kept live through native driver retirement.
pub struct SouthwardServices {
    pub pending_ingress: HostBudgetProvider,
    pub revocations: RevocationProvider,
    pub ethernet: EthernetCaptureProvider,
    pub generations: SampleGenerationProvider,
    pub samples: SampleBatchProvider,
    pub transport: TransportMeterProvider,
    pub observer: ObserverProvider,
}

/// Converted model objects from one image and the current configuration.
pub struct SouthwardTopology {
    pub channel: Shared<NativeObject>,
    pub devices: Buffer<SouthwardDeviceObjects>,
}

/// One converted device's original point objects.
pub struct SouthwardDeviceObjects {
    pub device: Shared<NativeObject>,
    pub points: Buffer<Shared<NativeObject>>,
}

impl SouthwardTopology {
    pub(crate) fn validate_image(&self, image: &Arc<ResidentImage>) -> Result<(), u32> {
        if !self
            .channel
            .is_driver_model_of(image, NG_OBJECT_DRIVER_CHANNEL)
            || self.devices.iter().any(|device| !device.belongs_to(image))
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        Ok(())
    }
}

impl SouthwardDeviceObjects {
    pub(crate) fn belongs_to(&self, image: &Arc<ResidentImage>) -> bool {
        self.device
            .is_driver_model_of(image, NG_OBJECT_DRIVER_DEVICE)
            && self
                .points
                .iter()
                .all(|point| point.is_driver_model_of(image, NG_OBJECT_DRIVER_POINT))
    }

    pub(crate) fn with_table<Output>(
        devices: &[Self],
        original: &ByteBudget,
        use_table: impl FnOnce(&[NgSouthwardDevice]) -> Output,
    ) -> Result<Output, u32> {
        let mut point_rows = Buffer::try_with_capacity(original, devices.len())
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        for device in devices {
            let row = Buffer::try_new(original, device.points.len(), |index| {
                device.points[index].borrow()
            })
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
            point_rows
                .try_push_with(|| row)
                .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        }
        let rows = Buffer::try_new(original, devices.len(), |index| {
            let points: &[NgNativeObject] = &point_rows[index];
            NgSouthwardDevice {
                device: devices[index].device.borrow(),
                points: points.as_ptr(),
                point_count: points.len() as u64,
            }
        })
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        Ok(use_table(&rows))
    }
}
