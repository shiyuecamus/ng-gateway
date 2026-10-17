use super::{DriverCall, RuntimeAwareDriver};
use crate::{
    control::{
        ControlBindingRequest, ControlContext, ControlIdentity, ControlOutcome, ControlProgress,
        ControlSendPhase, ControlTarget,
    },
    control_binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
    southward::{
        types::Status, CollectItem, Driver, RuntimeAction, RuntimeDevice, RuntimeParameter,
        RuntimePoint,
    },
    supervision::state::{ConnectionState, Phase},
    value::NGValue,
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    runtime::{Builder, Handle},
    sync::{mpsc, oneshot, watch, Semaphore},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

struct ControlledDriver {
    events: mpsc::UnboundedSender<&'static str>,
    release: Arc<Semaphore>,
    stopped: Arc<AtomicBool>,
    stop_release: Option<Arc<Semaphore>>,
    fail_stop: bool,
    completion_release: Option<Arc<Semaphore>>,
}

#[async_trait::async_trait]
impl Driver for ControlledDriver {
    async fn invoke_capability(
        &self,
        capability_id: &str,
        request: bytes::Bytes,
        context: crate::southward::capability::Context,
    ) -> DriverResult<crate::southward::capability::Reply> {
        if capability_id != "fixture:identity:boot"
            || serde_json::from_slice::<()>(&request).is_err()
        {
            return Err(DriverError::CapabilityNotSupported {
                capability_id: capability_id.to_owned(),
            });
        }
        let runtime = Handle::try_current()
            .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
        if runtime.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
            return Err(DriverError::InvalidStateError(
                "capability ran outside the native driver runtime".into(),
            ));
        }
        context.respond(&serde_json::json!({"channel": 1}))
    }

    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        _: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        Ok(ControlBinding {
            authority_id,
            footprints: vec![ControlFootprint::Object {
                space: "fixture".into(),
                key: "fixture".into(),
            }],
            requires_termination: false,
            requires_release: false,
        })
    }
    async fn start(&self) -> DriverResult<()> {
        Ok(())
    }
    async fn stop(&self) -> DriverResult<()> {
        if let Some(release) = &self.stop_release {
            self.events
                .send("stopping")
                .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
            release
                .acquire()
                .await
                .map_err(|error| DriverError::ExecutionError(error.to_string()))?
                .forget();
        }
        self.stopped.store(true, Ordering::Release);
        if self.fail_stop {
            return Err(DriverError::ShutdownIncomplete {
                reason: "fixture native cleanup unknown".into(),
            });
        }
        Ok(())
    }
    async fn collect_data(
        &self,
        _: &[CollectItem],
        context: crate::collection::CollectionContext,
    ) -> DriverResult<crate::collection::CollectionOutcome> {
        let data = context
            .run(async {
                self.events
                    .send("collect")
                    .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
                self.release
                    .acquire()
                    .await
                    .map_err(|error| DriverError::ExecutionError(error.to_string()))?
                    .forget();
                Ok(Vec::new())
            })
            .await?;
        crate::collection::CollectionOutcome::from_data(&context, data)
    }
    async fn execute_action(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimeAction>,
        _: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        context.before_send(ControlSendPhase::Action).await?;
        self.events
            .send("execute")
            .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
        if let Some(release) = &self.completion_release {
            context.cancellation().cancelled().await;
            self.events
                .send("control_cancelled")
                .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
            release
                .acquire()
                .await
                .map_err(|error| DriverError::ExecutionError(error.to_string()))?
                .forget();
            return Ok(ControlOutcome::Indeterminate {
                reason: "fixture sending stopped with partial confirmation".into(),
                evidence: Some(serde_json::json!({"acceptedRequests":1})),
            });
        }
        Ok(ControlOutcome::ServiceAccepted { response: None })
    }
    async fn write_point(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimePoint>,
        _: &NGValue,
        _: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        Err(DriverError::ExecutionError("not part of this test".into()))
    }
    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>> {
        watch::channel(Arc::new(ConnectionState::now(Phase::Connected, 1))).1
    }
}

