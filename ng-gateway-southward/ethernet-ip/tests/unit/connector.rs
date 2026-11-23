//! Real supervisor and dual-stack endpoints expose accidental mixed-controller pools.
use super::*;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use ng_gateway_sdk::collection::plan::CollectionPlan;
use ng_gateway_sdk::{
    retry::RetryPolicy,
    southward::{
        model::ConnectionPolicy,
        supervised::SupervisedDriver,
        transport::noop::NoopSouthwardTransportMeter,
        types::{CollectionType, ReportType, Status},
        Driver,
    },
    supervision::{
        r#loop::{SupervisorLoop, SupervisorParams},
        state::Phase,
    },
};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpStream},
};
use tokio_util::sync::CancellationToken;

async fn registered_until_closed(mut stream: TcpStream) -> io::Result<()> {
    crate::test_support::wire::handshake(&mut stream).await?;
    let mut byte = [0];
    assert_eq!(
        stream.read(&mut byte).await?,
        0,
        "unpublished or stopped client must close"
    );
    Ok(())
}

#[tokio::test]
async fn one_pool_cannot_fall_back_to_another_endpoint_after_its_first_session(
) -> anyhow::Result<()> {
    let mut ips: Vec<IpAddr> = Vec::new();
    for endpoint in tokio::net::lookup_host(("localhost", 0)).await? {
        if !ips.contains(&endpoint.ip()) {
            ips.push(endpoint.ip());
        }
    }
    if ips.len() < 2 {
        return Err(anyhow::anyhow!(
            "dual-stack localhost is required for the actual DNS regression"
        ));
    }
    let first = TcpListener::bind(SocketAddr::new(ips[0], 0)).await?;
    let port = first.local_addr()?.port();
    let other = TcpListener::bind(SocketAddr::new(ips[1], port)).await?;
    let channel = Arc::new(EthernetIpChannel {
        id: 1,
        name: "pinned endpoint".into(),
        driver_id: 1,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Always,
        period: Some(1000),
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        config: serde_json::from_value(
            serde_json::json!({"host":"localhost","port":port,"poolSize":2,"controllerProfile":"logix5000","controllerIdentity":{"vendorId":1,"deviceType":14,"productCode":4660,"revisionMajor":32,"revisionMinor":2,"serialNumber":1985229328}}),
        )?,
    });
    let connector = EthernetIpConnector {
        prepared: crate::test_support::fixture::prepared(channel.as_ref())?,
        channel: Arc::clone(&channel),
        transport_meter: Arc::new(NoopSouthwardTransportMeter),
        handle: Arc::new(EthernetIpHandle::new(channel, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(8 * 1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        })),
    };
    let (supervisor, _) = SupervisorLoop::new_noop_with_span(
        connector,
        SupervisorParams {
            retry_policy: RetryPolicy::no_retry(),
            shutdown_timeout: Duration::from_secs(2),
            ..Default::default()
        },
        tracing::Span::none(),
        None,
    );
    let driver = SupervisedDriver::new(supervisor);
    let mut state = driver.subscribe_connection_state();
    let other_count = AtomicUsize::new(0);
    let stop = CancellationToken::new();
    let (first_closed, closed) = tokio::sync::oneshot::channel();
    let first_peer = async {
        let (stream, _) = first.accept().await?;
        drop(first);
        registered_until_closed(stream).await?;
        first_closed
            .send(())
            .map_err(|_| io::Error::other("closed observer retired"))?;
        Ok::<_, io::Error>(())
    };
    let other_peer = async {
        loop {
            let (stream, _) = tokio::select! {biased;_=stop.cancelled()=>return Ok::<_,io::Error>(()),accepted=other.accept()=>accepted?};
            other_count.fetch_add(1, Ordering::AcqRel);
            registered_until_closed(stream).await?;
        }
    };
    let operation = async {
        let mut closed = Some(closed);
        driver.start().await?;
        let phase = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let phase = state.borrow_and_update().phase;
                if matches!(phase, Phase::Connected | Phase::Failed) {
                    return Ok::<_, anyhow::Error>(phase);
                }
                state.changed().await?;
            }
        })
        .await??;
        if phase == Phase::Failed {
            let observed = closed
                .take()
                .ok_or_else(|| anyhow::anyhow!("missing warm-client observer"))?;
            tokio::time::timeout(Duration::from_secs(1), observed).await??;
        }
        driver.stop().await?;
        if let Some(observed) = closed {
            tokio::time::timeout(Duration::from_secs(1), observed).await??;
        }
        stop.cancel();
        Ok::<_, anyhow::Error>(phase)
    };
    let (phase, left, right) = tokio::join!(operation, first_peer, other_peer);
    left?;
    right?;
    assert_eq!(
        phase?,
        Phase::Failed,
        "an incomplete pool must not publish a mixed ready session"
    );
    assert_eq!(
        other_count.load(Ordering::Acquire),
        0,
        "later slots must stay pinned to the first registered endpoint"
    );
    Ok(())
}

