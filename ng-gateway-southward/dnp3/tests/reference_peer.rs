//! Independent OpenDNP3 peer: functional reports, aliases and governed native control only.
#[path = "support/common.rs"]
mod common;
#[path = "common/control.rs"]
mod control;
#[path = "support/journal.rs"]
mod journal;
use common::{build_init_context, build_test_topology, CapturingIngress};
use control::build_test_actions;
use ng_driver_dnp3::{
    connector::Dnp3Connector,
    types::{
        ControlCode, Dnp3Action, Dnp3CommandType, Dnp3ControlMode, Dnp3Parameter, Dnp3PointGroup,
    },
};
use ng_gateway_models::{
    control::{binding::PhysicalAuthorityId, phase::ControlSendPhase},
    sample::QualityValidity,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    control::{ControlBindingRequest, ControlOutcome},
    error::DriverResult,
    northward::NorthwardData,
    southward::{
        codec::ValueCodec,
        supervised::SupervisedDriver,
        transport::SouthwardTransportMeter,
        types::{AccessMode, DataPointType},
        validation::{ActionInputLimits, ActionInputs},
        Driver, RuntimeAction, RuntimePoint,
    },
    supervision::{
        protocol::Connector,
        r#loop::{SupervisorLoop, SupervisorParams},
    },
};
use std::{
    error::Error,
    process::Stdio,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;
type TestResult = Result<(), Box<dyn Error + Send + Sync>>;
#[derive(Debug, Default)]
struct Meter {
    received: AtomicU64,
    transmitted: AtomicU64,
}
impl SouthwardTransportMeter for Meter {
    fn add_bytes_in(&self, bytes: u64) {
        self.received.fetch_add(bytes, Ordering::Relaxed);
    }
    fn add_bytes_out(&self, bytes: u64) {
        self.transmitted.fetch_add(bytes, Ordering::Relaxed);
    }
}
fn latest(ingress: &CapturingIngress, key: &str) -> Option<ng_gateway_models::sample::PointSample> {
    ingress.get_data().iter().rev().find_map(|data| {
        let values = match data {
            NorthwardData::Telemetry(data) => &data.values,
            NorthwardData::Attributes(data) => &data.client_attributes,
            _ => return None,
        };
        values
            .iter()
            .rev()
            .find(|sample| sample.point_key.as_ref() == key)
            .cloned()
    })
}
fn normalized_inputs(
    action: &Dnp3Action,
    value: serde_json::Value,
    receiving: &ng_gateway_sdk::admission::DataLease,
) -> DriverResult<ng_gateway_sdk::southward::validation::ResolvedActionInputs> {
    let logical = ActionInputs::new(
        action.input_parameters(),
        Some(&value),
        ActionInputLimits::new(64, 64 * 1024)?,
    )?
    .resolve(receiving)?;
    let mut wire = logical
        .iter()
        .map(|(parameter, value)| {
            ValueCodec::logical_to_wire_value(
                value,
                parameter.logical_data_type(),
                parameter.wire_data_type(),
                parameter.transform(),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    logical.apply_wire(&mut wire)
}

#[tokio::test]
#[ignore = "requires the pinned independent native OpenDNP3 reference peer"]
async fn independent_cpp_reports_aliases_sbo_direct_control_and_real_stop() -> TestResult {
    let control_input = journal::Input::new().expect("original input/context receiving fixture");
    common::init_tracing();
    let path = std::env::var("NG_DNP3_REFERENCE_PEER")?;
    let socket = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = socket.local_addr()?.port();
    drop(socket);
    let mut peer = tokio::process::Command::new(path)
        .arg(port.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let mut lines = BufReader::new(peer.stdout.take().ok_or("missing native peer output")?).lines();
    let ready = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let line = lines.next_line().await?.ok_or("native peer exited")?;
            let row: serde_json::Value = serde_json::from_str(&line)?;
            if row.get("library").is_some() {
                break Ok::<_, Box<dyn Error + Send + Sync>>(row);
            }
        }
    })
    .await??;
    assert_eq!(ready["library"], "OpenDNP3-3.1.2");
    let (mut channel, device, mut points) = build_test_topology("127.0.0.1", port, 2, 1);
    channel.config.event_scan_interval_ms = 100;
    channel.config.integrity_scan_interval_ms = 500;
    points[1].transform.transform_scale = Some(2.0);
    let mut alias = points[1].clone();
    alias.id = 4;
    alias.key = "ai_alias".into();
    alias.transform.transform_scale = Some(3.0);
    points.push(alias);
    let mut output = points[1].clone();
    output.id = 5;
    output.key = "ao_status".into();
    output.group = Dnp3PointGroup::AnalogOutput;
    output.data_type = DataType::Float64;
    output.access_mode = AccessMode::Read;
    output.transform.transform_scale = Some(2.0);
    points.push(output);
    let mut binary = points[0].clone();
    binary.id = 6;
    binary.key = "bo_status".into();
    binary.group = Dnp3PointGroup::BinaryOutput;
    points.push(binary);
    let mut attribute = points[1].clone();
    attribute.id = 7;
    attribute.key = "ai_attribute".into();
    attribute.r#type = DataPointType::Attribute;
    attribute.transform.transform_scale = Some(4.0);
    points.push(attribute);
    let mut second_device = device.clone();
    second_device.id = 42;
    second_device.device_name = "secondary native outstation".into();
    let mut second_point = points[1].clone();
    second_point.id = 8;
    second_point.device_id = second_device.id;
    second_point.key = "ai_secondary".into();
    second_point.transform.transform_scale = Some(5.0);
    let ingress = Arc::new(CapturingIngress::new());
    let (mut context, device, _) = build_init_context(
        channel,
        device,
        points,
        Arc::clone(&ingress) as Arc<dyn ng_gateway_sdk::ingress::SampleIngress>,
    );
    context.points_by_device.insert(
        second_device.id,
        vec![Arc::new(second_point) as Arc<dyn RuntimePoint>],
    );
    context.devices.push(Arc::new(second_device));
    let meter = Arc::new(Meter::default());
    context.transport_meter = Arc::clone(&meter) as Arc<dyn SouthwardTransportMeter>;
    let supervisor_ingress = Arc::clone(&context.ingress);
    let connector = Dnp3Connector::new(context).await?;
    let (owner, _) = SupervisorLoop::new_noop_with_span(
        connector,
        SupervisorParams::default(),
        tracing::Span::none(),
        Some(supervisor_ingress),
    );
    let driver = SupervisedDriver::new(owner);
    driver.start().await?;
    let mut state = driver.subscribe_connection_state();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !state.borrow().phase.is_connected() {
            state.changed().await?;
        }
        Ok::<_, Box<dyn Error + Send + Sync>>(())
    })
    .await
    .inspect_err(|_| eprintln!("independent native connection state: {:?}", state.borrow()))??;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if ["ai_0", "ai_alias", "ai_attribute", "ai_secondary"]
                .iter()
                .all(|key| latest(&ingress, key).is_some())
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let original = latest(&ingress, "ai_0").ok_or("missing analog")?;
    let alias = latest(&ingress, "ai_alias").ok_or("missing alias")?;
    assert_eq!(original.value, Some(NGValue::Float64(24.68)));
    assert_eq!(alias.value, Some(NGValue::Float64(12.34 * 3.0)));
    assert_eq!(original.received_time, alias.received_time);
    let attribute = latest(&ingress, "ai_attribute").ok_or("missing attribute alias")?;
    let secondary = latest(&ingress, "ai_secondary").ok_or("missing secondary device alias")?;
    assert_eq!(attribute.value, Some(NGValue::Float64(12.34 * 4.0)));
    assert_eq!(secondary.value, Some(NGValue::Float64(12.34 * 5.0)));
    assert_eq!(original.received_time, attribute.received_time);
    assert_eq!(original.received_time, secondary.received_time);
    assert!(ingress.get_data().iter().any(|envelope| matches!(envelope,
        NorthwardData::Attributes(data) if data.device_id == device.id()
            && data.client_attributes.iter().any(|sample| sample.point_key.as_ref() == "ai_attribute"))));
    assert!(ingress.get_data().iter().any(|envelope| matches!(envelope,
        NorthwardData::Telemetry(data) if data.device_id == 42
            && data.values.iter().any(|sample| sample.point_key.as_ref() == "ai_secondary"))));
    assert_eq!(
        original.source_quality.validity,
        QualityValidity::Questionable
    );
    let actions = build_test_actions(device.id());
    let mut action = actions
        .into_iter()
        .find(|action| action.command == "control_relay")
        .ok_or("missing CROB action")?;
    let authority: PhysicalAuthorityId = Uuid::from_u128(1).try_into()?;
    for mode in [
        Dnp3ControlMode::SelectBeforeOperate,
        Dnp3ControlMode::DirectOperate,
    ] {
        let mut parameter = action.input_parameters[0]
            .as_any()
            .downcast_ref::<Dnp3Parameter>()
            .ok_or("CROB parameter type changed")?
            .clone();
        parameter.control_mode = Some(mode);
        action.input_parameters[0] = Arc::new(parameter);
        let parameters = normalized_inputs(
            &action,
            serde_json::json!(u8::from(ControlCode::LatchOnNul)),
            control_input.receiving(),
        )?;
        let binding = driver.resolve_control_binding(
            authority,
            ControlBindingRequest::Action {
                device: device.as_ref(),
                action: &action,
                parameters: &parameters,
            },
        )?;
        let audit = Arc::new(journal::Journal::default());
        let outcome = driver
            .execute_action(
                Arc::clone(&device),
                Arc::new(action.clone()),
                parameters
                    .transfer(control_input.receiving())
                    .expect("actual driver input receiving domain"),
                control_input.context(binding, Arc::clone(&audit)),
            )
            .await?;
        assert!(matches!(outcome, ControlOutcome::ServiceAccepted { .. }));
        assert_eq!(
            *audit.phases.lock().await,
            if mode == Dnp3ControlMode::SelectBeforeOperate {
                vec![ControlSendPhase::Select, ControlSendPhase::Operate]
            } else {
                vec![ControlSendPhase::Action]
            }
        );
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if latest(&ingress, "bo_status")
                .is_some_and(|sample| sample.value == Some(NGValue::Boolean(true)))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let mut outcomes = Vec::new();
    let mut analog = build_test_actions(device.id())
        .into_iter()
        .find(|action| action.command == "analog_output")
        .ok_or("missing analog action")?;
    for (wire, logical, value, expected) in [
        (DataType::Int16, None, serde_json::json!(-123), -246.0),
        (
            DataType::Int32,
            None,
            serde_json::json!(123456789),
            246913578.0,
        ),
        (
            DataType::Float32,
            Some(DataType::Float64),
            serde_json::json!(25.5),
            25.5,
        ),
        (DataType::Float64, None, serde_json::json!(30.0), 60.0),
    ] {
        for mode in [
            Dnp3ControlMode::SelectBeforeOperate,
            Dnp3ControlMode::DirectOperate,
        ] {
            let mut parameter = analog.input_parameters[0]
                .as_any()
                .downcast_ref::<Dnp3Parameter>()
                .ok_or("Analog parameter type changed")?
                .clone();
            parameter.data_type = wire;
            parameter.control_mode = Some(mode);
            parameter.transform.transform_data_type = logical;
            parameter.transform.transform_scale = if logical.is_some() { Some(2.0) } else { None };
            analog.input_parameters[0] = Arc::new(parameter);
            let parameters = normalized_inputs(&analog, value.clone(), control_input.receiving())?;
            let binding = driver.resolve_control_binding(
                authority,
                ControlBindingRequest::Action {
                    device: device.as_ref(),
                    action: &analog,
                    parameters: &parameters,
                },
            )?;
            let audit = Arc::new(journal::Journal::default());
            let outcome = driver
                .execute_action(
                    Arc::clone(&device),
                    Arc::new(analog.clone()),
                    parameters
                        .transfer(control_input.receiving())
                        .expect("actual driver input receiving domain"),
                    control_input.context(binding, Arc::clone(&audit)),
                )
                .await?;
            assert!(matches!(outcome, ControlOutcome::ServiceAccepted { .. }));
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if latest(&ingress, "ao_status")
                        .is_some_and(|sample| sample.value == Some(NGValue::Float64(expected)))
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .inspect_err(|_| {
                eprintln!(
                    "native readback wire={wire:?} mode={mode:?} expected={expected} got={:?}",
                    latest(&ingress, "ao_status")
                )
            })?;
            assert_eq!(
                audit.selected.lock().await.len(),
                usize::from(mode == Dnp3ControlMode::SelectBeforeOperate)
            );
            outcomes.push(serde_json::json!({"wire":wire,"mode":mode,"result":"serviceAccepted","readback":expected}));
        }
    }
    // Exact native negative object status cannot become an unconfirmed transport failure.
    let mut parameter = action.input_parameters[0]
        .as_any()
        .downcast_ref::<Dnp3Parameter>()
        .ok_or("CROB parameter type changed")?
        .clone();
    parameter.index = 1;
    parameter.control_mode = Some(Dnp3ControlMode::SelectBeforeOperate);
    action.input_parameters[0] = Arc::new(parameter);
    let parameters = normalized_inputs(
        &action,
        serde_json::json!(u8::from(ControlCode::LatchOnNul)),
        control_input.receiving(),
    )?;
    let binding = driver.resolve_control_binding(
        authority,
        ControlBindingRequest::Action {
            device: device.as_ref(),
            action: &action,
            parameters: &parameters,
        },
    )?;
    assert!(matches!(
        driver
            .execute_action(
                Arc::clone(&device),
                Arc::new(action.clone()),
                parameters
                    .transfer(control_input.receiving())
                    .expect("actual driver input receiving domain"),
                control_input.context(binding, Arc::new(journal::Journal::default()))
            )
            .await?,
        ControlOutcome::ProtocolRejected { .. }
    ));
    let mut parameter = analog.input_parameters[0]
        .as_any()
        .downcast_ref::<Dnp3Parameter>()
        .ok_or("Analog parameter type changed")?
        .clone();
    parameter.data_type = DataType::Int32;
    parameter.transform = ng_gateway_sdk::transform::Transform::default();
    parameter.control_mode = Some(Dnp3ControlMode::DirectOperate);
    let mut rejected = parameter.clone();
    analog.input_parameters[0] = Arc::new(parameter);
    rejected.index = 1;
    rejected.key = "rejected".into();
    analog.input_parameters.push(Arc::new(rejected));
    let parameters = normalized_inputs(
        &analog,
        serde_json::json!({"value":42,"rejected":43}),
        control_input.receiving(),
    )?;
    let binding = driver.resolve_control_binding(
        authority,
        ControlBindingRequest::Action {
            device: device.as_ref(),
            action: &analog,
            parameters: &parameters,
        },
    )?;
    assert!(matches!(
        driver
            .execute_action(
                Arc::clone(&device),
                Arc::new(analog.clone()),
                parameters
                    .transfer(control_input.receiving())
                    .expect("actual driver input receiving domain"),
                control_input.context(binding, Arc::new(journal::Journal::default()))
            )
            .await?,
        ControlOutcome::PartialServiceAcceptance { .. }
    ));
    for (command, delay) in [
        (Dnp3CommandType::WarmRestart, "25"),
        (Dnp3CommandType::ColdRestart, "50"),
    ] {
        let mut parameter = action.input_parameters[0]
            .as_any()
            .downcast_ref::<Dnp3Parameter>()
            .ok_or("CROB parameter type changed")?
            .clone();
        parameter.group = command;
        parameter.data_type = DataType::Boolean;
        parameter.control_mode = None;
        let restart = Dnp3Action {
            id: 10,
            device_id: device.id(),
            name: "native restart".into(),
            command: format!("{command:?}"),
            input_parameters: vec![Arc::new(parameter)],
        };
        let parameters =
            normalized_inputs(&restart, serde_json::json!(true), control_input.receiving())?;
        let binding = driver.resolve_control_binding(
            authority,
            ControlBindingRequest::Action {
                device: device.as_ref(),
                action: &restart,
                parameters: &parameters,
            },
        )?;
        let result = driver
            .execute_action(
                Arc::clone(&device),
                Arc::new(restart),
                parameters
                    .transfer(control_input.receiving())
                    .expect("actual driver input receiving domain"),
                control_input.context(binding, Arc::new(journal::Journal::default())),
            )
            .await?;
        assert!(
            matches!(result, ControlOutcome::ServiceAccepted { response: Some(response) } if response["restartDelayMs"] == delay)
        );
    }
    eprintln!(
        "independent native analog matrix: {}",
        serde_json::json!(outcomes)
    );
    driver.stop().await?;
    let bytes = (
        meter.received.load(Ordering::Relaxed),
        meter.transmitted.load(Ordering::Relaxed),
    );
    assert!(bytes.0 > 0 && bytes.1 > 0);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        bytes,
        (
            meter.received.load(Ordering::Relaxed),
            meter.transmitted.load(Ordering::Relaxed)
        )
    );
    eprintln!(
        "joined native physical bytes: received={} transmitted={}",
        bytes.0, bytes.1
    );
    assert!(!driver
        .subscribe_connection_state()
        .borrow()
        .phase
        .is_connected());
    peer.stdin
        .take()
        .ok_or("missing native peer input")?
        .write_all(b"stop\n")
        .await?;
    let mut records = Vec::new();
    while let Some(line) = tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await?? {
        records.push(serde_json::from_str::<serde_json::Value>(&line)?);
    }
    assert!(peer.wait().await?.success());
    let final_record = records
        .iter()
        .rev()
        .find(|record| record["stage"] == "closed")
        .ok_or("native peer final report missing")?;
    assert_eq!(final_record["active"], 0);
    assert_eq!(final_record["selects"], 6);
    assert_eq!(final_record["operates"], 12);
    assert_eq!(final_record["restarts"], 2);
    eprintln!(
        "independent OpenDNP3 original reports/native controls/stop: {}",
        serde_json::json!({"records":records,"alias":alias,"original":original,"attribute":attribute,"secondary":secondary})
    );
    Ok(())
}