#[test]
fn read_only_capability_uses_native_runtime_before_driver_start(
) -> Result<(), Box<dyn std::error::Error>> {
    let native = Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let host = Builder::new_current_thread().enable_all().build()?;
    let (events, received) = mpsc::unbounded_channel();
    let driver = RuntimeAwareDriver::new(
        Box::new(ControlledDriver {
            events,
            release: Arc::new(Semaphore::new(0)),
            stopped: Arc::new(AtomicBool::new(false)),
            stop_release: None,
            fail_stop: false,
            completion_release: None,
        }),
        1,
        4,
        Some(native.handle().clone()),
    );
    host.block_on(async {
        struct Reservation;
        impl crate::southward::capability::ResponseReservation for Reservation {
            fn response_limit(&self) -> usize {
                1024
            }
        }
        let context = crate::southward::capability::Context::new(
            Instant::now() + Duration::from_secs(3),
            CancellationToken::new(),
            Arc::new(Reservation),
        );
        let response = driver
            .invoke_capability(
                "fixture:identity:boot",
                bytes::Bytes::from_static(b"null"),
                context,
            )
            .await?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&response.body)
                .map_err(|error| DriverError::ExecutionError(error.to_string()))?,
            serde_json::json!({"channel": 1})
        );
        driver.stop().await
    })?;
    drop(received);
    Ok(())
}

#[derive(Debug)]
struct Target;
impl RuntimeDevice for Target {
    fn id(&self) -> i32 {
        1
    }
    fn device_name(&self) -> &str {
        "fixture"
    }
    fn device_type(&self) -> &str {
        "test"
    }
    fn channel_id(&self) -> i32 {
        1
    }
    fn status(&self) -> Status {
        Status::Enabled
    }
}
impl RuntimeAction for Target {
    fn id(&self) -> i32 {
        1
    }
    fn name(&self) -> &str {
        "fixture"
    }
    fn device_id(&self) -> i32 {
        1
    }
    fn command(&self) -> &str {
        "fixture"
    }
    fn input_parameters(&self) -> &[Arc<dyn RuntimeParameter>] {
        &[]
    }
}

struct JournalProbe(AtomicUsize);

#[tokio::test]
async fn stop_before_start_keeps_native_driver_cleanup_owned(
) -> Result<(), Box<dyn std::error::Error>> {
    let (events, mut received) = mpsc::unbounded_channel();
    let stopped = Arc::new(AtomicBool::new(false));
    let release = Arc::new(Semaphore::new(0));
    let driver = Arc::new(RuntimeAwareDriver::new(
        Box::new(ControlledDriver {
            events,
            release: Arc::new(Semaphore::new(0)),
            stopped: Arc::clone(&stopped),
            stop_release: Some(Arc::clone(&release)),
            fail_stop: false,
            completion_release: None,
        }),
        1,
        4,
        Some(Handle::current()),
    ));
    let first = tokio::spawn({
        let driver = Arc::clone(&driver);
        async move { driver.stop().await }
    });
    assert_eq!(received.recv().await, Some("stopping"));
    first.abort();
    assert!(matches!(first.await, Err(error) if error.is_cancelled()));
    assert!(timeout(Duration::from_millis(5), driver.stop())
        .await
        .is_err());
    release.add_permits(1);
    driver.stop().await?;
    driver.stop().await?;
    assert!(stopped.load(Ordering::Acquire));
    assert!(received.try_recv().is_err());
    Ok(())
}