use crate::test_support::wire;

/// Test host source changes generation at actual supervisor attempt boundaries.
#[derive(Debug, Default)]
struct EpochSource {
    epoch: std::sync::atomic::AtomicU64,
}
impl ng_gateway_sdk::ingress::SampleIngress for EpochSource {
    fn generation(
        &self,
    ) -> Result<ng_gateway_sdk::ingress::IngressGeneration, ng_gateway_sdk::ingress::IngressError>
    {
        let epoch = self.epoch.load(Ordering::Acquire);
        if epoch == 0 {
            return Err(ng_gateway_sdk::ingress::IngressError::ObsoleteGeneration);
        }
        Ok(ng_gateway_sdk::ingress::IngressGeneration {
            config_epoch: 1,
            session_epoch: epoch,
        })
    }
    fn retire_generation(
        &self,
        generation: ng_gateway_sdk::ingress::IngressGeneration,
    ) -> Result<(), ng_gateway_sdk::ingress::IngressError> {
        self.epoch
            .compare_exchange(
                generation.session_epoch,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|_| ng_gateway_sdk::ingress::IngressError::ObsoleteGeneration)
    }
    fn accept(
        &self,
        _: ng_gateway_sdk::ingress::IngressGeneration,
        _: &[ng_gateway_sdk::northward::NorthwardData],
    ) -> Result<ng_gateway_sdk::ingress::IngressReceipt, ng_gateway_sdk::ingress::IngressError>
    {
        Err(ng_gateway_sdk::ingress::IngressError::UnsupportedEnvelope)
    }
    fn accept_before(
        &self,
        _: ng_gateway_sdk::ingress::IngressGeneration,
        _: &[ng_gateway_sdk::northward::NorthwardData],
        _: Instant,
    ) -> Result<ng_gateway_sdk::ingress::TimedIngressReceipt, ng_gateway_sdk::ingress::IngressError>
    {
        Err(ng_gateway_sdk::ingress::IngressError::UnsupportedEnvelope)
    }
    fn accept_with_work(
        &self,
        generation: ng_gateway_sdk::ingress::IngressGeneration,
        data: &[ng_gateway_sdk::northward::NorthwardData],
        deadline: Option<std::time::Instant>,
        _work: &mut ng_gateway_sdk::ingress::IngressWork,
    ) -> Result<ng_gateway_sdk::ingress::TimedIngressReceipt, ng_gateway_sdk::ingress::IngressError>
    {
        // This observation double has no authoritative Core preparation workspace.
        match deadline {
            Some(deadline) => self.accept_before(generation, data, deadline),
            None => self.accept(generation, data).map(|receipt| {
                ng_gateway_sdk::ingress::TimedIngressReceipt {
                    receipt,
                    admitted_at: std::time::Instant::now(),
                }
            }),
        }
    }

