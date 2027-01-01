//! Real request preparation uses protocol units and the configured operator-value mapping.
use super::mapping::Mapping;
use crate::{
    handle::Iec104Handle,
    types::{
        CommandTarget, Iec104Channel, Iec104ChannelConfig, Iec104Device, Iec104Parameter,
        Iec104Point, Monitoring,
    },
};
use ng_gateway_models::{
    commissioning::binding::ControlMode,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    error::DriverError,
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    northward::NorthwardData,
    southward::{
        codec::ValueCodec,
        model::ConnectionPolicy,
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        RuntimeParameter, RuntimePoint,
    },
    transform::Transform,
};
use ng_proto_iec104::{
    asdu::{Address, TypeId},
    command::{Message, Value},
};
use std::{collections::HashMap, error::Error, sync::Arc, time::Instant};

/// This fixture deliberately reads a different IOA than the command object.
fn direct(type_id: u8) -> CommandTarget {
    CommandTarget {
        ioa: Address::from([7, 0, 1]),
        type_id,
        control_mode: ControlMode::Direct,
    }
}

/// Configuration never infers SBO from a numeric value or silently accepts an unknown mode.
#[test]
fn explicit_sbo_mode_uses_select_and_rejects_a_bitstring_without_se() -> Result<(), Box<dyn Error>>
{
    let handle = Iec104Handle::command_fixture(serde_json::from_value(
        serde_json::json!({"host":"127.0.0.1"}),
    )?);
    assert_eq!(
        ControlMode::try_from(&serde_json::json!("direct"))?,
        ControlMode::Direct
    );
    assert_eq!(
        ControlMode::try_from(&serde_json::json!("selectBeforeOperate"))?,
        ControlMode::SelectBeforeOperate
    );
    for invalid in [
        serde_json::json!(null),
        serde_json::json!(true),
        serde_json::json!("SBO"),
        serde_json::json!({}),
    ] {
        assert!(ControlMode::try_from(&invalid).is_err());
    }
    let selected = handle.prepare_command(
        TypeId::C_DC_NA_1,
        4,
        Address::from([7, 0, 1]),
        &NGValue::UInt8(2),
        ControlMode::SelectBeforeOperate,
    )?;
    assert_eq!(selected.raw.as_ref(), &[7, 0, 1, 0x82]);
    assert!(handle
        .prepare_command(
            TypeId::C_BO_NA_1,
            4,
            Address::from([7, 0, 1]),
            &NGValue::UInt32(42),
            ControlMode::SelectBeforeOperate
        )
        .is_err());
    Ok(())
}