#[test]
fn control_admission_uses_plugin_timers_when_the_host_has_none(
) -> Result<(), Box<dyn std::error::Error>> {
    let native = Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let host = Builder::new_current_thread().build()?;
    let (events, received) = mpsc::unbounded_channel();
    let stopped = Arc::new(AtomicBool::new(false));
    let driver = RuntimeAwareDriver::new(
        Box::new(ControlledDriver {
            events,
            release: Arc::new(Semaphore::new(0)),
            stopped: Arc::clone(&stopped),
            stop_release: None,
            fail_stop: false,
            completion_release: None,
        }),
        1,
        4,
        Some(native.handle().clone()),
    );
    host.block_on(async {
        driver.start().await?;
        let outcome = driver
            .execute_action(
                Arc::new(Target),
                Arc::new(Target),
                Vec::new(),
                context(
                    Duration::from_secs(1),
                    Arc::new(JournalProbe(AtomicUsize::new(0))),
                ),
            )
            .await?;
        assert!(matches!(outcome, ControlOutcome::ServiceAccepted { .. }));
        driver.stop().await
    })?;
    assert!(stopped.load(Ordering::Acquire));
    drop(received);
    Ok(())
}
#[async_trait::async_trait]
impl ControlProgress for JournalProbe {
    async fn validate_completion_evidence(&self, _: serde_json::Value) -> DriverResult<()> {
        Err(DriverError::ValidationError(
            "unexpected audit-budget preflight".into(),
        ))
    }
    async fn record_dispatch(&self, _: ControlSendPhase) -> DriverResult<()> {
        self.0.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
    async fn record_selected(&self, _: serde_json::Value) -> DriverResult<()> {
        Err(DriverError::ExecutionError("unexpected selection".into()))
    }
    async fn record_awaiting_termination(&self, _: serde_json::Value) -> DriverResult<()> {
        Err(DriverError::ExecutionError(
            "unexpected enhanced command".into(),
        ))
    }
    async fn record_termination(
        &self,
        _: crate::control::ProtocolCompletion,
        _: serde_json::Value,
    ) -> DriverResult<()> {
        Err(DriverError::ExecutionError("unexpected termination".into()))
    }
    async fn record_release_pending(&self, _: ControlOutcome) -> DriverResult<()> {
        Err(DriverError::ExecutionError(
            "unexpected retained selection".into(),
        ))
    }
    async fn record_selection_released(&self, _: serde_json::Value) -> DriverResult<()> {
        Err(DriverError::ExecutionError(
            "unexpected selection release".into(),
        ))
    }

    async fn record_selection_cancelled(&self, evidence: serde_json::Value) -> DriverResult<()> {
        drop(evidence);
        Err(DriverError::ExecutionError(
            "unexpected selection cancellation".into(),
        ))
    }
}

fn context(duration: Duration, journal: Arc<JournalProbe>) -> ControlContext {
    ControlContext::new(
        ControlIdentity {
            operation_id: uuid::Uuid::new_v4(),
            principal: Arc::from("test"),
            scope: Arc::from("test"),
            idempotency_key: Arc::from("test"),
        },
        ControlTarget {
            channel_id: 1,
            device_id: 1,
            binding: ControlBinding {
                authority_id: uuid::Uuid::new_v4().try_into().expect("fixture authority"),
                footprints: vec![ControlFootprint::Object {
                    space: "fixture".into(),
                    key: "fixture".into(),
                }],
                requires_termination: false,
                requires_release: false,
            },
            authority_binding_revision: 1,
            configuration_revision: 1,
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            },
        },
        Instant::now() + duration,
        tokio_util::sync::CancellationToken::new(),
        journal,
    )
}

#[tokio::test]
async fn bounded_actor_rejects_expired_queued_controls_before_dispatch(
) -> Result<(), Box<dyn std::error::Error>> {
    let (events, mut received) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let stopped = Arc::new(AtomicBool::new(false));
    let driver = RuntimeAwareDriver::new(
        Box::new(ControlledDriver {
            events,
            release: Arc::clone(&release),
            stopped,
            stop_release: None,
            fail_stop: false,
            completion_release: None,
        }),
        1,
        1,
        Some(Handle::current()),
    );
    driver.start().await?;
    let (reply, collect_result) = oneshot::channel();
    driver
        .tx
        .send(DriverCall::Collect {
            items: Arc::from([]),
            context: collection_context()?,
            reply,
        })
        .await?;
    assert_eq!(received.recv().await, Some("collect"));
    let journal = Arc::new(JournalProbe(AtomicUsize::new(0)));
    let expired = context(Duration::from_millis(10), Arc::clone(&journal));
    let (reply, result) = oneshot::channel();
    driver
        .tx
        .send(DriverCall::Execute {
            device: Arc::new(Target),
            action: Arc::new(Target),
            parameters: Vec::new(),
            context: expired,
            reply,
        })
        .await?;
    let (reply, _) = oneshot::channel();
    assert!(matches!(
        driver.tx.try_send(DriverCall::Collect {
            items: Arc::from([]),
            context: collection_context()?,
            reply
        }),
        Err(mpsc::error::TrySendError::Full(_))
    ));
    let admission = context(Duration::from_millis(10), Arc::clone(&journal));
    assert!(matches!(
        driver
            .execute_action(Arc::new(Target), Arc::new(Target), Vec::new(), admission)
            .await,
        Err(DriverError::Timeout(_))
    ));
    release.add_permits(1);
    collect_result.await??;
    assert!(matches!(result.await?, Err(DriverError::Timeout(_))));
    assert_eq!(journal.0.load(Ordering::Acquire), 0);
    assert!(timeout(Duration::from_millis(5), received.recv())
        .await
        .is_err());
    driver.stop().await?;
    Ok(())
}

