//! Actual Session/EventLoop termination during connection and retry; controlled transport lifetime.

use super::*;
use crate::{
    session::ConnectionSource,
    transport::{admission::RequestRecv, SecureChannelState, TransportConfiguration},
    Client, ClientBuilder,
};
use futures::FutureExt;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::admission::shared::SharedDecoded;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    EndpointDescription, Error,
};
use std::sync::atomic::AtomicUsize;
use tokio::sync::Notify;
use tokio::time::timeout;

/// A connector attempt owns a real future lifetime which terminal closure must retire.
struct ConnectLifetime(Arc<AtomicUsize>);
impl Drop for ConnectLifetime {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

#[derive(Clone)]
struct ControlledConnector {
    started: Arc<Notify>,
    attempts: Arc<AtomicUsize>,
    retired: Arc<AtomicUsize>,
    fail_immediately: bool,
}

/// The transport type is unreachable until the controlled connector completes.
struct UnconnectedTransport;
impl Transport for UnconnectedTransport {
    async fn poll(&mut self) -> TransportPollResult {
        futures::future::pending().await
    }
    fn connected_url(&self) -> &str {
        "opc.tcp://127.0.0.1:4840/"
    }
}

impl Connector for ControlledConnector {
    type Transport = UnconnectedTransport;
    async fn connect(
        &self,
        _channel: Arc<SecureChannelState>,
        _outgoing_recv: RequestRecv,
        _config: TransportConfiguration,
    ) -> Result<Self::Transport, Error> {
        let _lifetime = ConnectLifetime(Arc::clone(&self.retired));
        self.attempts.fetch_add(1, Ordering::AcqRel);
        self.started.notify_one();
        if self.fail_immediately {
            Err(StatusCode::BadConnectionRejected.into())
        } else {
            futures::future::pending().await
        }
    }
    fn default_endpoint(&self, budget: &ByteBudget) -> Result<Decoded<EndpointDescription>, Error> {
        EndpointDescription::unsecured("opc.tcp://127.0.0.1:4840/", DecodeScope::new(budget))
    }
}

impl ConnectionSource for ControlledConnector {
    type Builder = Self;
    fn get_connector(
        &self,
        _: &SharedDecoded<EndpointDescription>,
    ) -> Result<Self::Builder, Error> {
        Ok(self.clone())
    }
}

/// Uses the real client factory, session builder and event loop with explicit original authorities.
struct Fixture {
    client: Client,
    session: SharedDecoded<Session>,
    event_loop: SessionEventLoop<ControlledConnector>,
    connector: ControlledConnector,
    budget: ByteBudget,
    _pki: tempfile::TempDir,
}

impl Fixture {
    fn new(fail_immediately: bool) -> anyhow::Result<Self> {
        let root94 = ByteBudget::control_bytes().expect("test root layout");
        let budget = ByteBudget::try_new(
            root94
                .checked_add(4 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission");
        let directory = tempfile::tempdir()?;
        let client = ClientBuilder::new(directory.path(), budget.clone())
            .application_name("Actual native session lifecycle")
            .application_uri("urn:ng:actual-session-lifecycle")
            .product_uri("urn:ng:actual-session-lifecycle")
            .request_timeout(Duration::from_millis(100))
            .session_retry_limit(3)
            .session_retry_initial(Duration::from_secs(5))
            .session_retry_max(Duration::from_secs(5))
            .client()
            .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
        let connector = ControlledConnector {
            started: Arc::new(Notify::new()),
            attempts: Arc::new(AtomicUsize::new(0)),
            retired: Arc::new(AtomicUsize::new(0)),
            fail_immediately,
        };
        let endpoint = client.anonymous_session_endpoint("opc.tcp://127.0.0.1:4840/")?;
        let (session, event_loop) = client
            .session_builder()
            .with_connector(connector.clone())
            .connect_to_endpoint_directly(endpoint)?
            .build(Arc::clone(client.certificate_store()))?;
        Ok(Self {
            client,
            session,
            event_loop,
            connector,
            budget,
            _pki: directory,
        })
    }
}

/// A terminal disconnect before polling must prevent even the first connector attempt.
#[tokio::test]
async fn native_disconnect_before_event_loop_start_never_opens_transport() -> anyhow::Result<()> {
    let Fixture {
        client,
        session,
        event_loop,
        connector,
        budget,
        _pki,
    } = Fixture::new(false)?;
    let stopped_before_start = timeout(Duration::from_millis(500), session.disconnect())
        .await
        .is_ok();
    let mut task = tokio::spawn(event_loop.run());
    let joined = timeout(Duration::from_millis(500), &mut task).await;
    let completed = joined.is_ok();
    if !completed {
        task.abort();
        let _ = task.await;
    }
    let attempts = connector.attempts.load(Ordering::Acquire);
    drop(session);
    drop(client);
    drop(connector);
    drop(_pki);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert!(
        stopped_before_start,
        "disconnect must complete without an active session"
    );
    assert!(
        completed,
        "a terminal close must finish the actual unstarted event loop"
    );
    assert_eq!(attempts, 0, "terminal close must refuse new transport I-O");
    Ok(())
}

/// Disconnect must cancel an in-progress connector, retire its future and join the actual event loop.
#[tokio::test]
async fn native_disconnect_cancels_actual_pending_connector_and_joins_loop() -> anyhow::Result<()> {
    let Fixture {
        client,
        session,
        event_loop,
        connector,
        budget,
        _pki,
    } = Fixture::new(false)?;
    let mut task = tokio::spawn(event_loop.run());
    timeout(Duration::from_secs(2), connector.started.notified()).await?;
    let completed_close = timeout(Duration::from_millis(500), session.disconnect())
        .await
        .is_ok();
    let joined = timeout(Duration::from_millis(500), &mut task).await;
    let completed_loop = joined.is_ok();
    if !completed_loop {
        task.abort();
        let _ = task.await;
    }
    let attempts = connector.attempts.load(Ordering::Acquire);
    let retired = connector.retired.load(Ordering::Acquire);
    drop(session);
    drop(client);
    drop(connector);
    drop(_pki);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert!(
        completed_close,
        "disconnect must wake and cancel the actual pending connector"
    );
    assert!(
        completed_loop,
        "terminal close must join the actual native event loop"
    );
    assert_eq!((attempts, retired), (1, 1));
    Ok(())
}

/// A five-second reconnect backoff cannot delay terminal closure or start another attempt.
#[tokio::test]
async fn native_disconnect_interrupts_actual_retry_backoff_before_new_io() -> anyhow::Result<()> {
    let Fixture {
        client,
        session,
        event_loop,
        connector,
        budget,
        _pki,
    } = Fixture::new(true)?;
    let mut stream = Box::pin(event_loop.enter());
    assert!(matches!(
        stream.try_next().await?,
        Some(SessionPollResult::BeginConnect)
    ));
    assert!(matches!(
        stream.try_next().await?,
        Some(SessionPollResult::ReconnectFailed(_))
    ));
    let completed_close = timeout(Duration::from_millis(500), async {
        let disconnect = session.disconnect();
        let finish = stream.try_next();
        tokio::join!(disconnect, finish)
    })
    .await;
    let finished = matches!(&completed_close, Ok((_, Ok(None))));
    drop(completed_close);
    drop(stream);
    let attempts = connector.attempts.load(Ordering::Acquire);
    let retired = connector.retired.load(Ordering::Acquire);
    drop(session);
    drop(client);
    drop(connector);
    drop(_pki);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert!(
        finished,
        "terminal close must interrupt original reconnect backoff without new I-O"
    );
    assert_eq!((attempts, retired), (1, 1));
    Ok(())
}

/// Dropping the RAII guard before polling must complete its lifecycle without opening transport.
#[tokio::test]
async fn native_guard_drop_before_loop_start_finishes_original_close_without_io(
) -> anyhow::Result<()> {
    let Fixture {
        client,
        session,
        event_loop,
        connector,
        budget,
        _pki,
    } = Fixture::new(false)?;
    drop(session.close_on_drop());
    let mut task = tokio::spawn(event_loop.run());
    let joined = timeout(Duration::from_millis(500), &mut task).await.is_ok();
    if !joined {
        task.abort();
        let _ = task.await;
    }
    let connected = timeout(Duration::from_millis(500), session.wait_for_connection()).await;
    let closed = session.lifecycle.phase() == crate::lifecycle::SessionPhase::Closed;
    let attempts = connector.attempts.load(Ordering::Acquire);
    drop(session);
    drop(client);
    drop(connector);
    drop(_pki);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert!(joined && closed);
    assert!(matches!(connected, Ok(false)));
    assert_eq!(attempts, 0);
    Ok(())
}

/// Cancelling a close waiter cannot cancel the original intent; its rich failure outlives Session.
#[tokio::test]
async fn native_cancelled_disconnect_waiter_keeps_original_intent_and_owned_failure_until_last_drop(
) -> anyhow::Result<()> {
    let Fixture {
        client,
        session,
        event_loop,
        connector,
        budget,
        _pki,
    } = Fixture::new(false)?;
    let mut task = tokio::spawn(event_loop.run());
    timeout(Duration::from_secs(2), connector.started.notified()).await?;
    assert!(session.disconnect().now_or_never().is_none());
    let original = session
        .lifecycle
        .close_request()
        .ok_or_else(|| anyhow::anyhow!("original close intent missing"))?;
    let joined = timeout(Duration::from_millis(500), &mut task).await.is_ok();
    if !joined {
        task.abort();
        let _ = task.await;
    }
    assert!(
        joined,
        "the actual loop must finish after the caller's waiter was cancelled"
    );
    let error = session
        .disconnect()
        .await
        .expect_err("connection cancellation is retained as an actual close failure");
    assert_eq!(error.status(), StatusCode::BadRequestCancelledByClient);
    assert!(std::error::Error::source(&error).is_some());
    assert_eq!(
        session
            .lifecycle
            .close_request()
            .ok_or_else(|| anyhow::anyhow!("coalesced close intent missing"))?
            .deadline,
        original.deadline
    );
    assert_eq!(connector.attempts.load(Ordering::Acquire), 1);
    assert_eq!(connector.retired.load(Ordering::Acquire), 1);
    drop(session);
    drop(client);
    drop(connector);
    drop(_pki);
    assert!(
        budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"),
        "actual error observer retains the lifecycle and original cause allocation"
    );
    drop(error);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