#[derive(Debug)]
struct InactiveIngress;
impl SampleIngress for InactiveIngress {
    fn generation(&self) -> Result<IngressGeneration, IngressError> {
        Err(IngressError::Inactive)
    }
    fn retire_generation(&self, _: IngressGeneration) -> Result<(), IngressError> {
        Err(IngressError::RetirementUnconfirmed)
    }
    fn accept(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError> {
        Err(IngressError::Inactive)
    }
    fn accept_before(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
        _: Instant,
    ) -> Result<TimedIngressReceipt, IngressError> {
        Err(IngressError::Inactive)
    }
    fn accept_with_work(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Option<Instant>,
        _work: &mut IngressWork,
    ) -> Result<TimedIngressReceipt, IngressError> {
        // This observation double has no authoritative Core preparation workspace.
        match deadline {
            Some(deadline) => self.accept_before(generation, data, deadline),
            None => self
                .accept(generation, data)
                .map(|receipt| TimedIngressReceipt {
                    receipt,
                    admitted_no_later_than: Instant::now(),
                }),
        }
    }

    fn accept_patches(
        &self,
        _: IngressGeneration,
        _: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError> {
        Err(IngressError::Inactive)
    }
}

impl Iec104Handle {
    /// Construct the actual adapter without starting a transport or claiming host acceptance.
    fn command_fixture(config: Iec104ChannelConfig) -> Self {
        Self::new(
            Arc::new(Iec104Channel {
                id: 1,
                name: "test".into(),
                driver_id: 1,
                collection_type: CollectionType::Report,
                report_type: ReportType::Change,
                period: None,
                status: Status::Enabled,
                connection_policy: ConnectionPolicy::default(),
                config,
            }),
            Arc::new(InactiveIngress),
            Mapping::build(
                &[],
                &HashMap::new(),
                &ByteBudget::try_new(65536).expect("test budget"),
            )
            .expect("empty test mapping"),
        )
    }
}

/// Source ownership and affine mapping affect the same physical command preparation used by binding/write.
#[test]
fn point_commands_inverse_transform_normalized_units_without_clamping() -> Result<(), Box<dyn Error>>
{
    let handle = Iec104Handle::command_fixture(serde_json::from_value(
        serde_json::json!({"host":"127.0.0.1"}),
    )?);
    let device = Iec104Device {
        id: 2,
        channel_id: 1,
        device_name: "RTU".into(),
        device_type: "peer".into(),
        status: Status::Enabled,
        ca: 4,
    };
    let mut point = Iec104Point {
        id: 3,
        device_id: 2,
        name: "normalized".into(),
        key: "normalized".into(),
        r#type: DataPointType::Telemetry,
        data_type: DataType::Float64,
        access_mode: AccessMode::ReadWrite,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform {
            transform_scale: Some(2.0),
            transform_offset: Some(10.0),
            ..Transform::default()
        },
        read: Some(Monitoring {
            ioa: Address::from([17, 0, 2]),
            type_id: 9,
        }),
        write: Some(direct(48)),
    };
    let wire_value = ValueCodec::logical_to_wire_value(
        &NGValue::Float64(11.0),
        point.logical_data_type(),
        point.wire_data_type(),
        &point.transform,
    )?;
    assert_eq!(wire_value, NGValue::Float64(0.5));
    let command = handle.prepare_point_command(&device, &point, &wire_value)?;
    assert_eq!(command.identifier.type_id, TypeId::C_SE_NA_1);
    assert_eq!(command.raw.as_ref(), &[7, 0, 1, 0, 0x40, 0]);
    let facts = Message::try_from((command.identifier, command.raw.as_ref()))?;
    let Value::Normalized { value, .. } = facts.object().value else {
        return Err("NVA absent".into());
    };
    assert_eq!(f64::from(value), 0.5);
    let beyond = ValueCodec::logical_to_wire_value(
        &NGValue::Float64(12.0),
        point.logical_data_type(),
        point.wire_data_type(),
        &point.transform,
    )?;
    assert!(handle
        .prepare_point_command(&device, &point, &beyond)
        .is_err());
    point.transform.transform_scale = Some(0.0);
    assert!(ValueCodec::logical_to_wire_value(
        &NGValue::Float64(11.0),
        point.logical_data_type(),
        point.wire_data_type(),
        &point.transform
    )
    .is_err());
    point.transform = Transform::default();
    point.access_mode = AccessMode::Read;
    assert!(handle
        .prepare_point_command(&device, &point, &NGValue::Float64(0.5))
        .is_err());
    Ok(())
}

/// Discrete states keep fractional inputs until denial; BITS32 does not pass through signed INT32.
#[test]
fn categorical_commands_deny_rounding_and_preserve_every_bitstring_bit(
) -> Result<(), Box<dyn Error>> {
    let handle = Iec104Handle::command_fixture(serde_json::from_value(
        serde_json::json!({"host":"127.0.0.1"}),
    )?);
    let device = Iec104Device {
        id: 2,
        channel_id: 1,
        device_name: "RTU".into(),
        device_type: "peer".into(),
        status: Status::Enabled,
        ca: 4,
    };
    let mut point = Iec104Point {
        id: 3,
        device_id: 2,
        name: "command".into(),
        key: "command".into(),
        r#type: DataPointType::Telemetry,
        data_type: DataType::Float64,
        access_mode: AccessMode::ReadWrite,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform::default(),
        read: Some(Monitoring {
            ioa: Address::from([17, 0, 2]),
            type_id: 3,
        }),
        write: Some(direct(46)),
    };
    for type_id in [46, 47] {
        point.write = Some(direct(type_id));
        for value in [0.0, 1.3, 2.3, 3.0, 4.0, f64::NAN, f64::INFINITY] {
            assert!(handle
                .prepare_point_command(&device, &point, &NGValue::Float64(value))
                .is_err());
        }
        let command = handle.prepare_point_command(&device, &point, &NGValue::Float64(2.0))?;
        assert_eq!(command.raw.as_ref(), &[7, 0, 1, 2]);
    }
    point.write = Some(direct(51));
    point.data_type = DataType::UInt32;
    let command = handle.prepare_point_command(&device, &point, &NGValue::UInt32(u32::MAX))?;
    assert_eq!(command.raw.as_ref(), &[7, 0, 1, 0xff, 0xff, 0xff, 0xff]);
    let Value::Bitstring(bits) = Message::try_from((command.identifier, command.raw.as_ref()))?
        .object()
        .value
    else {
        return Err("BITS32 absent".into());
    };
    assert_eq!(bits, u32::MAX);
    point.data_type = DataType::Float64;
    assert!(handle
        .prepare_point_command(&device, &point, &NGValue::Float64(3.3))
        .is_err());
    Ok(())
}

/// Core must retain fractional protocol units until the command domain can admit or deny them.
#[test]
fn core_inverse_mapping_cannot_round_a_fraction_into_another_command() -> Result<(), Box<dyn Error>>
{
    let handle = Iec104Handle::command_fixture(serde_json::from_value(
        serde_json::json!({"host":"127.0.0.1"}),
    )?);
    let device = Iec104Device {
        id: 2,
        channel_id: 1,
        device_name: "RTU".into(),
        device_type: "peer".into(),
        status: Status::Enabled,
        ca: 4,
    };
    let mut point = Iec104Point {
        id: 3,
        device_id: 2,
        name: "command".into(),
        key: "command".into(),
        r#type: DataPointType::Telemetry,
        data_type: DataType::UInt8,
        access_mode: AccessMode::ReadWrite,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform {
            transform_data_type: Some(DataType::Float64),
            transform_scale: Some(2.0),
            transform_offset: Some(10.0),
            ..Transform::default()
        },
        read: Some(Monitoring {
            ioa: Address::from([17, 0, 2]),
            type_id: 3,
        }),
        write: Some(direct(46)),
    };
    for type_id in [45, 46, 47, 51, 49] {
        point.write = Some(direct(type_id));
        let wire = ValueCodec::logical_to_wire_value(
            &NGValue::Float64(12.6),
            point.logical_data_type(),
            point.wire_data_type(),
            &point.transform,
        )?;
        assert!(
            handle
                .prepare_point_command(&device, &point, &wire)
                .is_err(),
            "Type {type_id} must not round a fractional inverse into a physical command: {wire:?}"
        );
    }
    point.write = Some(direct(46));
    let wire = ValueCodec::logical_to_wire_value(
        &NGValue::Float64(14.0),
        point.logical_data_type(),
        point.wire_data_type(),
        &point.transform,
    )?;
    assert_eq!(
        handle
            .prepare_point_command(&device, &point, &wire)?
            .raw
            .as_ref(),
        &[7, 0, 1, 2]
    );
    point.write = Some(direct(48));
    let wire = ValueCodec::logical_to_wire_value(
        &NGValue::Float64(11.0),
        point.logical_data_type(),
        point.wire_data_type(),
        &point.transform,
    )?;
    assert_eq!(
        handle
            .prepare_point_command(&device, &point, &wire)?
            .raw
            .as_ref(),
        &[7, 0, 1, 0, 0x40, 0]
    );
    point.write = Some(direct(50));
    let inexact = ValueCodec::logical_to_wire_value(
        &NGValue::Float64(12.6),
        point.logical_data_type(),
        point.wire_data_type(),
        &point.transform,
    )?;
    // The old rounded wire value 1.3f32 could not recover the operator's
    // binary64 request. Exactly representable single-precision values remain legal.
    assert!(handle
        .prepare_point_command(&device, &point, &inexact)
        .is_err());
    for expected in [1.25_f32, 1.3_f32] {
        let logical = 10.0 + 2.0 * f64::from(expected);
        let wire = ValueCodec::logical_to_wire_value(
            &NGValue::Float64(logical),
            point.logical_data_type(),
            point.wire_data_type(),
            &point.transform,
        )?;
        let command = handle.prepare_point_command(&device, &point, &wire)?;
        assert!(
            matches!(Message::try_from((command.identifier, command.raw.as_ref()))?.object().value,
            Value::ShortFloat { bits, .. } if bits == expected.to_bits())
        );
    }
    let parameter = Iec104Parameter {
        name: "double".into(),
        key: "double".into(),
        data_type: DataType::UInt8,
        required: true,
        default_value: None,
        min_value: None,
        max_value: None,
        transform: point.transform,
        ioa: Address::from([7, 0, 1]),
        type_id: 46,
        control_mode: Default::default(),
    };
    let wire = ValueCodec::logical_to_wire_value(
        &NGValue::Float64(12.6),
        parameter.logical_data_type(),
        parameter.wire_data_type(),
        &parameter.transform,
    )?;
    assert!(handle
        .prepare_command(
            TypeId::C_DC_NA_1,
            device.ca,
            parameter.ioa,
            &wire,
            parameter.control_mode
        )
        .is_err());
    Ok(())
}

/// A Boolean true is not DCS=1 (OFF); timestamps, strings and byte blobs are not numeric intent.
#[test]
fn non_numeric_carriers_cannot_become_process_control_values() -> Result<(), Box<dyn Error>> {
    let handle = Iec104Handle::command_fixture(serde_json::from_value(
        serde_json::json!({"host":"127.0.0.1"}),
    )?);
    for kind in [
        TypeId::C_DC_NA_1,
        TypeId::C_RC_NA_1,
        TypeId::C_SE_NA_1,
        TypeId::C_SE_NB_1,
        TypeId::C_SE_NC_1,
        TypeId::C_BO_NA_1,
    ] {
        for value in [
            NGValue::Boolean(true),
            NGValue::Boolean(false),
            NGValue::Timestamp(1),
            NGValue::String("1".into()),
            NGValue::Binary(1.0f64.to_be_bytes().to_vec().into()),
        ] {
            assert!(
                matches!(
                    handle.prepare_command(
                        kind,
                        4,
                        Address::from([7, 0, 1]),
                        &value,
                        Default::default()
                    ),
                    Err(DriverError::ValidationError(_))
                ),
                "Non-numeric {value:?} cannot become {kind:?}"
            );
        }
    }
    let single = handle.prepare_command(
        TypeId::C_SC_NA_1,
        4,
        Address::from([7, 0, 1]),
        &NGValue::Boolean(true),
        Default::default(),
    )?;
    assert_eq!(single.raw.as_ref(), &[7, 0, 1, 1]);
    Ok(())
}