    fn accept_patches(
        &self,
        _: ng_gateway_sdk::ingress::IngressGeneration,
        _: &[ng_gateway_sdk::ingress::PointPatch],
    ) -> Result<ng_gateway_sdk::ingress::IngressReceipt, ng_gateway_sdk::ingress::IngressError>
    {
        Err(ng_gateway_sdk::ingress::IngressError::UnsupportedEnvelope)
    }
}
impl ng_gateway_sdk::supervision::observer::Observer for EpochSource {
    fn on_state(&self, state: &ng_gateway_sdk::supervision::state::ConnectionState) {
        match state.phase {
            Phase::Connecting => self.epoch.store(state.attempt, Ordering::Release),
            Phase::Disconnected | Phase::Failed => self.epoch.store(0, Ordering::Release),
            _ => {}
        }
    }
    fn on_failure(&self, _: &ng_gateway_sdk::supervision::state::FailureReport) {}
    fn on_backoff(&self, _: Duration, _: &ng_gateway_sdk::supervision::state::RetryBudgetSnapshot) {
    }
}

use ng_gateway_test_support::control_context;

#[tokio::test]
async fn actual_supervisor_reconnects_after_dropped_read_rejects_old_generation_and_closes(
) -> anyhow::Result<()> {
    use crate::types::{
        EthernetIpAction, EthernetIpDevice, EthernetIpParameter, EthernetIpPoint, TagAddressKind,
    };
    use ng_gateway_sdk::{
        collection::{CollectionContext, CollectionIdentity},
        control::{
            ControlBindingRequest, ControlContext, ControlIdentity, ControlOutcome, ControlTarget,
        },
        ingress::IngressGeneration,
        southward::{
            types::{AccessMode, DataPointType, DataType},
            RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
        },
        transform::Transform,
        value::NGValue,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let channel = Arc::new(EthernetIpChannel {
        id: 1,
        name: "lifecycle".into(),
        driver_id: 1,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Always,
        period: Some(1000),
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        config: serde_json::from_value(
            serde_json::json!({"controllerProfile":"logix5000","controllerIdentity":{"vendorId":1,"deviceType":14,"productCode":4660,"revisionMajor":32,"revisionMinor":2,"serialNumber":1985229328},"host":"127.0.0.1","port":port}),
        )?,
    });
    let connector = EthernetIpConnector {
        prepared: crate::test_support::fixture::prepared(channel.as_ref())?,
        channel: Arc::clone(&channel),
        transport_meter: Arc::new(NoopSouthwardTransportMeter),
        handle: Arc::new(EthernetIpHandle::new(channel, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(8 * 1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        })),
    };
    // Retain the existing fixture handle's original admission domain.
    let receiving = Shared::try_new(&connector.handle.staging, || {
        DataLease::from(ByteLease::new(connector.handle.staging.clone()))
    })?;
    let source = Arc::new(EpochSource::default());
    let (supervisor, _) = SupervisorLoop::new(
        connector,
        SupervisorParams::default(),
        Arc::clone(&source) as Arc<dyn ng_gateway_sdk::supervision::observer::Observer>,
        Some(Arc::clone(&source) as Arc<dyn ng_gateway_sdk::ingress::SampleIngress>),
    );
    let driver = SupervisedDriver::new(supervisor);
    let mut state = driver.subscribe_connection_state();
    let device: Arc<dyn RuntimeDevice> = Arc::new(EthernetIpDevice {
        id: 1,
        channel_id: 1,
        device_name: "lifecycle".into(),
        device_type: "fixture".into(),
        status: Status::Enabled,
    });
    let point: Arc<dyn RuntimePoint> = Arc::new(EthernetIpPoint {
        id: 1,
        device_id: 1,
        name: "Counter".into(),
        key: "counter".into(),
        r#type: DataPointType::Telemetry,
        data_type: DataType::Int32,
        access_mode: AccessMode::ReadWrite,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform::default(),
        target: crate::types::TagTarget::try_from((
            serde_json::json!({"tagName":"Counter","addressKind":TagAddressKind::Scalar}),
            DataType::Int32,
        ))?,
    });
    let points: Arc<[Arc<dyn RuntimePoint>]> = Arc::from([Arc::clone(&point)]);
    let items = [(Arc::clone(&device), points)];
    let collection = |epoch| {
        CollectionContext::new(
            CollectionIdentity {
                generation: IngressGeneration {
                    config_epoch: 1,
                    session_epoch: epoch,
                },
                attempt: epoch,
            },
            CollectionPlan::from_items(&items, {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(8 * 1024 * 1024).expect("test quota total"))
                    .expect("test budget admission")
            })?,
            Instant::now() + Duration::from_secs(3),
            CancellationToken::new(),
        )
    };
    let (started, observed) = tokio::sync::oneshot::channel();
    let frames = AtomicUsize::new(0);
    let target = async {
        let (mut first, _) = listener.accept().await?;
        wire::handshake(&mut first).await?;
        let initial_write = wire::data_request(&mut first).await?;
        assert_eq!(initial_write[50], 0x4D);
        frames.fetch_add(1, Ordering::AcqRel);
        wire::write_reply(&mut first, &initial_write, &[0xCD, 0, 0, 0]).await?;
        let request = wire::data_request(&mut first).await?;
        assert_eq!(wire::cip(&request)?, b"\x4c\x05\x91\x07Counter\x00\x01\x00");
        frames.fetch_add(1, Ordering::AcqRel);
        started
            .send(())
            .map_err(|_| io::Error::other("dropped observation"))?;
        let mut byte = [0];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), first.read(&mut byte)).await??,
            0
        );
        let (mut next, _) = listener.accept().await?;
        wire::handshake(&mut next).await?;
        let mut value = 41i32;
        for service in [0x4C, 0x4D, 0x4C, 0x4D, 0x4C] {
            let request = wire::data_request(&mut next).await?;
            assert_eq!(request[50], service);
            frames.fetch_add(1, Ordering::AcqRel);
            if service == 0x4D {
                let data_end = 50 + usize::from(u16::from_le_bytes([request[48], request[49]]));
                value = i32::from_le_bytes(request[data_end - 4..data_end].try_into()?);
                wire::write_reply(&mut next, &request, &[0xCD, 0, 0, 0]).await?;
            } else {
                assert_eq!(wire::cip(&request)?, b"\x4c\x05\x91\x07Counter\x00\x01\x00");
                let mut reply = vec![0xCC, 0, 0, 0, 0xC4, 0];
                reply.extend_from_slice(&value.to_le_bytes());
                wire::reply(&mut next, &request, Some(&reply)).await?;
            }
        }
        assert_eq!(value, 99);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), next.read(&mut byte)).await??,
            0
        );
        Ok::<_, anyhow::Error>(())
    };
    let operation = async {
        driver.start().await?;
        wait_attempt(&mut state, 1).await?;
        let initial = NGValue::Int32(17);
        let initial_binding = driver.resolve_control_binding(
            control_context::authority_id(),
            ControlBindingRequest::Point {
                device: device.as_ref(),
                point: point.as_ref(),
                value: &initial,
            },
        )?;
        let outcome = driver
            .write_point(
                Arc::clone(&device),
                Arc::clone(&point),
                &initial,
                control_context::Input::new()
                    .expect("standalone original control input")
                    .context(
                        device.as_ref(),
                        initial_binding,
                        Duration::from_secs(2),
                        Some(Arc::new(control_context::JournalProbe::new(Some(
                            16 * 1024,
                        )))),
                    ),
            )
            .await?;
        assert!(matches!(outcome, ControlOutcome::ServiceAccepted { .. }));
        let mut read = Box::pin(driver.collect_data(&items, collection(1)?));
        tokio::select! {result=&mut read=>return Err(anyhow::anyhow!("read completed before drop: {result:?}")),result=observed=>result?};
        drop(read);
        wait_attempt(&mut state, 2).await?;
        assert!(driver.collect_data(&items, collection(1)?).await.is_err());
        for expected in [41, 73, 99] {
            if expected != 41 {
                let value = NGValue::Int32(expected);
                let binding = driver.resolve_control_binding(
                    control_context::authority_id(),
                    ControlBindingRequest::Point {
                        device: device.as_ref(),
                        point: point.as_ref(),
                        value: &value,
                    },
                )?;
                let id = uuid::Uuid::new_v4();
                let context = ControlContext::new(
                    ControlIdentity {
                        operation_id: id,
                        principal: Arc::from("lifecycle"),
                        scope: Arc::from("isolated"),
                        idempotency_key: Arc::from(id.to_string()),
                    },
                    ControlTarget {
                        channel_id: 1,
                        device_id: 1,
                        binding,
                        authority_binding_revision: 1,
                        configuration_revision: 1,
                        generation: IngressGeneration {
                            config_epoch: 1,
                            session_epoch: 2,
                        },
                    },
                    Instant::now() + Duration::from_secs(2),
                    CancellationToken::new(),
                    Arc::new(control_context::JournalProbe::new(Some(16 * 1024))),
                    receiving.clone(),
                );
                let outcome = if expected == 73 {
                    driver
                        .write_point(Arc::clone(&device), Arc::clone(&point), &value, context)
                        .await?
                } else {
                    let parameter = EthernetIpParameter {
                        name: "value".into(),
                        key: "value".into(),
                        data_type: DataType::Int32,
                        required: true,
                        default_value: None,
                        min_value: None,
                        max_value: None,
                        transform: Transform::default(),
                        target: crate::types::TagTarget::try_from((
                            serde_json::json!({"tagName":"Counter","addressKind":TagAddressKind::Scalar}),
                            DataType::Int32,
                        ))?,
                    };
                    let inputs: Vec<(Arc<dyn RuntimeParameter>, NGValue)> =
                        vec![(Arc::new(parameter.clone()), value)];
                    let action: Arc<dyn RuntimeAction> = Arc::new(EthernetIpAction {
                        id: 1,
                        device_id: 1,
                        name: "set counter".into(),
                        command: "write".into(),
                        input_parameters: vec![Arc::new(parameter)],
                    });
                    driver
                        .execute_action(Arc::clone(&device), action, inputs, context)
                        .await?
                };
                assert!(matches!(outcome, ControlOutcome::ServiceAccepted { .. }));
            }
            let outcome = driver.collect_data(&items, collection(2)?).await?;
            assert!(outcome.fully_observed());
            let got = outcome
                .data()
                .iter()
                .filter_map(|data| match data {
                    ng_gateway_sdk::northward::NorthwardData::Telemetry(data) => {
                        data.values.first().and_then(|sample| sample.value.as_ref())
                    }
                    _ => None,
                })
                .next();
            assert_eq!(got, Some(&NGValue::Int32(expected)));
        }
        driver.stop().await?;
        driver.stop().await?;
        assert!(driver.collect_data(&items, collection(2)?).await.is_err());
        Ok::<_, anyhow::Error>(())
    };
    let (operation, target) = tokio::join!(operation, target);
    operation?;
    target?;
    assert_eq!(frames.load(Ordering::Acquire), 7);
    Ok(())
}

