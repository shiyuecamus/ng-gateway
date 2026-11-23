use ng_gateway_runtime::admission::future::AdmittedFuture;
use opcua_types::admission::shared::SharedDecoded;
#[cfg(test)]
use std::sync::Arc;
use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use futures::{Stream, StreamExt, TryStreamExt};
use tracing::warn;

use crate::{
    retry::{ExponentialBackoff, SessionRetryPolicy},
    transport::{Connector, SecureChannelEventLoop, Transport, TransportPollResult},
};
use opcua_types::{
    AttributeId, QualifiedName, ReadValueId, StatusCode, TimestampsToReturn, VariableId,
};

use super::{
    connect::{SessionConnectMode, SessionConnector},
    services::subscriptions::event_loop::{SubscriptionActivity, SubscriptionEventLoop},
    Session,
};

/// A list of possible events that happens while polling the session.
/// The client can use this list to monitor events such as disconnects,
/// publish failures, etc.
#[derive(Debug)]
#[non_exhaustive]
pub enum SessionPollResult {
    /// A message was sent to or received from the server.
    Transport(TransportPollResult),
    /// Connection was lost with the inner [`StatusCode`].
    ConnectionLost(StatusCode),
    /// Reconnecting to the server failed with the inner [`StatusCode`].
    ReconnectFailed(StatusCode),
    /// Session was reconnected, the mode is given by the innner [`SessionConnectMode`]
    Reconnected(SessionConnectMode),
    /// The session performed some periodic activity.
    SessionActivity(SessionActivity),
    /// The session performed some subscription-related activity.
    Subscription(SubscriptionActivity),
    /// The session begins (re)connecting to the server.
    BeginConnect,
    /// Disconnect due to a keep alive terminated.
    FinishedDisconnect,
    /// Bounded cleanup has begun; transport retirement has not yet completed.
    BeginDisconnect,
}

struct ConnectedState<T: Transport + Send + Sync + 'static> {
    channel: SecureChannelEventLoop<T>,
    keep_alive: ActivityStream<SessionActivity>,
    subscriptions: ActivityStream<SubscriptionActivity>,
    current_failed_keep_alive_count: u64,
    currently_closing: bool,
    /// A terminal intent can promote an already running nonterminal cleanup.
    terminal_close: bool,
    deletes_subscriptions: bool,
    disconnect_fut: Option<AdmittedFuture<'static, Result<(), opcua_types::Error>>>,
}

// The way this is passed around, the Connected state being larger is
// not generally a problem, since it should be the most common state by far.
#[allow(clippy::large_enum_variant)]
enum SessionEventLoopState<T: Transport + Send + Sync + 'static> {
    Connected(ConnectedState<T>),
    Connecting(SessionConnector, ExponentialBackoff, Instant),
    Disconnected,
    Terminated,
}

/// Actual concrete activity stream storage stays charged until its pinned Box retires.
struct ActivityStream<T> {
    stream: std::pin::Pin<Box<dyn Stream<Item = T> + Send>>,
    _lease: ng_gateway_runtime::admission::ByteLease,
}

impl<T: 'static> ActivityStream<T> {
    fn new<S>(
        budget: &ng_gateway_runtime::admission::ByteBudget,
        make: impl FnOnce() -> opcua_types::EncodingResult<S>,
    ) -> opcua_types::EncodingResult<Self>
    where
        S: Stream<Item = T> + Send + 'static,
    {
        let lease = budget
            .reserve(std::alloc::Layout::new::<S>().size())
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let stream = make()?;
        Ok(Self {
            stream: Box::pin(stream),
            _lease: lease,
        })
    }
}
impl<T> Stream for ActivityStream<T> {
    type Item = T;
    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<T>> {
        self.get_mut().stream.as_mut().poll_next(context)
    }
}

#[cfg(test)]
mod activity_storage_tests {
    use super::*;
    use ng_gateway_runtime::admission::ByteBudget;
    use std::{
        cell::Cell,
        pin::Pin,
        sync::atomic::AtomicUsize,
        task::{Context, Poll, Waker},
    };

