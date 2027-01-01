//! A DI identifies one physical layout within the channel's protocol edition
//! and native meter address. Logical gateway types may differ between aliases.

use crate::types::{
    BcdFormat, Dl645Channel, Dl645Device, Dl645FunctionCode, Dl645Parameter, Dl645Point,
    Dl645Version,
};
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::{
    admission::ByteBudget,
    allocation::Buffer,
    error::{DriverError, DriverResult},
    supervision::converter::Converted,
};
use ng_proto_dlt645::di::Di;

#[derive(PartialEq, Eq)]
enum Layout<'a> {
    Bcd(&'a BcdFormat),
    Scalar(DataType),
}

struct Binding<'a> {
    meter: [u8; 6],
    di: u32,
    layout: Layout<'a>,
}

fn conflict() -> DriverError {
    DriverError::ConfigurationError("invalid DL/T 645 physical field or model owner".into())
}

fn binding<'a>(
    version: Dl645Version,
    device: &Dl645Device,
    di: u32,
    kind: DataType,
    bcd: Option<&'a BcdFormat>,
) -> DriverResult<Binding<'a>> {
    Di(di)
        .width(version.into())
        .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
    let layout = match (bcd, kind) {
        (Some(format), kind) if kind.is_numeric() => Layout::Bcd(format),
        (None, DataType::Binary | DataType::String | DataType::Boolean) => Layout::Scalar(kind),
        _ => return Err(conflict()),
    };
    Ok(Binding {
        meter: *device.address.bytes(),
        di,
        layout,
    })
}

/// Validate the complete, already-converted channel. The temporary index
/// borrows native formats instead of copying field units or configuration.
pub(super) fn validate(models: &[Converted<'_>], original: &ByteBudget) -> DriverResult<()> {
    let Some((Converted::Channel(channel), members)) = models.split_first() else {
        return Err(conflict());
    };
    let channel = channel
        .downcast_ref::<Dl645Channel>()
        .ok_or_else(conflict)?;
    let version = channel.config.version;
    let count = members
        .iter()
        .try_fold(0_usize, |n, model| {
            n.checked_add(match model {
                Converted::Action(action) => action.input_parameters().len(),
                Converted::Point(_) => 1,
                _ => 0,
            })
        })
        .ok_or(DriverError::DataAdmission)?;
    let mut table =
        Buffer::try_with_capacity(original, count).map_err(|_| DriverError::DataAdmission)?;
    let mut selected = None;
    for &model in members {
        match model {
            Converted::Channel(_) => return Err(conflict()),
            Converted::Device(device) => {
                let device = device.downcast_ref::<Dl645Device>().ok_or_else(conflict)?;
                if device.channel_id != channel.id || !device.address.is_unicast() {
                    return Err(conflict());
                }
                selected = Some(device);
            }
            Converted::Point(point) => {
                let point = point.downcast_ref::<Dl645Point>().ok_or_else(conflict)?;
                let device = selected
                    .filter(|device| device.id == point.device_id)
                    .ok_or_else(conflict)?;
                if let (Some(unit), Some(format)) = (&point.unit, &point.bcd) {
                    if point.transform.is_identity_numeric() && *unit != format.unit {
                        return Err(DriverError::ConfigurationError(
                            "DL/T 645 point and native unit disagree without a conversion".into(),
                        ));
                    }
                }
                let field = binding(
                    version,
                    device,
                    point.di,
                    point.data_type,
                    point.bcd.as_ref(),
                )?;
                table
                    .try_push_with(|| field)
                    .map_err(|_| DriverError::DataAdmission)?;
            }
            Converted::Action(action) => {
                let device = selected
                    .filter(|device| device.id == action.device_id())
                    .ok_or_else(conflict)?;
                for parameter in action.input_parameters() {
                    let parameter = parameter
                        .downcast_ref::<Dl645Parameter>()
                        .ok_or_else(conflict)?;
                    if parameter.function_code != Dl645FunctionCode::WriteData {
                        continue;
                    }
                    let field = binding(
                        version,
                        device,
                        parameter.di.ok_or_else(conflict)?,
                        parameter.data_type,
                        parameter.bcd.as_ref(),
                    )?;
                    table
                        .try_push_with(|| field)
                        .map_err(|_| DriverError::DataAdmission)?;
                }
            }
        }
    }
    table.sort_unstable_by_key(|field| (field.meter, field.di));
    for pair in table.windows(2) {
        let [a, b] = pair else { return Err(conflict()) };
        if a.meter == b.meter && a.di == b.di && a.layout != b.layout {
            return Err(DriverError::ConfigurationError(format!(
                "DL/T 645 aliases for DI {:08X} must agree on native width, decimal position, sign and unit",a.di)));
        }
    }
    Ok(())
}