async fn wait_attempt(
    state: &mut tokio::sync::watch::Receiver<
        Arc<ng_gateway_sdk::supervision::state::ConnectionState>,
    >,
    attempt: u64,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let state_now = state.borrow_and_update().clone();
            if state_now.phase == Phase::Connected && state_now.attempt == attempt {
                return Ok::<_, anyhow::Error>(());
            }
            if state_now.phase == Phase::Failed {
                return Err(anyhow::anyhow!("supervisor failed: {state_now:?}"));
            }
            state.changed().await?;
        }
    })
    .await?
}

#[tokio::test]
async fn a_different_identity_in_a_later_pool_slot_never_publishes_ready_or_retains_warm_clients(
) -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let channel = Arc::new(EthernetIpChannel {
        id: 1,
        name: "identity mismatch".into(),
        driver_id: 1,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Always,
        period: Some(1000),
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        config: serde_json::from_value(
            serde_json::json!({"host":"127.0.0.1","port":port,"poolSize":2,"controllerProfile":"logix5000","controllerIdentity":{"vendorId":1,"deviceType":14,"productCode":4660,"revisionMajor":32,"revisionMinor":2,"serialNumber":1985229328}}),
        )?,
    });
    let connector = EthernetIpConnector {
        prepared: crate::test_support::fixture::prepared(channel.as_ref())?,
        channel: Arc::clone(&channel),
        transport_meter: Arc::new(NoopSouthwardTransportMeter),
        handle: Arc::new(EthernetIpHandle::new(channel, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(8 * 1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        })),
    };
    let (supervisor, _) = SupervisorLoop::new_noop_with_span(
        connector,
        SupervisorParams {
            retry_policy: RetryPolicy::no_retry(),
            shutdown_timeout: Duration::from_secs(2),
            ..SupervisorParams::default()
        },
        tracing::Span::none(),
        None,
    );
    let driver = SupervisedDriver::new(supervisor);
    let mut states = driver.subscribe_connection_state();
    let peer = async {
        let mut clients = Vec::new();
        for serial in [0x76543210u32, 0x76543211] {
            let (mut stream, _) = listener.accept().await?;
            wire::register_and_negotiate(&mut stream).await?;
            let query = wire::packet(&mut stream).await?;
            assert_eq!(wire::cip(&query)?, &[1, 2, 0x20, 1, 0x24, 1]);
            let mut identity = vec![0x81, 0, 0, 0, 1, 0, 14, 0, 0x34, 0x12, 32, 2, 0, 0];
            identity.extend_from_slice(&serial.to_le_bytes());
            identity.extend_from_slice(&[3, b'L', b'A', b'B']);
            crate::test_support::wire::reply(&mut stream, &query, Some(&identity)).await?;
            clients.push(stream);
        }
        for mut client in clients {
            let mut byte = [0];
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), client.read(&mut byte)).await??,
                0,
                "failed pool must close every warm transport without symbolic traffic"
            );
        }
        Ok::<_, anyhow::Error>(())
    };
    let operation = async {
        driver.start().await?;
        let phase = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let phase = states.borrow_and_update().phase;
                if matches!(phase, Phase::Failed | Phase::Connected) {
                    return Ok::<_, anyhow::Error>(phase);
                }
                states.changed().await?;
            }
        })
        .await??;
        driver.stop().await?;
        assert_eq!(phase, Phase::Failed);
        Ok::<_, anyhow::Error>(())
    };
    let (result, peer) = tokio::join!(operation, peer);
    result?;
    peer?;
    Ok(())
}

