//! CJ/T188 currently has no implemented downlink service or verified control scope.

use ng_gateway_models::control::binding::{ControlBinding, PhysicalAuthorityId};
use ng_gateway_sdk::{
    control::ControlBindingRequest,
    error::{DriverError, DriverResult},
};

pub(crate) fn resolve(
    _: PhysicalAuthorityId,
    _: ControlBindingRequest<'_>,
) -> DriverResult<ControlBinding> {
    Err(DriverError::ConfigurationError(
        "CJ/T188 downlink is not implemented; no physical control binding can be authorized".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Cjt188Device, Cjt188Point};
    use ng_gateway_models::{
        control::binding::ControlBindingError,
        value::{data_type::DataType, NGValue},
    };
    use ng_gateway_sdk::{
        southward::types::{AccessMode, DataPointType, Status},
        transform::Transform,
    };
    use ng_proto_cjt188::identity::MeterType;

    #[test]
    fn marking_a_point_writeable_does_not_invent_control_support() -> DriverResult<()> {
        let device = Cjt188Device {
            id: 1,
            channel_id: 1,
            device_name: "meter".into(),
            device_type: "water".into(),
            status: Status::Enabled,
            meter_type: MeterType::COLD_WATER,
            address: "00000000000001"
                .parse()
                .expect("valid CJ/T188 fixture address"),
        };
        let point = Cjt188Point {
            id: 1,
            device_id: 1,
            name: "writable-looking".into(),
            key: "editable".into(),
            r#type: DataPointType::Telemetry,
            data_type: DataType::UInt32,
            access_mode: AccessMode::Write,
            unit: None,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            di: 0x901f,
            field_key: "current_flow".into(),
        };
        let authority = "00000000-0000-4000-8000-000000000001".parse().map_err(
            |error: ControlBindingError| DriverError::ValidationError(error.to_string()),
        )?;
        assert!(matches!(
            resolve(
                authority,
                ControlBindingRequest::Point {
                    device: &device,
                    point: &point,
                    value: &NGValue::UInt32(1)
                }
            ),
            Err(DriverError::ConfigurationError(_))
        ));
        Ok(())
    }
}