#[tokio::test]
async fn cancelled_queued_controls_never_reach_the_driver_or_journal(
) -> Result<(), Box<dyn std::error::Error>> {
    let (events, mut received) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let driver = RuntimeAwareDriver::new(
        Box::new(ControlledDriver {
            events,
            release: Arc::clone(&release),
            stopped: Arc::new(AtomicBool::new(false)),
            stop_release: None,
            fail_stop: false,
            completion_release: None,
        }),
        1,
        1,
        Some(Handle::current()),
    );
    driver.start().await?;
    let (reply, collect_result) = oneshot::channel();
    driver
        .tx
        .send(DriverCall::Collect {
            items: Arc::from([]),
            context: collection_context()?,
            reply,
        })
        .await?;
    assert_eq!(received.recv().await, Some("collect"));
    let journal = Arc::new(JournalProbe(AtomicUsize::new(0)));
    let control = context(Duration::from_secs(1), Arc::clone(&journal));
    let cancel = control.cancellation().clone();
    let (reply, result) = oneshot::channel();
    driver
        .tx
        .send(DriverCall::Execute {
            device: Arc::new(Target),
            action: Arc::new(Target),
            parameters: Vec::new(),
            context: control,
            reply,
        })
        .await?;
    cancel.cancel();
    release.add_permits(1);
    collect_result.await??;
    assert!(matches!(
        result.await?,
        Err(DriverError::InvalidStateError(_))
    ));
    assert_eq!(journal.0.load(Ordering::Acquire), 0);
    driver.stop().await?;
    Ok(())
}

#[tokio::test]
async fn cancelled_driver_stop_keeps_the_worker_and_waits_for_cleanup(
) -> Result<(), Box<dyn std::error::Error>> {
    let (events, mut received) = mpsc::unbounded_channel();
    let stopped = Arc::new(AtomicBool::new(false));
    let release = Arc::new(Semaphore::new(0));
    let driver = Arc::new(RuntimeAwareDriver::new(
        Box::new(ControlledDriver {
            events,
            release: Arc::new(Semaphore::new(0)),
            stopped: Arc::clone(&stopped),
            stop_release: Some(Arc::clone(&release)),
            fail_stop: false,
            completion_release: None,
        }),
        1,
        4,
        Some(Handle::current()),
    ));
    driver.start().await?;
    let clone = Arc::clone(&driver);
    let waiter = tokio::spawn(async move { clone.stop().await });
    assert_eq!(
        timeout(Duration::from_secs(1), received.recv()).await?,
        Some("stopping")
    );
    waiter.abort();
    assert!(matches!(waiter.await, Err(error) if error.is_cancelled()));
    assert!(timeout(Duration::from_millis(20), driver.stop())
        .await
        .is_err());
    assert!(!stopped.load(Ordering::Acquire));
    release.add_permits(1);
    timeout(Duration::from_secs(1), driver.stop()).await??;
    assert!(stopped.load(Ordering::Acquire));
    assert!(matches!(
        driver.start().await,
        Err(DriverError::Unreachable(_))
    ));
    Ok(())
}

