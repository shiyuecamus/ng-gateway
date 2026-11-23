use super::{NorthwardHandle, SupervisedPlugin};
use crate::{
    delivery::{DeliveryRequest, DeliveryTicket},
    error::{NorthwardError, NorthwardResult},
    northward::Plugin,
    supervision::{
        protocol::{Connector, RunOutcome, Session, SessionContext},
        r#loop::{SupervisorLoop, SupervisorParams},
        state::{FailureKind, FailurePhase},
    },
};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

struct Probe {
    starts: AtomicUsize,
    connector_shutdowns: AtomicUsize,
}
struct TestConnector(Arc<Probe>);
struct TestSession(Arc<Probe>);

#[async_trait::async_trait]
impl NorthwardHandle for Probe {
    async fn submit_delivery(&self, _: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        Err(NorthwardError::NotConnected)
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
        self.0.starts.fetch_add(1, Ordering::AcqRel);
        Ok(TestSession(Arc::clone(&self.0)))
    }
    async fn shutdown(&self) -> NorthwardResult<()> {
        self.0.connector_shutdowns.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
    fn classify_error(&self, _: FailurePhase, _: &NorthwardError) -> FailureKind {
        FailureKind::Fatal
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
    let probe = Arc::new(Probe {
        starts: AtomicUsize::new(0),
        connector_shutdowns: AtomicUsize::new(0),
    });
    let (supervisor, _) = SupervisorLoop::new_noop(
        TestConnector(Arc::clone(&probe)),
        SupervisorParams::default(),
        None,
    );
    let plugin = SupervisedPlugin::new(supervisor);
    let guard = plugin.lifecycle.lock().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(5), plugin.start())
            .await
            .is_err()
    );
    drop(guard);
    plugin.stop().await?;
    assert!(plugin.start().await.is_err());
    tokio::task::yield_now().await;
    assert_eq!(probe.starts.load(Ordering::Acquire), 0);
    assert_eq!(probe.connector_shutdowns.load(Ordering::Acquire), 1);
    Ok(())
}