    #[test]
    fn actual_activity_storage_refuses_before_factory_and_recovers_original_quota(
    ) -> opcua_types::EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let full = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or(StatusCode::BadInternalError)?;
        let called = Cell::new(false);
        let result = ActivityStream::new(&budget, || {
            called.set(true);
            Ok(futures::stream::iter([7u8; 64]))
        });
        assert!(
            matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert!(!called.get());
        drop(full);
        let mut stream = ActivityStream::new(&budget, || Ok(futures::stream::iter([7u8; 64])))?;
        let bytes = budget.used_bytes();
        assert!(bytes >= 64);
        let mut context = Context::from_waker(Waker::noop());
        for _ in 0..64 {
            assert_eq!(
                Pin::new(&mut stream).poll_next(&mut context),
                Poll::Ready(Some(7))
            );
        }
        assert_eq!(
            Pin::new(&mut stream).poll_next(&mut context),
            Poll::Ready(None)
        );
        assert_eq!(budget.used_bytes(), bytes);
        drop(stream);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    struct PendingActivity {
        budget: ByteBudget,
        observed: Arc<AtomicUsize>,
    }
    impl Stream for PendingActivity {
        type Item = ();
        fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<()>> {
            Poll::Pending
        }
    }
    impl Drop for PendingActivity {
        fn drop(&mut self) {
            self.observed
                .store(self.budget.used_bytes(), Ordering::Release);
        }
    }
    #[test]
    fn actual_pending_activity_payload_retires_before_its_allocation_credit(
    ) -> opcua_types::EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let observed = Arc::new(AtomicUsize::new(0));
        let mut stream = ActivityStream::new(&budget, || {
            Ok(PendingActivity {
                budget: budget.clone(),
                observed: Arc::clone(&observed),
            })
        })?;
        let bytes = budget.used_bytes();
        let mut context = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
        drop(stream);
        assert_eq!(observed.load(Ordering::Acquire), bytes);
        assert!(bytes > ByteBudget::control_bytes().expect("root layout"));
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}

/// The actual loop's state and I/O fields drop before its terminal completion guard.
struct LoopOwned<C: Connector + Send + Sync + 'static> {
    state: SessionEventLoopState<C::Transport>,
    event_loop: SessionEventLoop<C>,
    guard: Option<LoopCompletion>,
}
struct LoopCompletion {
    lifecycle: opcua_types::admission::shared::SharedDecoded<crate::lifecycle::SessionLifecycle>,
}
impl Drop for LoopCompletion {
    fn drop(&mut self) {
        if self.lifecycle.phase() != crate::lifecycle::SessionPhase::Closed {
            self.lifecycle
                .finish(Err(StatusCode::BadRequestCancelledByClient.into()));
        }
    }
}

/// The session event loop drives the client. It must be polled for anything to happen at all.
#[must_use = "The session event loop must be started for the session to work"]
pub struct SessionEventLoop<T: Connector + Send + Sync + 'static> {
    inner: SharedDecoded<Session>,
    retry: SessionRetryPolicy,
    keep_alive_interval: Duration,
    max_failed_keep_alive_count: u64,
    connector: T,
}

