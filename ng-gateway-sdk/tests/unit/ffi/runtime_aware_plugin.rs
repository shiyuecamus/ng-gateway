//! Native plugin actor stop ownership and terminal failure propagation.

use super::{PluginDelivery, PluginShutdown, RuntimeAwarePlugin};
use crate::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
    delivery::{
        DeliveryCompletion, DeliveryConfirmation, DeliveryFencing, DeliveryRequest, DeliveryTicket,
    },
    error::{NorthwardError, NorthwardResult},
    northward::{model::DeviceConnectedData, NorthwardData, Plugin},
    supervision::state::{ConnectionState, Phase},
};
use std::{
    error::Error as StdError,
    future::Future,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    sync::{Arc, Mutex},
    task::{Context, Waker},
    time::{Duration, Instant},
};
use tokio::{
    runtime::{Builder, Handle},
    sync::{
        mpsc::{self, Sender},
        oneshot, watch, Mutex as SyncMutex, Notify,
    },
    time::{self, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use watch::Receiver;

struct StopProbe {
    submissions: Option<Sender<DeliveryCompletion>>,
    return_ticket: Arc<Notify>,
    start_gate: Option<(Arc<Notify>, Arc<Notify>)>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    failure: bool,
    state: Receiver<Arc<ConnectionState>>,
}

#[test]
fn delivery_and_shutdown_use_plugin_timers_when_the_host_has_none() -> Result<(), Box<dyn StdError>>
{
    let native = Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let host = Builder::new_current_thread().build()?;
    let (plugin, _, release) = {
        let native_guard = native.enter();
        let result = fixture(false, None, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        })?;
        drop(native_guard);
        result
    };
    host.block_on(async {
        plugin.start().await?;
        let result = plugin
            .submit_delivery(DeliveryRequest {
                delivery_id: Uuid::new_v4(),
                fencing: DeliveryFencing::initial(1),
                data: Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
                    device_id: 1,
                    device_name: "fixture".into(),
                    device_type: "fixture".into(),
                }))
                .into(),
                deadline: Instant::now() + Duration::from_secs(1),
                max_payload_bytes: 1024,
            })
            .await;
        assert!(matches!(result, Err(NorthwardError::NotConnected)));
        release.notify_one();
        plugin.stop().await
    })?;
    Ok(())
}

#[async_trait::async_trait]
impl Plugin for StopProbe {
    async fn start(&self) -> NorthwardResult<()> {
        if let Some((entered, release)) = &self.start_gate {
            entered.notify_one();
            release.notified().await;
        }
        Ok(())
    }
    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        let Some(submissions) = &self.submissions else {
            return Err(NorthwardError::NotConnected);
        };
        let (ticket, completion) = DeliveryTicket::pair(request.delivery_id, None);
        submissions
            .try_send(completion)
            .map_err(|_| NorthwardError::QueueFull)?;
        self.return_ticket.notified().await;
        Ok(ticket)
    }
    fn subscribe_connection_state(&self) -> Receiver<Arc<ConnectionState>> {
        self.state.clone()
    }
    async fn stop(&self) -> NorthwardResult<()> {
        self.entered.notify_one();
        self.release.notified().await;
        if self.failure {
            Err(NorthwardError::ShutdownIncomplete {
                reason: "native close unconfirmed".into(),
            })
        } else {
            Ok(())
        }
    }
}

fn fixture(
    failure: bool,
    start_gate: Option<(Arc<Notify>, Arc<Notify>)>,
    original: ByteBudget,
) -> NorthwardResult<(Arc<RuntimeAwarePlugin>, Arc<Notify>, Arc<Notify>)> {
    instrumented_fixture(failure, start_gate, original, None, Arc::new(Notify::new()))
}

