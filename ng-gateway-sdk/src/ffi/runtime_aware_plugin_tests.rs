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
        let result = fixture(false, None);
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
) -> (Arc<RuntimeAwarePlugin>, Arc<Notify>, Arc<Notify>) {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (_, state) = watch::channel(ConnectionState::arc_now(Phase::Disconnected, 0));
    let (tx, rx) = mpsc::channel(1);
    let plugin = RuntimeAwarePlugin {
        inner: Arc::new(Box::new(StopProbe {
            start_gate,
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            failure,
            state,
        })),
        app_id: 1,
        tx,
        cancel_token: CancellationToken::new(),
        rx: Mutex::new(Some(rx)),
        rt_handle: Some(Handle::current()),
        actor_shutdown: tokio::sync::Mutex::new(PluginShutdown::default()),
    };
    (Arc::new(plugin), entered, release)
}

#[tokio::test]
async fn cancelled_stop_keeps_native_actor_owned_until_real_completion() -> NorthwardResult<()> {
    let (plugin, entered, release) = fixture(false, None);
    plugin.start().await?;
    let stop = tokio::spawn({
        let plugin = Arc::clone(&plugin);
        async move { plugin.stop().await }
    });
    entered.notified().await;
    stop.abort();
    assert!(stop.await.is_err());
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
async fn native_close_failure_is_latched_instead_of_becoming_success() -> NorthwardResult<()> {
    let (plugin, entered, release) = fixture(true, None);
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
    let (plugin, entered, release) = fixture(false, None);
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
    );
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
