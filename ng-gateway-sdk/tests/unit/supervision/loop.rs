use super::{SupervisorLoop, SupervisorParams};
use crate::{
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    northward::NorthwardData,
    supervision::{
        protocol::{Connector, RunOutcome, Session, SessionContext},
        state::{FailureKind, FailurePhase, Phase},
    },
};
use ng_gateway_models::generation::{ConfigEpoch, SessionEpoch};
use std::{
    error::Error as StdError,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{watch::error::RecvError, Semaphore},
    time::timeout,
};

struct Fixture {
    started: Semaphore,
    cancelled: Semaphore,
    release: Semaphore,
    attempts: AtomicUsize,
    fail_close: bool,
    reconnect: bool,
    fail_init: AtomicBool,
    shutdown_calls: AtomicUsize,
    connector_shutdown_calls: AtomicUsize,
    connector_shutdown_block: AtomicBool,
    connector_shutdown_started: Semaphore,
    connector_shutdown_release: Semaphore,
}

impl Fixture {
    fn new(fail_close: bool, reconnect: bool) -> Arc<Self> {
        Arc::new(Self {
            started: Semaphore::new(0),
            cancelled: Semaphore::new(0),
            release: Semaphore::new(0),
            attempts: AtomicUsize::new(0),
            fail_close,
            reconnect,
            fail_init: AtomicBool::new(false),
            shutdown_calls: AtomicUsize::new(0),
            connector_shutdown_calls: AtomicUsize::new(0),
            connector_shutdown_block: AtomicBool::new(false),
            connector_shutdown_started: Semaphore::new(0),
            connector_shutdown_release: Semaphore::new(0),
        })
    }
}

struct FixtureConnector(Arc<Fixture>);
struct FixtureSession(Arc<Fixture>);

#[tokio::test]
async fn invalid_retry_policy_fails_before_any_native_connect_and_joins_connector_cleanup(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(false, false);
    let mut params = SupervisorParams::default();
    params.retry_policy.multiplier = f64::NAN;
    let (supervisor, mut state) =
        SupervisorLoop::new_noop(FixtureConnector(Arc::clone(&fixture)), params, None);
    let handle = Arc::new(supervisor).start();
    timeout(Duration::from_secs(1), async {
        while state.borrow().phase != Phase::Failed {
            state.changed().await?;
        }
        Ok::<_, RecvError>(())
    })
    .await??;
    {
        let current = state.borrow();
        assert_eq!(current.attempt, 0);
        let failure = current
            .last_failure
            .as_ref()
            .ok_or("missing invalid-policy failure")?;
        assert_eq!(failure.phase, FailurePhase::Connect);
        assert_eq!(failure.kind, FailureKind::Fatal);
        assert_eq!(failure.code.as_deref(), Some("invalid_retry_policy"));
    }
    handle.stop().await?;
    assert_eq!(fixture.attempts.load(Ordering::Acquire), 0);
    assert_eq!(fixture.shutdown_calls.load(Ordering::Acquire), 0);
    assert_eq!(fixture.connector_shutdown_calls.load(Ordering::Acquire), 1);
    Ok(())
}

#[tokio::test]
async fn stopped_state_is_retained_after_all_subscribers_leave() -> Result<(), Box<dyn StdError>> {
    for failed in [false, true] {
        let fixture = Fixture::new(failed, false);
        let (supervisor, state) = SupervisorLoop::new_noop(
            FixtureConnector(Arc::clone(&fixture)),
            SupervisorParams::default(),
            None,
        );
        let supervisor = Arc::new(supervisor);
        let handle = Arc::clone(&supervisor).start();
        fixture.started.acquire().await?.forget();
        assert_eq!(state.borrow().phase, Phase::Connected);
        drop(state);
        fixture.release.add_permits(1);
        let result = handle.stop().await;
        assert_eq!(result.is_err(), failed);
        let final_state = supervisor.subscribe_state();
        assert_eq!(
            final_state.borrow().phase,
            if failed {
                Phase::Failed
            } else {
                Phase::Disconnected
            }
        );
    }
    Ok(())
}

#[tokio::test]
async fn first_subscriber_observes_connection_established_before_it_subscribed(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(false, false);
    let (supervisor, state) = SupervisorLoop::new_noop(
        FixtureConnector(Arc::clone(&fixture)),
        SupervisorParams::default(),
        None,
    );
    drop(state);
    let supervisor = Arc::new(supervisor);
    let handle = Arc::clone(&supervisor).start();
    fixture.started.acquire().await?.forget();
    let current = supervisor.subscribe_state();
    let phase = current.borrow().phase;
    fixture.release.add_permits(1);
    handle.stop().await?;
    assert_eq!(phase, Phase::Connected);
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("native close not confirmed")]
struct CloseFailure;