#[tokio::test]
async fn driver_cleanup_error_cannot_turn_into_a_noop_success(
) -> Result<(), Box<dyn std::error::Error>> {
    let (events, received) = mpsc::unbounded_channel();
    let driver = RuntimeAwareDriver::new(
        Box::new(ControlledDriver {
            events,
            release: Arc::new(Semaphore::new(0)),
            stopped: Arc::new(AtomicBool::new(false)),
            stop_release: None,
            fail_stop: true,
            completion_release: None,
        }),
        1,
        4,
        Some(Handle::current()),
    );
    driver.start().await?;
    for _ in 0..2 {
        assert!(matches!(
            driver.stop().await,
            Err(DriverError::ShutdownIncomplete { .. })
        ));
    }
    drop(received);
    Ok(())
}

#[tokio::test]
async fn expired_send_budget_and_stop_preserve_owned_completion_evidence(
) -> Result<(), Box<dyn std::error::Error>> {
    let (events, mut received) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let stopped = Arc::new(AtomicBool::new(false));
    let driver = Arc::new(RuntimeAwareDriver::new(
        Box::new(ControlledDriver {
            events,
            release: Arc::new(Semaphore::new(0)),
            stopped: Arc::clone(&stopped),
            stop_release: None,
            fail_stop: false,
            completion_release: Some(Arc::clone(&release)),
        }),
        1,
        1,
        Some(Handle::current()),
    ));
    driver.start().await?;
    let context = context(
        Duration::from_millis(100),
        Arc::new(JournalProbe(AtomicUsize::new(0))),
    );
    let deadline = context.deadline();
    let target = Arc::clone(&driver);
    let mut operation = tokio::spawn(async move {
        target
            .execute_action(Arc::new(Target), Arc::new(Target), Vec::new(), context)
            .await
    });
    assert_eq!(received.recv().await, Some("execute"));
    tokio::time::sleep_until(deadline.into()).await;
    assert!(
        timeout(Duration::from_millis(20), &mut operation)
            .await
            .is_err(),
        "sending deadline cannot discard the result receiver"
    );
    let target = Arc::clone(&driver);
    let mut stopping = tokio::spawn(async move { target.stop().await });
    assert_eq!(received.recv().await, Some("control_cancelled"));
    assert!(timeout(Duration::from_millis(20), &mut stopping)
        .await
        .is_err());
    assert!(!stopped.load(Ordering::Acquire));
    release.add_permits(1);
    let outcome = operation.await??;
    assert!(
        matches!(outcome, ControlOutcome::Indeterminate { evidence:Some(evidence), .. } if evidence["acceptedRequests"] == 1)
    );
    stopping.await??;
    assert!(stopped.load(Ordering::Acquire));
    Ok(())
}

fn collection_context() -> DriverResult<crate::collection::CollectionContext> {
    crate::collection::CollectionContext::new(
        crate::collection::CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            },
            attempt: 1,
        },
        Arc::from([]),
        Instant::now() + Duration::from_secs(10),
        tokio_util::sync::CancellationToken::new(),
        Arc::new(crate::ingress::PendingIngressBudget::new(16 * 1024 * 1024)),
    )
}

#[tokio::test]
async fn queued_poll_expiration_never_invokes_the_native_collector(
) -> Result<(), Box<dyn std::error::Error>> {
    let (events, mut received) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let driver = RuntimeAwareDriver::new(
        Box::new(ControlledDriver {
            events,
            release: Arc::clone(&release),
            stopped: Arc::new(AtomicBool::new(false)),
            stop_release: None,
            fail_stop: false,
            completion_release: None,
        }),
        1,
        1,
        Some(Handle::current()),
    );
    driver.start().await?;
    let (reply, first) = oneshot::channel();
    driver
        .tx
        .send(DriverCall::Collect {
            items: Arc::from([]),
            context: collection_context()?,
            reply,
        })
        .await?;
    assert_eq!(received.recv().await, Some("collect"));
    let waiting = collection_context()?.with_deadline(Instant::now() + Duration::from_millis(10));
    assert!(matches!(
        driver.collect_data(&[], waiting).await,
        Err(DriverError::Timeout(_))
    ));
    release.add_permits(1);
    first.await??;
    assert!(timeout(Duration::from_millis(10), received.recv())
        .await
        .is_err());
    driver.stop().await?;
    Ok(())
}
