//! Actual supervised data/control paths against an independently encoded manual peer.

use control_context::Input;
use tracing::Span;
#[path = "support/common.rs"]
mod common;
use common::{build_init_context, build_versioned_topology, init_tracing};
use ng_driver_dlt645::{
    connector::Dl645Connector,
    types::{BcdFormat, Dl645Action, Dl645FunctionCode, Dl645Parameter, Dl645Version},
};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    generation::{ActivationGeneration, ConfigEpoch, SessionEpoch, SessionGeneration},
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{
        plan::CollectionPlan, CollectionContext, CollectionIdentity, CollectionOutcome,
        PointCollectionStatus,
    },
    control::{ControlBindingRequest, ControlOutcome},
    error::{DriverError, DriverResult},
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    northward::NorthwardData,
    southward::{
        supervised::SupervisedDriver, types::AccessMode, CollectItem, Driver, RuntimeParameter,
    },
    supervision::{
        protocol::Connector,
        r#loop::{SupervisorLoop, SupervisorParams},
    },
    transform::Transform,
};

use ng_gateway_test_support::{control_context, peer::ScriptPeer};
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

#[tokio::test]
#[ignore = "requires explicitly configured independently encoded reference peer"]
async fn all_control_families_preserve_edition_reply_and_uncertainty_on_real_tcp(
) -> Result<(), Box<dyn Error>> {
    init_tracing();

    for (edition, version, fault) in [
        (1997, Dl645Version::V1997, "normal"),
        (2007, Dl645Version::V2007, "normal"),
        (2007, Dl645Version::V2007, "rejected"),
        (2007, Dl645Version::V2007, "wrong-function"),
        (2007, Dl645Version::V2007, "wrong-address"),
        (2007, Dl645Version::V2007, "nonempty"),
        (2007, Dl645Version::V2007, "silent"),
    ] {
        let mut peer = Command::from(ScriptPeer::Dlt645.command(env!("CARGO_MANIFEST_DIR"))?)
            .args(["--version", &edition.to_string(), "--control-fault", fault])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let mut lines = BufReader::new(peer.stdout.take().ok_or("no peer output")?).lines();
        let ready = time::timeout(Duration::from_secs(5), lines.next_line())
            .await??
            .ok_or("peer not ready")?;
        let ready: Value = serde_json::from_str(&ready)?;
        let port = u16::try_from(ready["port"].as_u64().ok_or("missing port")?)?;
        let (channel, device, points) = build_versioned_topology(
            version,
            "127.0.0.1",
            port,
            "000000000001",
            &[if edition == 1997 { "9010" } else { "00000100" }],
        );
        let (mut init, device, _) = build_init_context(channel, device, points);
        init.ingress = Arc::new(FixtureGeneration(AtomicBool::new(true)));
        let ingress = Arc::clone(&init.ingress);
        let connector = Dl645Connector::new(init).await?;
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
        .await??;
        let services = if edition == 1997 || fault != "normal" {
            vec![(Dl645FunctionCode::ClearMaxDemand, NGValue::Boolean(true))]
        } else {
            vec![
                (
                    Dl645FunctionCode::Freeze,
                    NGValue::String(Arc::from("99999999")),
                ),
                (Dl645FunctionCode::ClearMaxDemand, NGValue::Boolean(true)),
                (Dl645FunctionCode::ClearMeter, NGValue::Boolean(true)),
                (
                    Dl645FunctionCode::ClearEvents,
                    NGValue::String(Arc::from("FFFFFFFF")),
                ),
                (
                    Dl645FunctionCode::ClearEvents,
                    NGValue::String(Arc::from("030001FF")),
                ),
            ]
        };
        let expected = services.len();
        let mut records = Vec::new();
        for (function_code, value) in services {
            let parameter = Dl645Parameter {
                name: "Native control input".into(),
                key: "input".into(),
                data_type: value.data_type(),
                required: true,
                default_value: None,
                max_value: None,
                min_value: None,
                transform: Transform::default(),
                bcd: None,
                function_code,
                di: None,
            };
            let action = Dl645Action {
                id: 1,
                device_id: device.id(),
                name: "Original control service".into(),
                command: "native-control".into(),
                input_parameters: vec![Arc::new(parameter.clone())],
            };
            let inputs = [(Arc::new(parameter) as Arc<dyn RuntimeParameter>, value)];
            let binding = driver.resolve_control_binding(
                control_context::authority_id(),
                ControlBindingRequest::Action {
                    device: device.as_ref(),
                    action: &action,
                    parameters: &inputs,
                },
            )?;
            let outcome = driver
                .execute_action(
                    Arc::clone(&device),
                    Arc::new(action),
                    inputs.to_vec(),
                    Input::new()
                        .expect("standalone original control input")
                        .context(device.as_ref(), binding, Duration::from_millis(250), None),
                )
                .await?;
            match (edition, fault, outcome) {
                (2007, "normal", ControlOutcome::ServiceAccepted { .. })
                | (2007, "rejected", ControlOutcome::ProtocolRejected { .. }) => {}
                (_, _, ControlOutcome::Indeterminate { .. })
                    if edition == 1997 || fault != "normal" && fault != "rejected" => {}
                _ => return Err("incorrect original control certainty".into()),
            }
            // Send-only is deliberately uncertain; wait for independent wire observation
            // before terminating this lab peer, without changing the driver outcome.
            time::timeout(Duration::from_secs(2), async {
                loop {
                    let line = lines
                        .next_line()
                        .await?
                        .ok_or("peer closed before control observation")?;
                    let record: Value = serde_json::from_str(&line)?;
                    let control = matches!(
                        record["state"].as_str(),
                        Some("freeze" | "clearMaximum" | "clearMeter" | "clearEvents")
                    );
                    records.push(record);
                    if control {
                        break Ok::<_, Box<dyn Error>>(());
                    }
                }
            })
            .await??;
        }
        time::timeout(Duration::from_secs(2), driver.stop()).await??;
        peer.start_kill()?;
        peer.wait().await?;
        while let Some(line) = lines.next_line().await? {
            records.push(serde_json::from_str::<Value>(&line)?);
        }
        let controls = records
            .iter()
            .filter(|r| {
                matches!(
                    r["state"].as_str(),
                    Some("freeze" | "clearMaximum" | "clearMeter" | "clearEvents")
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(controls.len(), expected);
        for record in controls {
            assert_eq!(record["applied"], fault != "rejected");
            assert_eq!(record["acknowledged"], edition == 2007 && fault == "normal");
        }
        println!("CONTROL_PROFILE edition={edition} fault={fault} services={expected} stop=joined");
    }
    Ok(())
}

/// This direct driver fixture owns a visibility token, not a Core storage receipt.
#[derive(Debug)]
struct FixtureGeneration(AtomicBool);
impl SampleIngress for FixtureGeneration {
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

#[tokio::test]
#[ignore = "requires explicitly configured independently encoded reference peer"]
async fn both_native_editions_keep_alias_collection_writes_actions_and_stop_on_real_tcp(
) -> Result<(), Box<dyn Error>> {
    init_tracing();

    for (version, number, di) in [
        (Dl645Version::V1997, 1997, "9010"),
        (Dl645Version::V2007, 2007, "00000100"),
    ] {
        let mut child = Command::from(ScriptPeer::Dlt645.command(env!("CARGO_MANIFEST_DIR"))?)
            .args(["--version", &number.to_string()])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let stdout = child.stdout.take().ok_or("missing reference output")?;
        let mut lines = BufReader::new(stdout).lines();
        let ready = time::timeout(Duration::from_secs(5), lines.next_line())
            .await??
            .ok_or("no ready record")?;
        let ready: Value = serde_json::from_str(&ready)?;
        let port = u16::try_from(ready["port"].as_u64().ok_or("no peer port")?)?;
        let (channel, device, mut points) =
            build_versioned_topology(version, "127.0.0.1", port, "000000000001", &[di, di]);
        for point in &mut points {
            point.access_mode = AccessMode::ReadWrite;
        }
        points[1].transform.transform_scale = Some(2.0);
        let (mut ctx, device, points) = build_init_context(channel, device, points);
        ctx.ingress = Arc::new(FixtureGeneration(AtomicBool::new(true)));
        let ingress = Arc::clone(&ctx.ingress);
        let connector = Dl645Connector::new(ctx).await?;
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
        .await??;
        let items = [(Arc::clone(&device), Arc::clone(&points))];
        let collect = |attempt| {
            CollectionContext::new(
                CollectionIdentity {
                    generation: IngressGeneration {
                        config_epoch: ConfigEpoch::initial(),
                        session_epoch: SessionEpoch::initial(),
                    },
                    attempt,
                },
                CollectionPlan::from_items(&items, {
                    let root = ByteBudget::control_bytes().expect("test root layout");
                    ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                        .expect("test budget admission")
                })?,
                Instant::now() + Duration::from_secs(3),
                CancellationToken::new(),
            )
        };
        let first = collect_compiled(&driver, &items, collect(1)?).await?;
        let samples = first
            .data()
            .iter()
            .filter_map(|data| match data {
                NorthwardData::Telemetry(data) => Some(data.values.as_slice()),
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].value.as_ref(), Some(&NGValue::Float64(12.34)));
        assert_eq!(samples[1].value.as_ref(), Some(&NGValue::Float64(24.68)));
        assert_eq!(samples[0].received_time, samples[1].received_time);
        let wire_value = NGValue::Float64(10.0);
        let binding = driver.resolve_control_binding(
            control_context::authority_id(),
            ControlBindingRequest::Point {
                device: device.as_ref(),
                point: points[0].as_ref(),
                value: &wire_value,
            },
        )?;
        let outcome = driver
            .write_point(
                Arc::clone(&device),
                Arc::clone(&points[0]),
                &wire_value,
                Input::new()
                    .expect("standalone original control input")
                    .context(device.as_ref(), binding, Duration::from_secs(2), None),
            )
            .await?;
        assert!(matches!(outcome, ControlOutcome::ServiceAccepted { .. }));
        let action = Dl645Action {
            id: 1,
            device_id: device.id(),
            name: "Exact BCD Action".into(),
            command: "exact-bcd".into(),
            input_parameters: vec![Arc::new(Dl645Parameter {
                name: "Value".into(),
                key: "value".into(),
                data_type: DataType::Float64,
                required: true,
                default_value: None,
                max_value: None,
                min_value: None,
                transform: Transform::default(),
                bcd: Some(BcdFormat::new(4, 2, false, "1".into()).expect("valid test BCD field")),
                function_code: Dl645FunctionCode::WriteData,
                di: Some(u32::from_str_radix(di, 16)?),
            })],
        };
        let parameter = Arc::clone(&action.input_parameters[0]);
        let value = NGValue::Float64(15.0);
        let parameters = [(Arc::clone(&parameter), value.clone())];
        let binding = driver.resolve_control_binding(
            control_context::authority_id(),
            ControlBindingRequest::Action {
                device: device.as_ref(),
                action: &action,
                parameters: &parameters,
            },
        )?;
        let outcome = driver
            .execute_action(
                Arc::clone(&device),
                Arc::new(action),
                parameters.to_vec(),
                Input::new()
                    .expect("standalone original control input")
                    .context(device.as_ref(), binding, Duration::from_secs(2), None),
            )
            .await?;
        assert!(matches!(outcome, ControlOutcome::ServiceAccepted { .. }));
        let after = collect_compiled(&driver, &items, collect(2)?).await?;
        let sample = after
            .data()
            .iter()
            .find_map(|data| match data {
                NorthwardData::Telemetry(data) => data.values.first(),
                _ => None,
            })
            .ok_or("missing actual readback")?;
        assert_eq!(sample.value.as_ref(), Some(&NGValue::Float64(15.0)));
        // The station returns two fragments per DI and explicitly refuses the all-ones DI.
        let (low, high, absent) = match version {
            Dl645Version::V1997 => ("9011", "9012", "FFFF"),
            Dl645Version::V2007 => ("00000101", "00000102", "FFFFFFFF"),
        };
        let (channel, meter, mut sparse) = build_versioned_topology(
            version,
            "127.0.0.1",
            port,
            "000000000001",
            &[high, low, absent, low],
        );
        for (point, id) in sparse.iter_mut().zip([3, 7, 1, 5]) {
            point.id = id;
        }
        sparse[3].transform.transform_scale = Some(2.0);
        let (channel2, meter2, mut replaced) = build_versioned_topology(
            version,
            "127.0.0.1",
            port,
            "000000000001",
            &[high, low, absent, low],
        );
        for (other, point) in replaced.iter_mut().zip(&sparse) {
            other.id = point.id;
        }
        replaced[1].key = "unrelated".into();
        let (_, meter, sparse) = build_init_context(channel, meter, sparse);
        let (_, meter2, replaced) = build_init_context(channel2, meter2, replaced);
        let sparse = [(meter, sparse)];
        let budget = ByteBudget::try_new(ByteBudget::control_bytes()? + 1024 * 1024)?;
        let plan = CollectionPlan::from_items(&sparse, budget)?;
        let context = |attempt| {
            CollectionContext::new(
                CollectionIdentity {
                    generation: after.identity().generation,
                    attempt,
                },
                Arc::clone(&plan),
                Instant::now() + Duration::from_secs(3),
                CancellationToken::new(),
            )
        };
        let mismatch = collect_compiled(&driver, &[(meter2, replaced)], context(3)?).await;
        let result = collect_compiled(&driver, &sparse, context(4)?).await?;
        let samples = result
            .data()
            .iter()
            .filter_map(|data| match data {
                NorthwardData::Telemetry(data) => Some(data.values.as_slice()),
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(
            samples.iter().map(|p| p.point_id).collect::<Vec<_>>(),
            [7, 5, 3]
        );
        for (sample, (ordinal, value)) in samples.iter().zip([(3, 12.34), (2, 24.68), (1, 12.34)]) {
            assert!(Arc::ptr_eq(
                &sample.point_key,
                &plan.points()[ordinal].point_key
            ));
            assert_eq!(sample.value.as_ref(), Some(&NGValue::Float64(value)));
        }
        assert_eq!(samples[0].received_time, samples[1].received_time);
        assert!(!result.fully_observed());
        assert_eq!(
            result
                .coverage()
                .iter()
                .map(|entry| (entry.point_id, entry.status))
                .collect::<Vec<_>>(),
            [
                (1, PointCollectionStatus::Missing),
                (3, PointCollectionStatus::Observed),
                (5, PointCollectionStatus::Observed),
                (7, PointCollectionStatus::Observed)
            ]
        );
        time::timeout(Duration::from_secs(2), driver.stop()).await??;
        child.start_kill()?;
        child.wait().await?;
        let mut records = Vec::new();
        while let Some(line) = lines.next_line().await? {
            records.push(serde_json::from_str::<Value>(&line)?);
        }
        assert!(
            matches!(mismatch, Err(DriverError::ConfigurationError(_))),
            "mismatched compiled key"
        );
        let ids = |state: &str| {
            records
                .iter()
                .filter(|record| record["state"] == state)
                .filter_map(|record| record["di"].as_u64())
                .collect::<Vec<_>>()
        };
        let original = u64::from_str_radix(di, 16)?;
        let expected = [
            original,
            original,
            u64::from_str_radix(low, 16)?,
            u64::from_str_radix(high, 16)?,
        ];
        assert_eq!(
            ids("read"),
            expected,
            "one read per DI and no read for mismatched keys"
        );
        assert_eq!(ids("continuation"), expected);
        assert_eq!(ids("rejected"), [u64::from_str_radix(absent, 16)?]);
        assert_eq!(
            records
                .iter()
                .filter(|record| record["state"] == "write")
                .count(),
            2
        );
        assert!(records
            .iter()
            .any(|record| record["state"] == "write" && record["value"] == "00150000"));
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