fn instrumented_fixture(
    failure: bool,
    start_gate: Option<(Arc<Notify>, Arc<Notify>)>,
    original: ByteBudget,
    submissions: Option<Sender<DeliveryCompletion>>,
    return_ticket: Arc<Notify>,
) -> NorthwardResult<(Arc<RuntimeAwarePlugin>, Arc<Notify>, Arc<Notify>)> {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (_, state) = watch::channel(ConnectionState::arc_now(Phase::Disconnected, 0));
    let (tx, rx) = mpsc::channel(1);
    let plugin = RuntimeAwarePlugin {
        inner: Shared::try_new(&original, || StopProbe {
            submissions,
            return_ticket,
            start_gate,
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            failure,
            state,
        })
        .map_err(|error| NorthwardError::RuntimeError {
            reason: format!("fixture inner plugin output admission refused: {error}"),
        })?
        .map(|value| value as &dyn Plugin),
        app_id: 1,
        tx,
        cancel_token: CancellationToken::new(),
        rx: Mutex::new(Some(rx)),
        rt_handle: Handle::current(),
        original,
        actor_shutdown: SyncMutex::new(PluginShutdown::default()),
    };
    Ok((Arc::new(plugin), entered, release))
}

fn admission_request(deadline: Instant) -> DeliveryRequest {
    DeliveryRequest {
        delivery_id: Uuid::new_v4(),
        fencing: DeliveryFencing::initial(1),
        data: Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
            device_id: 1,
            device_name: "fixture".into(),
            device_type: "fixture".into(),
        }))
        .into(),
        deadline,
        max_payload_bytes: 1024,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Interruption {
    ExpiredBeforeStart,
    ExpiredAfterStart,
    StoppedAfterStart,
    LateConfirmation,
}

#[tokio::test]
async fn expired_mailbox_entry_never_reaches_plugin() -> Result<(), Box<dyn StdError>> {
    interrupt_admission(Interruption::ExpiredBeforeStart).await
}

#[tokio::test]
async fn incomplete_plugin_handoff_is_unknown_after_deadline() -> Result<(), Box<dyn StdError>> {
    interrupt_admission(Interruption::ExpiredAfterStart).await
}

#[tokio::test]
async fn incomplete_plugin_handoff_is_unknown_after_stop() -> Result<(), Box<dyn StdError>> {
    interrupt_admission(Interruption::StoppedAfterStart).await
}

#[tokio::test]
async fn original_plugin_ticket_can_complete_after_deadline() -> Result<(), Box<dyn StdError>> {
    interrupt_admission(Interruption::LateConfirmation).await
}

