//! Exercise session publication, retirement and applied prefixes with the real listener.

use super::{tests::StubRuntime, MonitorCompletion, OpcuaServerConnector};
use crate::{
    config::OpcuaServerPluginConfig, handle::OpcuaServerHandle, session::OpcuaServerSession,
};
use chrono::Utc;
use ng_gateway_models::{
    sample::PointSample,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    delivery::{
        output::{Output, Recorder},
        DeliveryConfirmation, DeliveryError, DeliveryFencing, DeliveryPayload, DeliveryRequest,
    },
    error::{NorthwardError, NorthwardResult},
    installation::InstallationRoot,
    northward::{
        event_ingress::NorthwardEventSender,
        model::{PointMeta, PointSnapshot, TelemetryData},
        runtime_api::{NorthwardRuntimeApi, PointChanges, PointList, ScopeChange, ScopeChanges},
        supervised::NorthwardHandle,
        NorthwardData, NorthwardInitContext,
    },
    retry::RetryPolicy,
    southward::{
        types::{AccessMode, DataPointType},
        RuntimeDelta,
    },
    supervision::{
        observer::NoopObserverFactory,
        protocol::{Connector, SessionContext},
        r#loop::{SupervisorLoop, SupervisorParams},
        state::{FailureKind, FailurePhase, Phase},
    },
};
use parking_lot::Mutex;
use std::{
    error::Error,
    net::TcpListener,
    sync::{
        atomic::{AtomicI32, AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::{
    sync::{
        broadcast::{self, Sender as BroadcastSender},
        mpsc,
        watch::{self, Sender},
    },
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Give the TCP listener its own child of the real attempt. Cancelling that
/// child ends the listener while the supervisor and session keep running.
struct ListenerControl {
    inner: OpcuaServerConnector,
    active: Sender<Option<(u64, CancellationToken)>>,
}

#[async_trait::async_trait]
impl Connector for ListenerControl {
    type InitContext = NorthwardInitContext;
    type Handle = OpcuaServerHandle;
    type Session = OpcuaServerSession;

    async fn new(init: Self::InitContext) -> NorthwardResult<Self> {
        Ok(Self {
            inner: OpcuaServerConnector::from_init(init).await?,
            active: watch::channel(None).0,
        })
    }

    async fn connect(&self, mut ctx: SessionContext) -> NorthwardResult<Self::Session> {
        let attempt = ctx.attempt;
        let listener = ctx.cancel.child_token();
        ctx.cancel = listener.clone();
        let session = self.inner.connect(ctx).await?;
        drop(self.active.send_replace(Some((attempt, listener))));
        Ok(session)
    }

    async fn shutdown(&self) -> NorthwardResult<()> {
        self.inner.shutdown().await
    }

    fn classify_error(&self, phase: FailurePhase, error: &NorthwardError) -> FailureKind {
        self.inner.classify_error(phase, error)
    }
}

/// First refuse subscription, then end the stream during enumeration. Later
/// attempts expose independent scope and topology producers to the test.
struct Catalog {
    budget: ByteBudget,
    points: Vec<Arc<PointMeta>>,
    attempts: AtomicUsize,
    lists: AtomicUsize,
    denied: AtomicI32,
    renamed: AtomicI32,
    scope: Mutex<Option<BroadcastSender<ScopeChange>>>,
    topology: Mutex<Option<BroadcastSender<RuntimeDelta>>>,
    delay: Mutex<Option<(i32, Instant)>>,
    interrupt: Mutex<Option<CancellationToken>>,
}

impl NorthwardRuntimeApi for Catalog {
    fn get_point_meta(&self, id: i32) -> NorthwardResult<Option<PointSnapshot>> {
        if id == 64 {
            if let Some(token) = self.interrupt.lock().take() {
                // Arm the actual session selector. The synchronous application
                // finishes the first chunk before yielding back to that selector.
                token.cancel();
            }
        }
        let delay = self.delay.lock().take_if(|entry| entry.0 == id);
        if let Some((_, until)) = delay {
            // Block only the controlled synchronous authority callback. The
            // original deadline continues running while the request is owned.
            thread::sleep(until.saturating_duration_since(Instant::now()));
        }
        Ok(self
            .points
            .iter()
            .find(|p| p.point_id == id && self.denied.load(Ordering::Acquire) != id)
            .map(|p| {
                if self.renamed.load(Ordering::Acquire) == id {
                    let mut current = p.as_ref().clone();
                    current.point_key = "renamed".into();
                    PointSnapshot::Local(Arc::new(current))
                } else {
                    PointSnapshot::Local(Arc::clone(p))
                }
            }))
    }

    fn get_point_meta_by_path(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> NorthwardResult<Option<PointSnapshot>> {
        Err(NorthwardError::NotConnected)
    }

    fn list_point_meta(&self) -> NorthwardResult<PointList> {
        if self.lists.fetch_add(1, Ordering::AcqRel) == 0 {
            self.scope.lock().take();
        }
        Ok(PointList::Local(
            self.points
                .iter()
                .map(|p| PointSnapshot::Local(Arc::clone(p)))
                .collect(),
        ))
    }

    fn subscribe_scope_changes(&self) -> NorthwardResult<ScopeChanges> {
        if self.attempts.fetch_add(1, Ordering::AcqRel) == 0 {
            return Err(NorthwardError::NotConnected);
        }
        let (tx, receiver) = broadcast::channel(2);
        *self.scope.lock() = Some(tx);
        Ok(ScopeChanges::Local {
            app_id: 901,
            receiver,
        })
    }

    fn subscribe_point_changes(&self) -> NorthwardResult<PointChanges> {
        let (tx, receiver) = broadcast::channel(2);
        *self.topology.lock() = Some(tx);
        Ok(PointChanges::Local {
            receiver,
            original: self.budget.clone(),
            permits: Arc::new(|id| id == 1),
        })
    }
}

fn request(catalog: &Catalog, observer: Recorder, deadline: Instant) -> DeliveryRequest {
    let values = catalog
        .points
        .iter()
        .map(|meta| {
            PointSample::observed(
                meta.point_id,
                Arc::from(meta.point_key.as_ref()),
                NGValue::Int32(meta.point_id),
                Utc::now(),
            )
        })
        .collect();
    let data = Arc::new(NorthwardData::Telemetry(TelemetryData::new(
        1, "device", values,
    )));
    DeliveryRequest {
        delivery_id: Uuid::new_v4(),
        fencing: DeliveryFencing::initial(901),
        data: DeliveryPayload::from(data).with_observer(observer),
        deadline,
        max_payload_bytes: 262144,
    }
}

async fn deliver(
    catalog: &Catalog,
    handle: &OpcuaServerHandle,
    deny: i32,
    expire: bool,
) -> Result<(), Box<dyn Error>> {
    catalog.denied.store(deny, Ordering::Release);
    let observer = Recorder::new(&catalog.budget)?;
    let deadline = Instant::now()
        + if expire {
            Duration::from_millis(300)
        } else {
            Duration::from_secs(5)
        };
    if expire {
        *catalog.delay.lock() = Some((65, deadline + Duration::from_millis(20)));
    }
    let request = request(catalog, observer.clone(), deadline);
    let id = request.delivery_id;
    let ticket = handle.submit_delivery(request).await?;
    assert_eq!(ticket.delivery_id, id);
    let outcome = timeout(Duration::from_secs(6), ticket.wait()).await?;
    let receipt = observer.drain();
    let count = if expire || catalog.renamed.load(Ordering::Acquire) == 65 {
        64
    } else {
        match deny {
            1 | 64 => 0,
            65 | 128 => 64,
            129 => 128,
            0 => 129,
            _ => return Err("unknown revocation position".into()),
        }
    };
    match count {
        0 => assert!(matches!(outcome, Err(DeliveryError::PayloadRejected(_)))),
        129 => {
            let result = outcome.map_err(|e| format!("incomplete delivery {e:?}"))?;
            assert_eq!(result.delivery_id, id);
            assert_eq!(result.confirmation, DeliveryConfirmation::AppliedLocally);
        }
        _ => assert_eq!(outcome, Err(DeliveryError::OutcomeUnknown)),
    }
    assert_eq!(receipt.gap, count != 0 && count != 129);
    assert_eq!(receipt.frames.len(), count);
    for (i, frame) in receipt.frames.iter().enumerate() {
        let Output::AddressSpace { point_id, node, .. } =
            serde_json::from_slice::<Output<'_>>(frame)?
        else {
            return Err("wrong event type".into());
        };
        assert_eq!(point_id, i32::try_from(i + 1)?);
        assert_eq!(node, format!("channel/device/p{point_id}"));
    }
    if expire {
        assert!(catalog.delay.lock().is_none());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn required_streams_and_partial_batches_obey_the_same_listener_generation(
) -> Result<(), Box<dyn Error>> {
    exercise(Termination::AbortedMonitor).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_after_a_committed_prefix_marks_the_observation_gap(
) -> Result<(), Box<dyn Error>> {
    exercise(Termination::InterruptedDelivery).await
}

#[derive(Clone, Copy)]
enum Termination {
    AbortedMonitor,
    InterruptedDelivery,
}

enum Loss {
    ScopeStream,
    PointStream,
    Listener,
    Monitor,
}

async fn exercise(termination: Termination) -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    let budget = ByteBudget::try_new(256 * 1024 * 1024)?;
    let initial = budget.used_bytes();
    let bind = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let config = OpcuaServerPluginConfig {
        bind_addr: bind.to_string(),
        advertised_endpoints: vec![format!("opc.tcp://{bind}/")],
        allow_no_security_endpoint: true,
        update_queue_capacity: 4,
        ..Default::default()
    };
    let points = (1..=129)
        .map(|point_id| {
            Arc::new(PointMeta {
                point_id,
                channel_id: 1,
                channel_name: "channel".into(),
                device_id: 1,
                device_name: "device".into(),
                point_name: "point".into(),
                point_key: format!("p{point_id}").as_str().into(),
                data_type: DataType::Int32,
                point_type: DataPointType::Telemetry,
                access_mode: AccessMode::Read,
                unit: None,
                min_value: None,
                max_value: None,
                transform: Default::default(),
                description: None,
            })
        })
        .collect();
    let catalog = Arc::new(Catalog {
        budget: budget.clone(),
        points,
        attempts: AtomicUsize::new(0),
        lists: AtomicUsize::new(0),
        denied: AtomicI32::new(0),
        renamed: AtomicI32::new(0),
        scope: Mutex::new(None),
        topology: Mutex::new(None),
        delay: Mutex::new(None),
        interrupt: Mutex::new(None),
    });
    let (events, _rx) = mpsc::channel(8);
    let retry = RetryPolicy {
        max_attempts: Some(5),
        initial_interval_ms: 150,
        max_interval_ms: 150,
        randomization_factor: 0.0,
        ..Default::default()
    };
    let connector = ListenerControl::new(NorthwardInitContext {
        installation_root: InstallationRoot::new(root.path(), &budget)?,
        allocation_budget: budget.clone(),
        extension_store: Arc::new(StubRuntime),
        app_id: 901,
        app_name: "session-test".into(),
        config: Arc::new(config),
        events_tx: NorthwardEventSender::from(events),
        runtime: Arc::clone(&catalog) as Arc<dyn NorthwardRuntimeApi>,
        retry_policy: retry,
        observer_factory: Arc::new(NoopObserverFactory),
    })
    .await?;
    let listener = connector.active.subscribe();
    let publication = connector.inner.publisher.subscribe();
    let lifecycle = &connector.inner.monitor_lifecycle;
    let cancellation = lifecycle.token.clone();
    let monitor = match &*lifecycle.completion.lock().await {
        MonitorCompletion::Running(task) => task.abort_handle(),
        MonitorCompletion::Finished(_) => return Err("monitor already gone".into()),
    };
    let (supervisor, mut states) = SupervisorLoop::new_noop(
        connector,
        SupervisorParams {
            retry_policy: retry,
            ..Default::default()
        },
        None,
    );
    let supervisor = Arc::new(supervisor);
    let owner = Arc::clone(&supervisor).start();
    let outcome = async {
        let mut previous = None;
        let mut retired = None;
        let losses = [Loss::ScopeStream, Loss::PointStream, Loss::Listener, Loss::Monitor];
        for (attempt, loss) in (3..).zip(losses) {
            let connected = timeout(
                Duration::from_secs(12),
                states.wait_for(|s| s.phase.is_connected() || s.phase == Phase::Failed),
            )
            .await??;
            if (connected.phase, connected.attempt) != (Phase::Connected, attempt) {
                return Err(format!(
                    "expected connected attempt {attempt}, got {connected:?}, subscriptions={}, scans={}",
                    catalog.attempts.load(Ordering::Acquire),
                    catalog.lists.load(Ordering::Acquire)
                ).into());
            }
            drop(connected);
            let live = publication
                .borrow()
                .as_ref()
                .ok_or("no publication")?
                .incarnation;
            assert_ne!(previous, Some(live));
            previous = Some(live);
            let handle = supervisor.load_handle().ok_or("missing live handle")?;
            if let Some(old) = retired.take() {
                assert!(!Arc::ptr_eq(&handle, &old));
                let stale = request(
                    &catalog,
                    Recorder::new(&budget)?,
                    Instant::now() + Duration::from_secs(1),
                );
                assert!(old.submit_delivery(stale).await.is_err());
                deliver(&catalog, &handle, 0, false).await?;
            }
            if matches!(loss, Loss::ScopeStream) {
                assert_eq!(catalog.attempts.load(Ordering::Acquire), 3);
                assert_eq!(catalog.lists.load(Ordering::Acquire), 2);
                for deny in [0, 1, 64, 65, 128, 129, 0] {
                    deliver(&catalog, &handle, deny, false).await?;
                }
                // The old point key at the next chunk boundary cannot be
                // applied to a renamed node. Restore with a new delivery.
                for (renamed,key) in [(65, "renamed"),(0,"p65")] {
                    catalog.renamed.store(renamed,Ordering::Release);
                    deliver(&catalog, &handle, 0, false).await?;
                    let view=handle.node_cache.bindings(live).ok_or("lost attempt")?;
                    assert_eq!(view.point(65).ok_or("missing node")?.meta.point_key.as_ref(),key);
                }
                deliver(&catalog, &handle, 0, true).await?;
                catalog.scope.lock().take();
            } else if matches!(loss, Loss::PointStream) {
                deliver(&catalog, &handle, 0, false).await?;
                catalog.topology.lock().take();
            } else if matches!(loss, Loss::Listener) {
                let (bound, stop) = listener.borrow().clone().ok_or("no listener")?;
                assert_eq!(bound, attempt);
                assert!(!stop.is_cancelled() && !monitor.is_finished());
                deliver(&catalog, &handle, 0, false).await?;
                stop.cancel();
                let state = timeout(
                    Duration::from_secs(3),
                    states.wait_for(|s| s.last_failure.is_some()),
                )
                .await??;
                let failure = state.last_failure.as_ref().ok_or("missing listener failure")?;
                assert_eq!((state.phase, state.attempt), (Phase::Reconnecting, bound));
                assert_eq!(failure.phase, FailurePhase::Run);
                assert_eq!(failure.kind, FailureKind::Retryable);
                assert!(failure.summary.contains("OPC UA listener exited"));
                assert!(!cancellation.is_cancelled() && !monitor.is_finished());
                drop(TcpListener::bind(bind)?);
                retired = Some(Arc::clone(&handle));
            } else if matches!(termination, Termination::AbortedMonitor) {
                monitor.abort();
            } else {
                *catalog.interrupt.lock() = Some(cancellation.clone());
                let recorder = Recorder::new(&budget)?;
                let request = request(&catalog, recorder.clone(), Instant::now() + Duration::from_secs(3));
                let ticket = handle.submit_delivery(request).await?;
                let receipt = timeout(Duration::from_secs(5), ticket.wait()).await?;
                let observed = recorder.drain();
                if receipt != Err(DeliveryError::OutcomeUnknown)
                    || observed.frames.len() != 64 || !observed.gap {
                    return Err("incomplete prefix was not reported as a gap".into());
                }
            }
            drop(
                timeout(
                    Duration::from_secs(3),
                    states.wait_for(|s| !s.phase.is_connected()),
                )
                .await??,
            );
            assert!(publication.borrow().is_none());
            assert!(supervisor.load_handle().is_none());
            let request = request(
                &catalog,
                Recorder::new(&budget)?,
                Instant::now() + Duration::from_secs(1),
            );
            assert!(handle.submit_delivery(request).await.is_err());
        }
        Ok::<(), Box<dyn Error>>(())
    }
    .await;
    let joined = owner.stop().await;
    outcome?;
    match termination {
        Termination::AbortedMonitor => {
            let failure = joined.expect_err("aborted monitor was not reported");
            assert!(
                failure.reason.contains("certificate monitor task failed"),
                "{failure}"
            );
            assert_eq!(
                owner
                    .stop()
                    .await
                    .expect_err("lost shutdown failure")
                    .reason,
                failure.reason
            );
        }
        Termination::InterruptedDelivery => {
            joined?;
            owner.stop().await?;
        }
    }
    assert!(monitor.is_finished());
    drop(monitor);
    drop((states, supervisor, publication, catalog));
    let _rebound = TcpListener::bind(bind)?;
    assert_eq!(budget.used_bytes(), initial);
    Ok(())
}