impl<T: Connector + Send + Sync + 'static> SessionEventLoop<T> {
    pub(crate) fn new(
        inner: SharedDecoded<Session>,
        retry: SessionRetryPolicy,
        keep_alive_interval: Duration,
        max_failed_keep_alive_count: u64,
        connector: T,
    ) -> Self {
        Self {
            inner,
            retry,
            keep_alive_interval,
            max_failed_keep_alive_count,
            connector,
        }
    }

    /// Convenience method for running the session event loop until completion,
    /// this method will return once the session is closed manually, or
    /// after it fails to reconnect.
    ///
    /// # Returns
    ///
    /// * `StatusCode` - [Status code](StatusCode) indicating how the session terminated.
    pub async fn run(self) -> StatusCode {
        let stream = self.enter();
        tokio::pin!(stream);
        loop {
            let r = stream.try_next().await;

            match r {
                Ok(None) => break StatusCode::Good,
                Err(e) => break e,
                _ => (),
            }
        }
    }

    /// Drive transport and bounded cleanup under the original terminal lifecycle authority.
    pub fn enter(self) -> impl Stream<Item = Result<SessionPollResult, StatusCode>> {
        futures::stream::try_unfold(
            LoopOwned {
                state: SessionEventLoopState::Disconnected,
                event_loop: self,
                guard: None,
            },
            |mut owned| async move {
                if owned.guard.is_none() {
                    match owned.event_loop.inner.lifecycle.start_loop() {
                        Ok(true) => {
                            owned.guard = Some(LoopCompletion {
                                lifecycle: owned.event_loop.inner.lifecycle.clone(),
                            })
                        }
                        Ok(false) => {
                            owned.event_loop.inner.retire_server_session();

                            owned.event_loop.inner.lifecycle.finish(Ok(()));
                            return Ok(None);
                        }
                        Err(error) => return Err(error.status()),
                    }
                }
                let slf = &owned.event_loop;
                let state =
                    std::mem::replace(&mut owned.state, SessionEventLoopState::Disconnected);
                let next = match state {
                    SessionEventLoopState::Terminated => return Ok(None),
                    SessionEventLoopState::Disconnected => {
                        if slf.inner.lifecycle.close_request().is_some() {
                            slf.inner.retire_server_session();

                            slf.inner.lifecycle.finish(Ok(()));
                            return Ok(None);
                        }
                        if let Err(error) = slf
                            .inner
                            .lifecycle
                            .transition(crate::lifecycle::SessionPhase::Connecting)
                        {
                            slf.inner.lifecycle.finish(Err(error));
                            return Ok(None);
                        }
                        let connector = SessionConnector::new(slf.inner.clone());

                        Ok::<_, StatusCode>((
                            SessionPollResult::BeginConnect,
                            SessionEventLoopState::Connecting(
                                connector,
                                slf.retry.new_backoff(),
                                Instant::now(),
                            ),
                        ))
                    }
                    SessionEventLoopState::Connecting(connector, mut backoff, next_try) => {
                        let stopped = tokio::select! {
                            biased;
                            _ = slf.inner.lifecycle.close_requested() => true,
                            _ = tokio::time::sleep_until(next_try.into()) => false,
                        };
                        let result = if stopped {
                            None
                        } else {
                            tokio::select! {
                                biased;
                                _ = slf.inner.lifecycle.close_requested() => None,
                                result = connector.try_connect(&slf.connector) => Some(result),
                            }
                        };
                        // Losing connection futures have retired their actual sockets before this branch.
                        match result {
                            None => {
                                slf.inner.retire_server_session();

                                slf.inner
                                    .lifecycle
                                    .finish(Err(StatusCode::BadRequestCancelledByClient.into()));
                                return Ok(None);
                            }
                            Some(Ok((channel, result))) => {
                                let budget = slf.inner.publication.allocation_budget().clone();
                                let activities = (|| {
                                    let subscriptions = ActivityStream::new(&budget, || {
                                        SubscriptionEventLoop::new(slf.inner.clone()).run()
                                    })?;
                                    let keep_alive = ActivityStream::new(&budget, || {
                                        Ok(SessionActivityLoop::new(
                                            slf.inner.clone(),
                                            slf.keep_alive_interval,
                                        )
                                        .run())
                                    })?;
                                    Ok::<_, opcua_types::Error>((subscriptions, keep_alive))
                                })();
                                let (subscriptions, keep_alive) = match activities {
                                    Ok(activities) => activities,
                                    Err(error) => {
                                        let status = error.status();
                                        drop(channel);
                                        slf.inner.retire_server_session();
                                        slf.inner.lifecycle.finish(Err(error));
                                        return Err(status);
                                    }
                                };
                                if let Err(error) = slf
                                    .inner
                                    .lifecycle
                                    .transition(crate::lifecycle::SessionPhase::Connected)
                                {
                                    drop(keep_alive);
                                    drop(subscriptions);
                                    drop(channel);
                                    slf.inner.retire_server_session();

                                    slf.inner.lifecycle.finish(Err(error));
                                    return Ok(None);
                                }

                                Ok((
                                    SessionPollResult::Reconnected(result),
                                    SessionEventLoopState::Connected(ConnectedState {
                                        channel,
                                        keep_alive,
                                        subscriptions,
                                        current_failed_keep_alive_count: 0,
                                        currently_closing: false,
                                        terminal_close: false,
                                        deletes_subscriptions: false,
                                        disconnect_fut: None,
                                    }),
                                ))
                            }
                            Some(Err(error)) => {
                                warn!("Failed to connect to server: {error}");
                                match backoff.next() {
                                    Some(delay) => Ok((
                                        SessionPollResult::ReconnectFailed(error.status()),
                                        SessionEventLoopState::Connecting(
                                            connector,
                                            backoff,
                                            Instant::now() + delay,
                                        ),
                                    )),
                                    None => {
                                        let status = error.status();
                                        slf.inner.retire_server_session();

                                        slf.inner.lifecycle.finish(Err(error));
                                        return Err(status);
                                    }
                                }
                            }
                        }
                    }
                    SessionEventLoopState::Connected(mut state) => {
                        tokio::select! {
                            biased;
                            _ = slf.inner.lifecycle.close_requested(), if !state.terminal_close => {
                                let request = slf.inner.lifecycle.close_request().ok_or(StatusCode::BadInvalidState)?;
                                state.terminal_close = true;
                                if !state.currently_closing {
                                    match slf.close_future(request, true) {
                                        Ok(future) => {
                                            state.currently_closing = true;
                                            state.deletes_subscriptions = request.delete_subscriptions;
                                            state.disconnect_fut = Some(future);
                                        }
                                        Err(error) => {
                                            drop(state);
                                            slf.inner.retire_server_session();

                                            slf.inner.lifecycle.finish(Err(error));
                                            owned.state = SessionEventLoopState::Terminated;
                                            return Ok(Some((SessionPollResult::FinishedDisconnect, owned)));
                                        }
                                    }
                                }
                                Ok((SessionPollResult::BeginDisconnect, SessionEventLoopState::Connected(state)))
                            }
                            outcome = async {
                                match state.disconnect_fut.as_mut() {
                                    Some(future) => future.await,
                                    None => futures::future::pending().await,
                                }
                            }, if state.currently_closing => {
                                let terminal = state.terminal_close || slf.inner.lifecycle.close_request().is_some();
                                drop(state);
                                slf.inner.retire_server_session();

                                if terminal {
                                    slf.inner.lifecycle.finish(outcome);
                                    Ok((SessionPollResult::FinishedDisconnect, SessionEventLoopState::Terminated))
                                } else {
                                    if let Err(error) = slf.inner.lifecycle.transition(crate::lifecycle::SessionPhase::Dormant) {
                                        slf.inner.lifecycle.finish(Err(error));
                                        return Ok(None);
                                    }
                                    Ok((SessionPollResult::FinishedDisconnect, SessionEventLoopState::Disconnected))
                                }
                            }
                            result = state.channel.poll() => {
                                if let TransportPollResult::Closed(code) = result {
                                    // StreamTransport has stopped actual read/write before reporting Closed.
                                    slf.inner.lifecycle.mark_transport_stopped();

                                    let terminal = state.terminal_close || slf.inner.lifecycle.close_request().is_some()
                                        || !slf.inner.should_reconnect.load(Ordering::Acquire);
                                    let requested_delete = slf.inner.lifecycle.close_request().is_some_and(|request| request.delete_subscriptions);
                                    let actual_delete = state.deletes_subscriptions;
                                    let outcome = if let Some(future) = state.disconnect_fut.take() { future.await } else { Ok(()) };
                                    drop(state);
                                    slf.inner.retire_server_session();
                                    if terminal {
                                        let outcome = if outcome.is_ok() && requested_delete && !actual_delete {
                                            Err(StatusCode::BadSessionClosed.into())
                                        } else { outcome };
                                        slf.inner.lifecycle.finish(outcome);
                                        Ok((SessionPollResult::FinishedDisconnect, SessionEventLoopState::Terminated))
                                    } else {
                                        if let Err(error) = slf.inner.lifecycle.transition(crate::lifecycle::SessionPhase::Dormant) {
                                            slf.inner.lifecycle.finish(Err(error));
                                            return Ok(None);
                                        }
                                        Ok((SessionPollResult::ConnectionLost(code), SessionEventLoopState::Disconnected))
                                    }
                                } else {
                                    Ok((SessionPollResult::Transport(result), SessionEventLoopState::Connected(state)))
                                }
                            }
                            result = state.keep_alive.next(), if !state.currently_closing => {
                                let Some(result) = result else { return Err(StatusCode::BadUnexpectedError); };
                                match result {
                                    SessionActivity::KeepAliveSucceeded => state.current_failed_keep_alive_count = 0,
                                    SessionActivity::KeepAliveFailed(_) => {
                                        state.current_failed_keep_alive_count = state.current_failed_keep_alive_count.saturating_add(1);
                                        if state.current_failed_keep_alive_count >= slf.max_failed_keep_alive_count && slf.max_failed_keep_alive_count != 0 {
                                            let deadline = Instant::now().checked_add(slf.inner.request_timeout).ok_or(StatusCode::BadTimeout)?;
                                            let request = crate::lifecycle::CloseRequest { deadline, delete_subscriptions: false };
                                            state.disconnect_fut = Some(slf.close_future(request, false).map_err(|error| error.status())?);
                                            state.currently_closing = true;
                                        }
                                    }
                                }
                                Ok((SessionPollResult::SessionActivity(result), SessionEventLoopState::Connected(state)))
                            }
                            result = state.subscriptions.next(), if !state.currently_closing => {
                                let Some(result) = result else { return Err(StatusCode::BadUnexpectedError); };
                                if matches!(&result, SubscriptionActivity::FatalFailure(_)) {
                                    let deadline = Instant::now().checked_add(slf.inner.request_timeout).ok_or(StatusCode::BadTimeout)?;
                                    let request = crate::lifecycle::CloseRequest { deadline, delete_subscriptions: false };
                                    state.disconnect_fut = Some(slf.close_future(request, false).map_err(|error| error.status())?);
                                    state.currently_closing = true;
                                }
                                Ok((SessionPollResult::Subscription(result), SessionEventLoopState::Connected(state)))
                            }
                        }
                    }
                }?;
                owned.state = next.1;
                Ok(Some((next.0, owned)))
            },
        )
    }

    /// Allocate only the actual concrete bounded cleanup future before executing it.
    fn close_future(
        &self,
        request: crate::lifecycle::CloseRequest,
        terminal: bool,
    ) -> Result<AdmittedFuture<'static, Result<(), opcua_types::Error>>, opcua_types::Error> {
        let session = self.inner.clone();
        let context = session.encoding_context().read();
        let budget = context.allocation_budget().clone();
        drop(context);
        AdmittedFuture::new(&budget, move || async move {
            tokio::time::timeout_at(
                request.deadline.into(),
                session.disconnect_inner(request.delete_subscriptions, terminal, request.deadline),
            )
            .await
            .map_err(|_| opcua_types::Error::from(StatusCode::BadTimeout))?
        })
        .ok_or_else(|| StatusCode::BadEncodingLimitsExceeded.into())
    }
}

