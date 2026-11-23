//! Native plugin actor stop ownership and terminal failure propagation.

use super::{PluginShutdown, RuntimeAwarePlugin};
use crate::{
    delivery::{DeliveryRequest, DeliveryTicket},
    error::{NorthwardError, NorthwardResult},
    northward::{model::DeviceConnectedData, NorthwardData, Plugin},
    supervision::state::{ConnectionState, Phase},
};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    runtime::{Builder, Handle},
    sync::{mpsc, watch, Notify},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

struct StopProbe {
    start_gate: Option<(Arc<Notify>, Arc<Notify>)>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    failure: bool,
    state: watch::Receiver<Arc<ConnectionState>>,
}

#[test]
fn delivery_and_shutdown_use_plugin_timers_when_the_host_has_none(
) -> Result<(), Box<dyn std::error::Error>> {
    let native = Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let host = Builder::new_current_thread().build()?;
    let (plugin, _, release) = {
        let native_guard = native.enter();
        let result = fixture(false, None, {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(1024 * 1024).expect("test quota total"),
            )
            .expect("test budget admission")
        })?;
        drop(native_guard);
        result
    };
    host.block_on(async {
        plugin.start().await?;
        let result = plugin
            .submit_delivery(DeliveryRequest {
                delivery_id: uuid::Uuid::new_v4(),
                data: Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
                    device_id: 1,
                    device_name: "fixture".into(),
                    device_type: "fixture".into(),
                })),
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
    async fn submit_delivery(&self, _: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        Err(NorthwardError::NotConnected)
    }
    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>> {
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
    original: ng_gateway_runtime::admission::ByteBudget,
) -> NorthwardResult<(Arc<RuntimeAwarePlugin>, Arc<Notify>, Arc<Notify>)> {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (_, state) = watch::channel(ConnectionState::arc_now(Phase::Disconnected, 0));
    let (tx, rx) = mpsc::channel(1);
    let plugin = RuntimeAwarePlugin {
        inner: ng_gateway_runtime::allocation::Shared::try_new(&original, || StopProbe {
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
        actor_shutdown: tokio::sync::Mutex::new(PluginShutdown::default()),
    };
    Ok((Arc::new(plugin), entered, release))
}

#[tokio::test]
async fn cancelled_stop_keeps_native_actor_owned_until_real_completion() -> NorthwardResult<()> {
    let (plugin, entered, release) = fixture(false, None, {
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(1024 * 1024).expect("test quota total"),
        )
        .expect("test budget admission")
    })?;
    let baseline = plugin.original.used_bytes();
    plugin.start().await?;
    let original = plugin.original.clone();
    assert!(
        original.used_bytes()
            > ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    let stop = tokio::spawn({
        let plugin = Arc::clone(&plugin);
        async move { plugin.stop().await }
    });
    entered.notified().await;
    let retained = original.used_bytes();
    assert!(
        retained > ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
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
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[tokio::test]
async fn native_close_failure_is_latched_instead_of_becoming_success() -> NorthwardResult<()> {
    let (plugin, entered, release) = fixture(true, None, {
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(1024 * 1024).expect("test quota total"),
        )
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
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(1024 * 1024).expect("test quota total"),
        )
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
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(1024 * 1024).expect("test quota total"),
            )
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
    _large: Vec<ng_gateway_runtime::allocation::Shared<[u8; 4096]>>,
    _small: Vec<ng_gateway_runtime::allocation::Shared<u64>>,
    _tail: ng_gateway_runtime::allocation::Buffer<u8>,
}
impl Pressure {
    /// Keep actual fixed/control allocations until the explicit pressure owner drops.
    fn fill(original: &ng_gateway_runtime::admission::ByteBudget) -> std::io::Result<Self> {
        let mut large = Vec::new();
        let mut small = Vec::new();
        loop {
            match ng_gateway_runtime::allocation::Shared::try_new(original, || [7_u8; 4096]) {
                Ok(value) => large.push(value),
                Err(error) if error.kind() == std::io::ErrorKind::OutOfMemory => break,
                Err(error) => return Err(error),
            }
        }
        loop {
            match ng_gateway_runtime::allocation::Shared::try_new(original, || 7_u64) {
                Ok(value) => small.push(value),
                Err(error) if error.kind() == std::io::ErrorKind::OutOfMemory => break,
                Err(error) => return Err(error),
            }
        }
        let tail = ng_gateway_runtime::allocation::Buffer::try_new(
            original,
            original.limit() - original.used_bytes(),
            |_| 7_u8,
        )?;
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
fn actor_start_refuses_exhausted_original_before_native_start(
) -> Result<(), Box<dyn std::error::Error>> {
    let root45 =
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
    let original = ng_gateway_runtime::admission::ByteBudget::try_new(
        root45.checked_add(1024 * 1024).expect("test quota total"),
    )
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
fn stop_task_quota_refusal_keeps_real_cleanup_retryable() -> Result<(), Box<dyn std::error::Error>>
{
    let root46 =
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
    let original = ng_gateway_runtime::admission::ByteBudget::try_new(
        root46.checked_add(1024 * 1024).expect("test quota total"),
    )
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
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(std::future::Future::poll(observed.as_mut(), &mut context).is_pending());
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
