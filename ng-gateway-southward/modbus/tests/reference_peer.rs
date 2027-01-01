//! Explicit native libmodbus TCP/RTU peer qualification through the real SDK supervisor.
use control_context::Input;
use tracing::Span;
#[path = "support/common.rs"]
mod common;
use common::{build_init_context, build_modbus_tcp_topology, init_tracing};
use ng_driver_modbus::{
    connector::ModbusConnector,
    types::{
        DataBits, Endianness, ModbusAction, ModbusConnection, ModbusFunctionCode, ModbusParameter,
        ModbusPoint, Parity, StopBits,
    },
};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    generation::{ActivationGeneration, ConfigEpoch, SessionEpoch, SessionGeneration},
    sample::QualityValidity,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{plan::CollectionPlan, CollectionContext, CollectionIdentity, CollectionOutcome},
    control::{ControlBindingRequest, ControlOutcome},
    error::DriverResult,
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    northward::NorthwardData,
    southward::{
        supervised::SupervisedDriver,
        types::{AccessMode, DataPointType},
        CollectItem, Driver, RuntimeAction, RuntimeParameter,
    },
    supervision::{
        protocol::Connector,
        r#loop::{SupervisorLoop, SupervisorParams},
    },
    transform::Transform,
};

use ng_gateway_test_support::{control_context, peer::Modbus};
use serde_json::Value;
use std::{
    error::Error,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    time,
};
use tokio_util::sync::CancellationToken;
/// This read-only fixture owns generation retirement; it never acknowledges Core acceptance.
#[derive(Debug)]
struct Generation(AtomicBool);
impl SampleIngress for Generation {
    fn generation(&self) -> Result<IngressGeneration, IngressError> {
        if self.0.load(Ordering::Acquire) {
            Ok(IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            })
        } else {
            Err(IngressError::RetirementUnconfirmed)
        }
    }
    fn retire_generation(&self, generation: IngressGeneration) -> Result<(), IngressError> {
        if generation
            != (IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            })
        {
            return Err(IngressError::RetirementUnconfirmed);
        }
        self.0.store(false, Ordering::Release);
        Ok(())
    }
    fn accept(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError> {
        Err(IngressError::UnsupportedEnvelope)
    }
    fn accept_before(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
        _: Instant,
    ) -> Result<TimedIngressReceipt, IngressError> {
        Err(IngressError::UnsupportedEnvelope)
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
        Err(IngressError::UnsupportedEnvelope)
    }
}
fn context(items: &[CollectItem], attempt: u64) -> DriverResult<CollectionContext> {
    CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            attempt,
        },
        CollectionPlan::from_items(items, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        })?,
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
    )
}