#[async_trait::async_trait]
impl Connector for FixtureConnector {
    type InitContext = Arc<Fixture>;
    type Handle = Fixture;
    type Session = FixtureSession;

    async fn new(ctx: Self::InitContext) -> Result<Self, CloseFailure> {
        Ok(Self(ctx))
    }

    async fn connect(&self, _: SessionContext) -> Result<Self::Session, CloseFailure> {
        self.0.attempts.fetch_add(1, Ordering::AcqRel);
        Ok(FixtureSession(Arc::clone(&self.0)))
    }

    async fn shutdown(&self) -> Result<(), CloseFailure> {
        self.0
            .connector_shutdown_calls
            .fetch_add(1, Ordering::AcqRel);
        if self.0.connector_shutdown_block.load(Ordering::Acquire) {
            self.0.connector_shutdown_started.add_permits(1);
            self.0
                .connector_shutdown_release
                .acquire()
                .await
                .map_err(|_| CloseFailure)?
                .forget();
        }
        Ok(())
    }

    fn classify_error(&self, _: FailurePhase, _: &CloseFailure) -> FailureKind {
        FailureKind::ShutdownIncomplete
    }
}

#[async_trait::async_trait]
impl Session for FixtureSession {
    type Handle = Fixture;
    type Error = CloseFailure;

    fn handle(&self) -> &Arc<Fixture> {
        &self.0
    }

    async fn init(&mut self, _: &SessionContext) -> Result<(), CloseFailure> {
        if self.0.fail_init.load(Ordering::Acquire) {
            Err(CloseFailure)
        } else {
            Ok(())
        }
    }

    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, CloseFailure> {
        self.0.started.add_permits(1);
        if self.0.reconnect {
            assert!(ctx.reconnect.try_request_reconnect("fixture reconnect"));
        }
        ctx.cancel.cancelled().await;
        Ok(RunOutcome::Disconnected)
    }

    async fn shutdown(&mut self) -> Result<(), CloseFailure> {
        self.0.shutdown_calls.fetch_add(1, Ordering::AcqRel);
        self.0.cancelled.add_permits(1);
        self.0
            .release
            .acquire()
            .await
            .map_err(|_| CloseFailure)?
            .forget();
        if self.0.fail_close {
            Err(CloseFailure)
        } else {
            Ok(())
        }
    }
}

#[tokio::test]
async fn cancelled_stop_caller_preserves_the_owner() -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(false, false);
    let (supervisor, _) = SupervisorLoop::new_noop(
        FixtureConnector(Arc::clone(&fixture)),
        SupervisorParams::default(),
        None,
    );
    let handle = Arc::new(supervisor).start();
    fixture.started.acquire().await?.forget();
    let clone = handle.clone();
    let waiter = tokio::spawn(async move { clone.stop().await });
    fixture.cancelled.acquire().await?.forget();
    waiter.abort();
    assert!(matches!(waiter.await, Err(error) if error.is_cancelled()));
    assert!(timeout(Duration::from_millis(20), handle.stop())
        .await
        .is_err());
    fixture.release.add_permits(1);
    timeout(Duration::from_secs(1), handle.stop()).await??;
    assert_eq!(fixture.attempts.load(Ordering::Acquire), 1);
    Ok(())
}

#[tokio::test]
async fn shutdown_timeout_retains_task_and_blocks_early_success() -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(false, false);
    let (supervisor, _) = SupervisorLoop::new_noop(
        FixtureConnector(Arc::clone(&fixture)),
        SupervisorParams {
            shutdown_timeout: Duration::from_millis(20),
            ..SupervisorParams::default()
        },
        None,
    );
    let handle = Arc::new(supervisor).start();
    fixture.started.acquire().await?.forget();
    assert!(handle.stop().await.is_err());
    assert_eq!(fixture.attempts.load(Ordering::Acquire), 1);
    fixture.release.add_permits(1);
    timeout(Duration::from_secs(1), handle.stop()).await??;
    handle.stop().await?;
    Ok(())
}

#[tokio::test]
async fn connector_shutdown_is_joined_after_session_and_retained_after_waiter_cancellation(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(false, false);
    fixture
        .connector_shutdown_block
        .store(true, Ordering::Release);
    let (supervisor, _) = SupervisorLoop::new_noop(
        FixtureConnector(Arc::clone(&fixture)),
        SupervisorParams::default(),
        None,
    );
    let handle = Arc::new(supervisor).start();
    fixture.started.acquire().await?.forget();
    fixture.release.add_permits(1);
    let waiter_handle = handle.clone();
    let waiter = tokio::spawn(async move { waiter_handle.stop().await });
    timeout(
        Duration::from_secs(1),
        fixture.connector_shutdown_started.acquire(),
    )
    .await??
    .forget();
    assert_eq!(fixture.shutdown_calls.load(Ordering::Acquire), 1);
    waiter.abort();
    assert!(matches!(waiter.await, Err(error) if error.is_cancelled()));
    assert!(timeout(Duration::from_millis(20), handle.stop())
        .await
        .is_err());
    fixture.connector_shutdown_release.add_permits(1);
    timeout(Duration::from_secs(1), handle.stop()).await??;
    assert_eq!(fixture.connector_shutdown_calls.load(Ordering::Acquire), 1);
    Ok(())
}

