//! The proposed topology must qualify before any revision can be committed.

use crate::{
    converter::Cjt188Converter,
    handle::Cjt188Handle,
    types::{Cjt188Channel, Cjt188Point},
};
use ng_gateway_models::value::{data_type::DataType, NGValue};
use ng_gateway_sdk::{
    admission::ByteBudget,
    control::ControlBindingRequest,
    error::{DriverError, DriverResult},
    southward::{
        model::{ChannelModel, DeviceModel, PointModel},
        supervised::SouthwardHandle,
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    supervision::converter::{Converted, SouthwardModelConverter},
};
use serde_json::json;
use std::{error::Error as StdError, sync::Arc};

fn channel(offset: Option<i16>) -> DriverResult<Arc<dyn RuntimeChannel>> {
    Cjt188Converter.convert_runtime_channel(ChannelModel {
        id: 1,
        driver_id: 1,
        name: "Isolated water line".into(),
        collection_type: CollectionType::Collection,
        period: Some(500),
        report_type: ReportType::Change,
        status: Status::Disabled,
        connection_policy: Default::default(),
        driver_config: json!({
            "profile":"standard2018",
            "connection":{"kind":"tcp","host":"127.0.0.1","port":33001},
            "sourceUtcOffsetMinutes":offset
        }),
    })
}

fn meter(channel_id: i32, id: i32) -> DriverResult<Arc<dyn RuntimeDevice>> {
    Cjt188Converter.convert_runtime_device(DeviceModel {
        id,
        channel_id,
        device_name: format!("meter-{id}"),
        device_type: "reference".into(),
        status: Status::Disabled,
        driver_config: Some(json!({"meterType":16,"address":"00000000000001"})),
    })
}

fn point(
    di: &str,
    key: &str,
    ty: DataType,
    unit: Option<&str>,
    access_mode: AccessMode,
) -> DriverResult<Arc<dyn RuntimePoint>> {
    Cjt188Converter.convert_runtime_point(PointModel {
        id: 7,
        device_id: 2,
        name: "Meter reading".into(),
        key: "reading".into(),
        r#type: DataPointType::Telemetry,
        data_type: ty,
        access_mode,
        unit: unit.map(str::to_owned),
        min_value: None,
        max_value: None,
        transform: Default::default(),
        driver_config: json!({"di":di,"fieldKey":key}),
    })
}

#[test]
fn native_control_refuses_even_a_previously_writable_meter() -> Result<(), Box<dyn StdError>> {
    let owner = channel(None)?
        .downcast_arc::<Cjt188Channel>()
        .map_err(|_| "expected CJ/T188 channel")?;
    let handle = Cjt188Handle::new(owner);
    let station = meter(1, 2)?;
    let reading = point(
        "901F",
        "current_flow",
        DataType::Float64,
        Some("m3"),
        AccessMode::Read,
    )?;
    let mut retained = reading
        .downcast_ref::<Cjt188Point>()
        .ok_or("expected CJ/T188 reading")?
        .clone();
    let authority = "00000000-0000-4000-8000-000000000001".parse()?;
    // Older installations could store a writable flag on this read-only DI.
    for mode in [AccessMode::Read, AccessMode::Write, AccessMode::ReadWrite] {
        retained.access_mode = mode;
        let result = handle.resolve_control_binding(
            authority,
            ControlBindingRequest::Point {
                device: station.as_ref(),
                point: &retained,
                value: &NGValue::Float64(20.0),
            },
        );
        assert!(matches!(
            result,
            Err(DriverError::ConfigurationError(reason))
                if reason == "CJ/T188 downlink is not implemented; no physical control binding can be authorized"
        ));
    }
    Ok(())
}

#[test]
fn disabled_meter_rejects_unqualified_fields_before_publication() -> Result<(), Box<dyn StdError>> {
    let check = Cjt188Converter::CHECK_BINDINGS.ok_or("missing publication validation")?;
    // Leave no headroom for a second copy of the topology.
    let budget = ByteBudget::try_new(ByteBudget::control_bytes()?)?;
    let owner = channel(None)?;
    let station = meter(1, 2)?;
    let qualify = |p: &dyn RuntimePoint| {
        check(
            &[
                Converted::Channel(owner.as_ref()),
                Converted::Device(station.as_ref()),
                Converted::Point(p),
            ],
            &budget,
        )
    };
    for unit in [None, Some("L"), Some("m3"), Some("m³")] {
        let value = point(
            "901F",
            "current_flow",
            DataType::Float64,
            unit,
            AccessMode::Read,
        )?;
        qualify(value.as_ref())?;
    }
    for (di, field, unit) in [
        ("901F", "current_flow", "count"),
        ("901F", "current_flow", "kPa"),
        ("901F", "current_flow", "m³/h"),
        ("901F", "absent", "L"),
        ("FFFF", "current_flow", "m3"),
    ] {
        let value = point(di, field, DataType::Float64, Some(unit), AccessMode::Read)?;
        assert!(
            matches!(
                qualify(value.as_ref()),
                Err(DriverError::ConfigurationError(_) | DriverError::ValidationError(_))
            ),
            "{di} {field} {unit}"
        );
    }
    for unsupported in [AccessMode::Write, AccessMode::ReadWrite] {
        assert!(matches!(
            point(
                "901F",
                "current_flow",
                DataType::Float64,
                Some("L"),
                unsupported
            ),
            Err(DriverError::ConfigurationError(_))
        ));
    }
    Ok(())
}

#[test]
fn meter_ownership_and_source_clock_are_part_of_publication() -> Result<(), Box<dyn StdError>> {
    let check = Cjt188Converter::CHECK_BINDINGS.ok_or("missing publication validation")?;
    let budget = ByteBudget::try_new(ByteBudget::control_bytes()?)?;
    let owner = channel(Some(480))?;
    let unknown = channel(None)?;
    let here = meter(1, 2)?;
    let next = meter(1, 3)?;
    let other = meter(9, 2)?;
    let time = point(
        "901F",
        "datetime",
        DataType::Timestamp,
        None,
        AccessMode::Read,
    )?;
    let c = Converted::Channel(owner.as_ref());
    let d = Converted::Device(here.as_ref());
    let p = Converted::Point(time.as_ref());
    check(&[c, d, p], &budget)?;
    assert!(matches!(
        check(&[Converted::Channel(unknown.as_ref()), d, p], &budget),
        Err(DriverError::ValidationError(_))
    ));
    for wrong in [
        &[p][..],
        &[c, p],
        &[c, d, Converted::Device(next.as_ref()), p],
        &[c, Converted::Device(other.as_ref()), p],
        &[c, d, c, p],
    ] {
        assert!(matches!(
            check(wrong, &budget),
            Err(DriverError::ConfigurationError(_))
        ));
    }
    Ok(())
}