/// Periodic activity performed by the session.
#[derive(Debug, Clone)]
pub enum SessionActivity {
    /// A keep alive request was sent to the server and a response was received with a successful state.
    KeepAliveSucceeded,
    /// A keep alive request was sent to the server, but it failed or the server was in an invalid state.
    KeepAliveFailed(StatusCode),
}

enum SessionTickEvent {
    KeepAlive,
}

struct SessionIntervals {
    keep_alive: tokio::time::Interval,
}

impl SessionIntervals {
    fn new(keep_alive_interval: Duration) -> Self {
        let mut keep_alive = tokio::time::interval(keep_alive_interval);
        keep_alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        Self { keep_alive }
    }

    async fn next(&mut self) -> SessionTickEvent {
        tokio::select! {
            _ = self.keep_alive.tick() => SessionTickEvent::KeepAlive
        }
    }
}

struct SessionActivityLoop {
    inner: SharedDecoded<Session>,
    tick_gen: SessionIntervals,
}

impl SessionActivityLoop {
    fn new(inner: SharedDecoded<Session>, keep_alive_interval: Duration) -> Self {
        Self {
            inner,
            tick_gen: SessionIntervals::new(keep_alive_interval),
        }
    }

    fn run(self) -> impl Stream<Item = SessionActivity> {
        futures::stream::unfold(self, |mut slf| async move {
            match slf.tick_gen.next().await {
                SessionTickEvent::KeepAlive => {
                    let now = Instant::now();
                    let res = slf
                        .inner
                        .read(
                            &[ReadValueId {
                                node_id: VariableId::ServerServerStatusState.into(),
                                attribute_id: AttributeId::Value as u32,
                                index_range: Default::default(),
                                data_encoding: QualifiedName::null(),
                            }],
                            TimestampsToReturn::Server,
                            1f64,
                        )
                        .await;
                    let elapsed = now.elapsed();

                    let data_value = match res.as_ref().map(|r| r.first()) {
                        Ok(Some(data_value)) => {
                            // Only update if the request was successful to avoid
                            // skewing the roundtrip time by processing timeouts.
                            slf.inner.publication.record_roundtrip(elapsed);
                            data_value
                        }
                        // Should not be possible, this would be a bug in
                        // the server, assume everything is terrible.
                        Ok(None) => {
                            return Some((
                                SessionActivity::KeepAliveFailed(StatusCode::BadUnknownResponse),
                                slf,
                            ))
                        }
                        Err(e) => return Some((SessionActivity::KeepAliveFailed(e.status()), slf)),
                    };

                    match data_value.value.as_ref().and_then(|value| match value {
                        opcua_types::Variant::Int32(value) => Some(*value),
                        _ => None,
                    }) {
                        Some(0) => Some((SessionActivity::KeepAliveSucceeded, slf)),
                        Some(s) => {
                            warn!("Keep alive failed, non-running status code {s}");
                            Some((
                                SessionActivity::KeepAliveFailed(StatusCode::BadServerHalted),
                                slf,
                            ))
                        }
                        None => Some((
                            SessionActivity::KeepAliveFailed(StatusCode::BadUnknownResponse),
                            slf,
                        )),
                    }
                }
            }
        })
    }
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod lifecycle_tests;