#[tokio::test]
#[ignore = "requires a digest-qualified independent native libmodbus reference peer"]
async fn native_tcp_rtu_all_read_write_services_orders_aliases_complete_fields_and_stop(
) -> Result<(), Box<dyn Error>> {
    init_tracing();
    for (byte_order, word_order, serial, host) in [
        (
            Endianness::BigEndian,
            Endianness::BigEndian,
            false,
            "127.0.0.1",
        ),
        (
            Endianness::BigEndian,
            Endianness::LittleEndian,
            false,
            "127.0.0.1",
        ),
        (
            Endianness::LittleEndian,
            Endianness::BigEndian,
            false,
            "127.0.0.1",
        ),
        (
            Endianness::LittleEndian,
            Endianness::LittleEndian,
            false,
            "127.0.0.1",
        ),
        #[cfg(target_os = "linux")]
        (
            Endianness::BigEndian,
            Endianness::BigEndian,
            true,
            "127.0.0.1",
        ),
        // Exercise hostname resolution through the actual Modbus connector and supervisor.
        (
            Endianness::BigEndian,
            Endianness::BigEndian,
            false,
            "localhost",
        ),
    ] {
        let selected = if serial { Modbus::Rtu } else { Modbus::Tcp };
        let mut peer = Command::from(selected.command()?)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let mut lines = BufReader::new(peer.stdout.take().ok_or("no peer output")?).lines();
        let ready = time::timeout(Duration::from_secs(5), lines.next_line())
            .await??
            .ok_or("peer did not start")?;
        let ready: Value = serde_json::from_str(&ready)?;
        assert_eq!(ready["library"], "3.2.0");
        assert_eq!(ready["fixture"], "modbus-driver-reference");
        assert_eq!(ready["mode"], if serial { "rtu" } else { "tcp" });
        let port = if serial {
            assert_eq!(ready["ready"], true);
            // The topology helper creates a TCP placeholder that is replaced before any I/O.
            1
        } else {
            let number =
                u16::try_from(ready["port"].as_u64().ok_or("Missing reference listener")?)?;
            assert_ne!(number, 0);
            number
        };
        let (mut channel, device, _) = build_modbus_tcp_topology(host, port, 1, Vec::new());
        eprintln!("native libmodbus endpoint={host} serial={serial}");
        channel.config.connection = if serial {
            ModbusConnection::Rtu {
                port: ready["serial"]
                    .as_str()
                    .ok_or("no native serial path")?
                    .into(),
                baud_rate: 9600,
                data_bits: DataBits::Eight,
                stop_bits: StopBits::Two,
                parity: Parity::None,
            }
        } else {
            ModbusConnection::Tcp {
                host: host.into(),
                port,
            }
        };
        channel.config.byte_order = byte_order;
        channel.config.word_order = word_order;
        channel.config.max_batch_registers = 125;
        channel.config.max_gap_registers = 0;
        channel.config.max_gap_bits = 0;
        let point = |id, function_code, address, quantity, data_type, access_mode| ModbusPoint {
            id,
            device_id: device.id,
            name: format!("native-{id}"),
            key: format!("p{id}"),
            r#type: DataPointType::Telemetry,
            data_type,
            access_mode,
            unit: None,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            function_code,
            address,
            quantity,
        };
        let mut alias = point(
            2,
            ModbusFunctionCode::ReadHoldingRegisters,
            10,
            1,
            DataType::UInt16,
            AccessMode::Read,
        );
        alias.transform = Transform {
            transform_data_type: Some(DataType::Float64),
            transform_scale: Some(2.0),
            ..Transform::default()
        };
        let points = vec![
            point(
                1,
                ModbusFunctionCode::ReadHoldingRegisters,
                10,
                1,
                DataType::UInt16,
                AccessMode::ReadWrite,
            ),
            alias,
            point(
                3,
                ModbusFunctionCode::ReadInputRegisters,
                10,
                1,
                DataType::UInt16,
                AccessMode::Read,
            ),
            point(
                4,
                ModbusFunctionCode::ReadCoils,
                10,
                1,
                DataType::Boolean,
                AccessMode::ReadWrite,
            ),
            point(
                5,
                ModbusFunctionCode::ReadDiscreteInputs,
                10,
                1,
                DataType::Boolean,
                AccessMode::Read,
            ),
            point(
                6,
                ModbusFunctionCode::ReadHoldingRegisters,
                65400,
                136,
                DataType::Binary,
                AccessMode::Read,
            ),
            point(
                7,
                ModbusFunctionCode::ReadHoldingRegisters,
                65400,
                136,
                DataType::Binary,
                AccessMode::Read,
            ),
            point(
                8,
                ModbusFunctionCode::ReadHoldingRegisters,
                13,
                1,
                DataType::UInt16,
                AccessMode::Read,
            ),
            point(
                9,
                ModbusFunctionCode::ReadHoldingRegisters,
                20,
                2,
                DataType::UInt32,
                AccessMode::Read,
            ),
            point(
                10,
                ModbusFunctionCode::ReadCoils,
                30,
                1,
                DataType::Boolean,
                AccessMode::Read,
            ),
        ];
        let (mut init, device, points) = build_init_context(channel, device, points);
        init.ingress = Arc::new(Generation(AtomicBool::new(true)));
        let ingress = Arc::clone(&init.ingress);
        let connector = ModbusConnector::new(init).await?;
        let (owner, _) = SupervisorLoop::new_noop_with_span(
            connector,
            SupervisorParams::default(),
            Span::current(),
            Some(ingress),
        );
        let driver = SupervisedDriver::new(owner);
        driver.start().await?;
        let mut state = driver.subscribe_connection_state();
        time::timeout(Duration::from_secs(5), async {
            while !state.borrow().phase.is_connected() {
                state.changed().await?;
            }
            Ok::<_, Box<dyn Error>>(())
        })
        .await
        .inspect_err(|_| {
            eprintln!(
                "native serial={serial} connection state: {:?}",
                state.borrow()
            );
        })??;
        let items = [(Arc::clone(&device), Arc::clone(&points))];
        let before = collect_compiled(&driver, &items, context(&items, 1)?).await?;
        assert!(before.fully_observed());
        let native_samples = before
            .data()
            .iter()
            .flat_map(|data| match data {
                NorthwardData::Telemetry(data) => data.values.as_slice(),
                _ => &[],
            })
            .collect::<Vec<_>>();
        assert_eq!(native_samples.len(), 10);
        assert_eq!(
            native_samples[0].received_time,
            native_samples[1].received_time
        );
        assert_eq!(
            native_samples[5].received_time,
            native_samples[6].received_time
        );
        assert_eq!(native_samples[5].value, native_samples[6].value);
        let mut words = (0..136u16).map(|index| 0x1200 + index).collect::<Vec<_>>();
        if word_order == Endianness::LittleEndian {
            words.reverse();
        }
        let expected = words
            .iter()
            .flat_map(|word| {
                if byte_order == Endianness::BigEndian {
                    word.to_be_bytes()
                } else {
                    word.to_le_bytes()
                }
            })
            .collect::<Vec<_>>();
        assert!(
            matches!(&native_samples[5].value, Some(NGValue::Binary(value)) if value.as_ref() == expected)
        );
        for sample in &native_samples {
            assert_eq!(sample.source_quality.validity, QualityValidity::Unknown);
            assert!(sample.source_time.is_none());
        }
        let value = NGValue::UInt16(0x1234);
        let binding = driver.resolve_control_binding(
            control_context::authority_id(),
            ControlBindingRequest::Point {
                device: device.as_ref(),
                point: points[0].as_ref(),
                value: &value,
            },
        )?;
        let control = Input::new()
            .expect("standalone original control input")
            .context(device.as_ref(), binding, Duration::from_secs(2), None);
        assert!(matches!(
            driver
                .write_point(Arc::clone(&device), Arc::clone(&points[0]), &value, control)
                .await?,
            ControlOutcome::ServiceAccepted { .. }
        ));
        let params = vec![
            (
                ModbusFunctionCode::WriteSingleCoil,
                10,
                1,
                DataType::Boolean,
                NGValue::Boolean(true),
            ),
            (
                ModbusFunctionCode::WriteSingleRegister,
                13,
                1,
                DataType::UInt16,
                NGValue::UInt16(0x5678),
            ),
            (
                ModbusFunctionCode::WriteMultipleCoils,
                30,
                9,
                DataType::Boolean,
                NGValue::Boolean(true),
            ),
            (
                ModbusFunctionCode::WriteMultipleRegisters,
                20,
                2,
                DataType::UInt32,
                NGValue::UInt32(0x11223344),
            ),
        ];
        let mut configured = Vec::new();
        let mut parameters = Vec::new();
        for (index, (function_code, address, quantity, data_type, value)) in
            params.into_iter().enumerate()
        {
            let parameter = ModbusParameter {
                name: format!("v{index}"),
                key: format!("v{index}"),
                data_type,
                required: true,
                default_value: None,
                max_value: None,
                min_value: None,
                transform: Transform::default(),
                function_code,
                address,
                quantity,
            };
            configured.push(parameter.clone());
            parameters.push((Arc::new(parameter) as Arc<dyn RuntimeParameter>, value));
        }
        let action: Arc<dyn RuntimeAction> = Arc::new(ModbusAction {
            id: 1,
            device_id: device.id(),
            name: "native action".into(),
            command: "native_action".into(),
            input_parameters: configured
                .into_iter()
                .map(|parameter| Arc::new(parameter) as Arc<dyn RuntimeParameter>)
                .collect(),
        });
        let binding = driver.resolve_control_binding(
            control_context::authority_id(),
            ControlBindingRequest::Action {
                device: device.as_ref(),
                action: action.as_ref(),
                parameters: &parameters,
            },
        )?;
        let control = Input::new()
            .expect("standalone original control input")
            .context(device.as_ref(), binding, Duration::from_secs(2), None);
        assert!(
            matches!(driver.execute_action(Arc::clone(&device), action, parameters, control).await?, ControlOutcome::ServiceAccepted { response: Some(evidence) } if evidence["acceptedRequests"] == 4 && evidence["notAttemptedRequests"] == 0)
        );
        let after = collect_compiled(&driver, &items, context(&items, 2)?).await?;
        let samples = after
            .data()
            .iter()
            .flat_map(|data| match data {
                NorthwardData::Telemetry(data) => data.values.as_slice(),
                _ => &[],
            })
            .collect::<Vec<_>>();
        for (id, expected) in [
            (1, NGValue::UInt16(0x1234)),
            (2, NGValue::Float64(9320.0)),
            (4, NGValue::Boolean(true)),
            (8, NGValue::UInt16(0x5678)),
            (9, NGValue::UInt32(0x11223344)),
            (10, NGValue::Boolean(true)),
        ] {
            assert_eq!(
                samples
                    .iter()
                    .find(|sample| sample.point_id == id)
                    .ok_or("missing readback")?
                    .value,
                Some(expected)
            );
        }
        driver.stop().await?;
        assert!(!driver
            .subscribe_connection_state()
            .borrow()
            .phase
            .is_connected());
        let mut requests = Vec::new();
        let report = time::timeout(Duration::from_secs(5), async {
            loop {
                let line = lines
                    .next_line()
                    .await?
                    .ok_or("native peer report missing")?;
                let value: Value = serde_json::from_str(&line)?;
                if value.get("function").is_some() {
                    requests.push(value.clone());
                }
                if value["active"] == 0 {
                    break Ok::<_, Box<dyn Error>>(value);
                }
            }
        })
        .await??;
        assert_eq!(report["reads"], 18);
        assert_eq!(report["writes"], 5);
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["function"] == 3 && request["address"] == 10)
                .count(),
            2
        );
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["function"] == 3
                    && request["address"] == 65400
                    && request["quantityOrValue"] == 125)
                .count(),
            2
        );
        if serial {
            assert_eq!(report["peer_exit_code"], 0);
            assert_eq!(report["pty_closed"], true);
            for pair in requests.windows(2) {
                let previous = pair[0]["atNs"].as_u64().ok_or("missing native time")?;
                let current = pair[1]["atNs"].as_u64().ok_or("missing native time")?;
                assert!(
                    current
                        .checked_sub(previous)
                        .is_some_and(|gap| gap >= 4_000_000),
                    "RTU requests bypassed configured t3.5"
                );
            }
        }
        eprintln!(
            "native libmodbus serial={serial} {byte_order:?}/{word_order:?} original requests/readbacks/stop: {}",
            serde_json::json!({"report":report,"requests":requests})
        );
        if serial {
            assert!(time::timeout(Duration::from_secs(5), peer.wait())
                .await??
                .success());
        } else {
            // The TCP listener accepts further sessions until its owner stops it.
            assert!(peer.try_wait()?.is_none());
            time::timeout(Duration::from_secs(5), peer.kill()).await??;
            assert!(!peer.wait().await?.success());
        }
    }
    Ok(())
}

async fn collect_compiled(
    driver: &impl Driver,
    items: &[CollectItem],
    context: CollectionContext,
) -> DriverResult<CollectionOutcome> {
    let generation = context.identity().generation;
    let caps = driver
        .session_capabilities(generation)?
        .unwrap_or_else(SessionCapabilities::static_default);
    let key = CollectionPlanCacheKey {
        activation_generation: ActivationGeneration::initial(),
        session_generation: SessionGeneration::from_raw(generation.session_epoch.get())
            .unwrap_or_else(SessionGeneration::initial),
        capabilities: caps,
        concurrency_profile: 1,
    };
    let root = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let compiled =
        driver.compile_collection_plan(generation, items, context.plan(), key, &budget)?;
    driver.execute_compiled_plan(&compiled, context).await
}