async fn interrupt_admission(case: Interruption) -> Result<(), Box<dyn StdError>> {
    let original = ByteBudget::try_new(ByteBudget::control_bytes()? + 1024 * 1024)?;
    let baseline = original.used_bytes();
    let (send, mut submitted) = mpsc::channel(2);
    let unlock = Arc::new(Notify::new());
    let (plugin, _, release) = instrumented_fixture(
        false,
        None,
        original.clone(),
        Some(send),
        Arc::clone(&unlock),
    )?;
    plugin.start().await?;
    release.notify_one();
    let now = Instant::now();
    let deadline = match case {
        Interruption::ExpiredBeforeStart => now,
        Interruption::StoppedAfterStart => now + Duration::from_secs(3),
        _ => now + Duration::from_millis(60),
    };
    let request = admission_request(deadline);
    let id = request.delivery_id;
    if case == Interruption::ExpiredBeforeStart {
        let (reply, outcome) = oneshot::channel();
        plugin
            .tx
            .try_send(PluginDelivery { request, reply })
            .map_err(|_| "mailbox not available")?;
        let outcome = timeout(Duration::from_secs(1), outcome).await??;
        plugin.stop().await?;
        assert!(matches!(outcome, Err(NorthwardError::Timeout { .. })));
        assert!(
            submitted.try_recv().is_err(),
            "expired call reached the transport owner"
        );
    } else {
        let mut pending = plugin.submit_delivery(request);
        let completion = tokio::select! {
            result=pending.as_mut()=>return Err(format!("no handoff: {result:?}").into()),
            observed=timeout(Duration::from_secs(1),submitted.recv())=>observed?.ok_or("no submitted delivery")?,
        };
        if case == Interruption::LateConfirmation {
            unlock.notify_one();
            let ticket = pending.as_mut().await?;
            assert_eq!(ticket.delivery_id, id);
            time::sleep_until((deadline + Duration::from_millis(5)).into()).await;
            completion.complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
            let receipt = ticket.wait().await?;
            assert_eq!(receipt.delivery_id, id);
            assert_eq!(
                receipt.confirmation,
                DeliveryConfirmation::BrokerAcknowledged
            );
        } else {
            if case == Interruption::StoppedAfterStart {
                plugin.stop().await?;
            }
            let outcome = timeout(Duration::from_secs(1), pending.as_mut()).await?;
            completion.complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
            assert!(
                matches!(outcome, Err(NorthwardError::DeliveryOutcomeUnknown)),
                "unresolved plugin handoff classified as retryable: {outcome:?}"
            );
        }
        plugin.stop().await?;
        assert!(submitted.try_recv().is_err());
    }
    drop(plugin);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn cancelled_stop_keeps_native_actor_owned_until_real_completion() -> NorthwardResult<()> {
    let (plugin, entered, release) = fixture(false, None, {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    })?;
    let baseline = plugin.original.used_bytes();
    plugin.start().await?;
    let original = plugin.original.clone();
    assert!(original.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
    let stop = tokio::spawn({
        let plugin = Arc::clone(&plugin);
        async move { plugin.stop().await }
    });
    entered.notified().await;
    let retained = original.used_bytes();
    assert!(retained > ByteBudget::control_bytes().expect("root layout"));
    stop.abort();
    assert!(stop.await.is_err());
    assert_eq!(original.used_bytes(), retained);
    assert!(timeout(Duration::from_millis(5), plugin.stop())
        .await
        .is_err());
    release.notify_one();
    plugin.stop().await?;
    plugin.stop().await?;
    assert_eq!(original.used_bytes(), baseline);
    assert!(plugin.start().await.is_err());
    drop(plugin);
    assert_eq!(
        original.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[tokio::test]
async fn native_close_failure_is_latched_instead_of_becoming_success() -> NorthwardResult<()> {
    let (plugin, entered, release) = fixture(true, None, {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    })?;
    plugin.start().await?;
    let stop = tokio::spawn({
        let plugin = Arc::clone(&plugin);
        async move { plugin.stop().await }
    });
    entered.notified().await;
    release.notify_one();
    assert!(matches!(
        stop.await,
        Ok(Err(NorthwardError::ShutdownIncomplete { .. }))
    ));
    assert!(matches!(
        plugin.stop().await,
        Err(NorthwardError::ShutdownIncomplete { .. })
    ));
    assert!(plugin.start().await.is_err());
    Ok(())
}

#[tokio::test]
async fn stop_before_start_still_joins_connector_cleanup_after_caller_cancellation(
) -> NorthwardResult<()> {
    let (plugin, entered, release) = fixture(false, None, {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    })?;
    let first = tokio::spawn({
        let plugin = Arc::clone(&plugin);
        async move { plugin.stop().await }
    });
    entered.notified().await;
    first.abort();
    assert!(matches!(first.await, Err(error) if error.is_cancelled()));
    assert!(timeout(Duration::from_millis(5), plugin.stop())
        .await
        .is_err());
    release.notify_one();
    plugin.stop().await?;
    plugin.stop().await?;
    assert!(plugin.start().await.is_err());
    Ok(())
}

#[tokio::test]
async fn cancelled_start_caller_keeps_the_native_startup_owned_for_stop() -> NorthwardResult<()> {
    let start_entered = Arc::new(Notify::new());
    let start_release = Arc::new(Notify::new());
    let (plugin, stop_entered, stop_release) = fixture(
        false,
        Some((Arc::clone(&start_entered), Arc::clone(&start_release))),
        {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        },
    )?;
    let start = tokio::spawn({
        let plugin = Arc::clone(&plugin);
        async move { plugin.start().await }
    });
    start_entered.notified().await;
    start.abort();
    assert!(matches!(start.await, Err(error) if error.is_cancelled()));
    assert!(timeout(Duration::from_millis(5), plugin.stop())
        .await
        .is_err());
    start_release.notify_one();
    stop_entered.notified().await;
    stop_release.notify_one();
    plugin.stop().await?;
    assert!(plugin.start().await.is_err());
    Ok(())
}

/// Physical original-domain contenders, independent of actor callbacks and waiters.
struct Pressure {
    _large: Vec<Shared<[u8; 4096]>>,
    _small: Vec<Shared<u64>>,
    _tail: Buffer<u8>,
}
impl Pressure {
    /// Keep actual fixed/control allocations until the explicit pressure owner drops.
    fn fill(original: &ByteBudget) -> StdResult<Self> {
        let mut large = Vec::new();
        let mut small = Vec::new();
        loop {
            match Shared::try_new(original, || [7_u8; 4096]) {
                Ok(value) => large.push(value),
                Err(error) if error.kind() == StdErrorKind::OutOfMemory => break,
                Err(error) => return Err(error),
            }
        }
        loop {
            match Shared::try_new(original, || 7_u64) {
                Ok(value) => small.push(value),
                Err(error) if error.kind() == StdErrorKind::OutOfMemory => break,
                Err(error) => return Err(error),
            }
        }
        let tail = Buffer::try_new(original, original.limit() - original.used_bytes(), |_| 7_u8)?;
        assert_eq!(original.used_bytes(), original.limit());
        Ok(Self {
            _large: large,
            _small: small,
            _tail: tail,
        })
    }
}

/// Actual actor startup must refuse before native callbacks when its original domain is full.
#[test]
fn actor_start_refuses_exhausted_original_before_native_start() -> Result<(), Box<dyn StdError>> {
    let root45 = ByteBudget::control_bytes().expect("test root layout");
    let original = ByteBudget::try_new(root45.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let native = Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(2)
        .enable_all()
        .build()?;
    let host = Builder::new_current_thread().build()?;
    let (plugin, _, release) = {
        let guard = native.enter();
        let value = fixture(false, None, original.clone())?;
        drop(guard);
        value
    };
    let baseline = original.used_bytes();
    let pressure = Pressure::fill(&original)?;
    let before = original.used_bytes();
    let started = host.block_on(plugin.start());
    eprintln!("SDK_ACTOR_ORIGINAL_DOMAIN baseline={baseline} pressured={before} remaining={} startup_ok={} actor_debit={}", original.limit()-before, started.is_ok(), original.used_bytes()-before);
    drop(pressure);
    assert_eq!(original.used_bytes(), baseline);
    assert!(
        started.is_err(),
        "original actor startup bypassed exhausted native runtime domain"
    );
    host.block_on(plugin.start())?;
    release.notify_one();
    host.block_on(plugin.stop())?;
    assert_eq!(original.used_bytes(), baseline);
    drop(plugin);
    drop(host);
    drop(native);
    assert_eq!(original.used_bytes(), root45);
    assert!(
        started.is_err(),
        "original actor startup bypassed exhausted native runtime domain"
    );
    Ok(())
}

/// Refused stop never claims native completion; a later original-domain retry joins cleanup.
#[test]
fn stop_task_quota_refusal_keeps_real_cleanup_retryable() -> Result<(), Box<dyn StdError>> {
    let root46 = ByteBudget::control_bytes().expect("test root layout");
    let original = ByteBudget::try_new(root46.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let native = Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(2)
        .enable_all()
        .build()?;
    let host = Builder::new_current_thread().build()?;
    let (plugin, entered, release) = {
        let guard = native.enter();
        let value = fixture(false, None, original.clone())?;
        drop(guard);
        value
    };
    let baseline = original.used_bytes();
    let pressure = Pressure::fill(&original)?;
    let refused = host.block_on(plugin.stop());
    assert!(matches!(
        refused,
        Err(NorthwardError::ShutdownIncomplete { reason })
            if reason.starts_with("plugin stop task admission refused:")
    ));
    let mut observed = Box::pin(entered.notified());
    let mut context = Context::from_waker(Waker::noop());
    assert!(Future::poll(observed.as_mut(), &mut context).is_pending());
    drop(observed);
    drop(pressure);
    assert_eq!(original.used_bytes(), baseline);
    release.notify_one();
    host.block_on(plugin.stop())?;
    host.block_on(plugin.stop())?;
    assert!(host.block_on(plugin.start()).is_err());
    assert_eq!(original.used_bytes(), baseline);
    drop(plugin);
    drop(host);
    drop(native);
    assert_eq!(original.used_bytes(), root46);
    Ok(())
}
