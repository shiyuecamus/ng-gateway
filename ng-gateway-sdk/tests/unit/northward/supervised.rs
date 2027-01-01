use super::{NorthwardHandle, SupervisedPlugin};
use crate::{
    delivery::{DeliveryConfirmation, DeliveryFencing, DeliveryRequest, DeliveryTicket},
    error::{NorthwardError, NorthwardResult},
    northward::{model::DeviceConnectedData, NorthwardData, Plugin},
    supervision::{
        protocol::{Connector, RunOutcome, Session, SessionContext},
        r#loop::{SupervisorLoop, SupervisorParams},
        state::{FailureKind, FailurePhase},
    },
};
use ng_gateway_models::generation::SessionGeneration;
use std::{
    error::Error as StdError,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{task, time};
use uuid::Uuid;

#[derive(Default)]
struct Probe {
    failed_first: bool,
    deliveries: AtomicUsize,
    starts: AtomicUsize,
    connector_shutdowns: AtomicUsize,
}
struct TestConnector(Arc<Probe>);
struct TestSession(Arc<Probe>);

#[async_trait::async_trait]
impl NorthwardHandle for Probe {
    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        self.deliveries.fetch_add(1, Ordering::AcqRel);
        let (ticket, completion) = DeliveryTicket::pair(request.delivery_id, None);
        completion.complete(Ok(DeliveryConfirmation::AppliedLocally));
        Ok(ticket)
    }
}

#[async_trait::async_trait]
impl Connector for TestConnector {
    type InitContext = Arc<Probe>;
    type Handle = Probe;
    type Session = TestSession;

    async fn new(probe: Self::InitContext) -> NorthwardResult<Self> {
        Ok(Self(probe))
    }
    async fn connect(&self, _: SessionContext) -> NorthwardResult<TestSession> {
        let ordinal = self.0.starts.fetch_add(1, Ordering::AcqRel);
        if self.0.failed_first && ordinal == 0 {
            return Err(NorthwardError::NotConnected);
        }
        Ok(TestSession(Arc::clone(&self.0)))
    }
    async fn shutdown(&self) -> NorthwardResult<()> {
        self.0.connector_shutdowns.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
    fn classify_error(&self, _: FailurePhase, _: &NorthwardError) -> FailureKind {
        if self.0.failed_first {
            FailureKind::Retryable
        } else {
            FailureKind::Fatal
        }
    }
}

#[async_trait::async_trait]
impl Session for TestSession {
    type Handle = Probe;
    type Error = NorthwardError;
    fn handle(&self) -> &Arc<Probe> {
        &self.0
    }
    async fn init(&mut self, _: &SessionContext) -> NorthwardResult<()> {
        Ok(())
    }
    async fn run(&mut self, ctx: SessionContext) -> NorthwardResult<RunOutcome> {
        if self.0.failed_first && ctx.attempt == 2 {
            return Ok(RunOutcome::ReconnectRequested(Arc::from(
                "replace test listener",
            )));
        }
        ctx.cancel.cancelled().await;
        Ok(RunOutcome::Disconnected)
    }
    async fn shutdown(&mut self) -> NorthwardResult<()> {
        Ok(())
    }
}

#[tokio::test]
async fn cancelled_start_does_not_spawn_and_terminal_stop_prevents_revival() -> NorthwardResult<()>
{
    let probe = Arc::new(Probe::default());
    let (supervisor, _) = SupervisorLoop::new_noop(
        TestConnector(Arc::clone(&probe)),
        SupervisorParams::default(),
        None,
    );
    let plugin = SupervisedPlugin::new(supervisor);
    let guard = plugin.lifecycle.lock().await;
    assert!(time::timeout(Duration::from_millis(5), plugin.start())
        .await
        .is_err());
    drop(guard);
    plugin.stop().await?;
    assert!(plugin.start().await.is_err());
    task::yield_now().await;
    assert_eq!(probe.starts.load(Ordering::Acquire), 0);
    assert_eq!(probe.connector_shutdowns.load(Ordering::Acquire), 1);
    Ok(())
}

#[tokio::test]
async fn an_old_request_arriving_first_cannot_select_the_new_sink_handle(
) -> Result<(), Box<dyn StdError>> {
    let probe = Arc::new(Probe {
        failed_first: true,
        ..Default::default()
    });
    let mut parameters = SupervisorParams::default();
    parameters.retry_policy.initial_interval_ms = 5;
    let (supervisor, mut states) =
        SupervisorLoop::new_noop(TestConnector(Arc::clone(&probe)), parameters, None);
    let plugin = SupervisedPlugin::new(supervisor);
    plugin.start().await?;
    drop(
        time::timeout(
            Duration::from_secs(3),
            states.wait_for(|s| s.attempt == 3 && s.phase.is_connected()),
        )
        .await??,
    );
    let first = SessionGeneration::initial();
    let mut request = DeliveryRequest {
        delivery_id: Uuid::new_v4(),
        deadline: Instant::now() + Duration::from_secs(1),
        data: Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
            device_id: 7,
            device_name: "unit".into(),
            device_type: "meter".into(),
        }))
        .into(),
        fencing: DeliveryFencing::initial(1),
        max_payload_bytes: 1024,
    };
    let stale = plugin.submit_delivery(request.clone()).await;
    request.fencing.sink_session_generation = first.checked_next().ok_or("next session")?;
    request.delivery_id = Uuid::new_v4();
    let new_id = request.delivery_id;
    let current = plugin.submit_delivery(request).await?;
    let receipt = current.wait().await?;
    plugin.stop().await?;
    assert_eq!(probe.starts.load(Ordering::Acquire), 3);
    assert!(
        matches!(stale, Err(NorthwardError::NotConnected)),
        "prior session reached new handle"
    );
    assert_eq!(receipt.delivery_id, new_id);
    assert_eq!(probe.deliveries.load(Ordering::Acquire), 1);
    assert_eq!(probe.connector_shutdowns.load(Ordering::Acquire), 1);
    Ok(())
}