#[tokio::test]
async fn failed_close_is_sticky_and_never_reconnects() -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(true, true);
    let (supervisor, mut state) = SupervisorLoop::new_noop(
        FixtureConnector(Arc::clone(&fixture)),
        SupervisorParams::default(),
        None,
    );
    let handle = Arc::new(supervisor).start();
    fixture.cancelled.acquire().await?.forget();
    fixture.release.add_permits(1);
    timeout(
        Duration::from_secs(1),
        state.wait_for(|state| state.phase == Phase::Failed),
    )
    .await??;
    let first = handle
        .stop()
        .await
        .expect_err("failed close must reject replacement");
    let second = handle
        .stop()
        .await
        .expect_err("repeated stop must retain failure evidence");
    assert_eq!(first.reason, second.reason);
    assert_eq!(fixture.attempts.load(Ordering::Acquire), 1);
    Ok(())
}

#[tokio::test]
async fn failed_initialization_always_awaits_native_shutdown() -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(true, false);
    fixture.fail_init.store(true, Ordering::Release);
    let (supervisor, _) = SupervisorLoop::new_noop(
        FixtureConnector(Arc::clone(&fixture)),
        SupervisorParams::default(),
        None,
    );
    let supervisor = Arc::new(supervisor);
    let handle = Arc::clone(&supervisor).start();
    fixture.cancelled.acquire().await?.forget();
    assert!(supervisor.load_handle().is_none());
    assert!(timeout(Duration::from_millis(20), handle.stop())
        .await
        .is_err());
    assert_eq!(fixture.attempts.load(Ordering::Acquire), 1);
    fixture.release.add_permits(1);
    assert!(handle.stop().await.is_err());
    assert_eq!(fixture.shutdown_calls.load(Ordering::Acquire), 1);
    assert_eq!(fixture.attempts.load(Ordering::Acquire), 1);
    Ok(())
}

#[derive(Debug)]
struct GenerationIngress(AtomicU64);
impl SampleIngress for GenerationIngress {
    fn retire_generation(&self, _: IngressGeneration) -> Result<(), IngressError> {
        // This observation-only fixture has no authoritative withdrawal owner.
        Err(IngressError::RetirementUnconfirmed)
    }

    fn generation(&self) -> Result<IngressGeneration, IngressError> {
        Ok(IngressGeneration {
            config_epoch: ConfigEpoch::from_raw(17).expect("nonzero test epoch"),
            session_epoch: SessionEpoch::from_raw(self.0.load(Ordering::Acquire))
                .expect("nonzero test epoch"),
        })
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
async fn publication_uses_host_generation_and_rejects_replaced_authority(
) -> Result<(), Box<dyn StdError>> {
    let fixture = Fixture::new(false, false);
    let ingress = Arc::new(GenerationIngress(AtomicU64::new(93)));
    let (supervisor, _) = SupervisorLoop::new_noop(
        FixtureConnector(Arc::clone(&fixture)),
        SupervisorParams::default(),
        Some(Arc::clone(&ingress) as Arc<dyn SampleIngress>),
    );
    let supervisor = Arc::new(supervisor);
    let handle = Arc::clone(&supervisor).start();
    fixture.started.acquire().await?.forget();
    let captured = IngressGeneration {
        config_epoch: ConfigEpoch::from_raw(17).expect("nonzero test epoch"),
        session_epoch: SessionEpoch::from_raw(93).expect("nonzero test epoch"),
    };
    assert!(supervisor.load_handle_at_generation(captured).is_some());
    assert!(supervisor
        .load_handle_at_generation(IngressGeneration {
            config_epoch: ConfigEpoch::from_raw(17).expect("nonzero test epoch"),
            session_epoch: SessionEpoch::initial()
        })
        .is_none());
    ingress.0.store(94, Ordering::Release);
    assert!(supervisor.load_handle_at_generation(captured).is_none());
    assert!(
        supervisor
            .load_handle_at_generation(IngressGeneration {
                config_epoch: ConfigEpoch::from_raw(17).expect("nonzero test epoch"),
                session_epoch: SessionEpoch::from_raw(94).expect("nonzero test epoch")
            })
            .is_none(),
        "a new ingress token cannot relabel the old native publication"
    );
    fixture.release.add_permits(1);
    handle.stop().await?;
    Ok(())
}