#[test]
fn every_pool_catalog_requires_a_host_material_reservation_before_connect() -> anyhow::Result<()> {
    for pool_size in [1u8, 2, 8] {
        let config: EthernetIpChannelConfig = serde_json::from_value(serde_json::json!({
            "host":"127.0.0.1", "poolSize":pool_size,
            "controllerProfile":"logix5000",
            "controllerIdentity":{"vendorId":1,"deviceType":14,"productCode":4660,"revisionMajor":32,"revisionMinor":2,"serialNumber":1985229328}
        }))?;
        let minimum = config
            .max_metadata_bytes
            .checked_mul(usize::from(pool_size))
            .ok_or_else(|| anyhow::anyhow!("metadata reservation overflow"))?;
        let channel = EthernetIpChannel {
            id: 1,
            name: "catalog ownership".into(),
            driver_id: 1,
            collection_type: CollectionType::Collection,
            report_type: ReportType::Always,
            period: Some(1000),
            status: Status::Enabled,
            connection_policy: ConnectionPolicy::default(),
            config,
        };
        let reserved = EthernetIpConnector::preparation_bytes(&channel)?;
        assert!(
            reserved >= minimum,
            "native catalog capacity bypassed host material admission: {reserved} < {minimum}"
        );
    }
    Ok(())
}
