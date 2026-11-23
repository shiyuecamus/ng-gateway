mod application;
mod confirmation;
pub mod interrogation;
mod io;
pub mod state;
use state::{ConnectionConfig, ConnectionLifecycle, SessionEvent};

use super::error::Error;
use arc_swap::ArcSwapOption;
use chrono::{DateTime, Utc};
use ng_proto_iec104::{
    asdu::Asdu,
    frame::{Apdu, Function, MAX_FRAME_BYTES},
};
#[cfg(test)]
use std::net::SocketAddr;
use std::{
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering},
        Arc,
    },
    time::Instant,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{broadcast, mpsc, oneshot, watch, Mutex},
    task::JoinHandle,
    time::sleep_until,
};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

pub trait Iec104Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T> Iec104Stream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}
type Transport = Box<dyn Iec104Stream>;

#[derive(Debug, Clone)]
enum Priority {
    High,
    Low,
}

#[derive(Debug)]
enum Request {
    I(OutboundI),
    U(Function),
    Batch(Box<confirmation::Batch>),
}

const CONTROL_QUEUED: u8 = 0;
const CONTROL_WRITING: u8 = 1;
const CONTROL_ABANDONED: u8 = 2;

/// Proof of one complete local transport write, never ACT_CON or field execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransportWritten {
    /// IEC104 send sequence assigned to this I-frame.
    pub send_sequence: u16,
    /// Complete encoded APDU length.
    pub wire_bytes: usize,
}

/// Original complete-frame reception facts, captured before any application queue.
#[derive(Debug)]
pub struct ReceivedAsdu {
    /// Validated native application payload.
    pub asdu: Asdu,
    /// Qualified monotonic reception time for age and source-silence checks.
    pub received_at: Instant,
    /// Gateway reception time, distinct from the source's CP24/CP56 timestamp.
    pub received_time: DateTime<Utc>,
}

/// The concrete operation boundary retained across both outbound queues.
#[derive(Debug)]
struct ControlWrite {
    deadline: Instant,
    cancel: ng_gateway_runtime::cancellation::Cancellation,
    phase: Arc<AtomicU8>,
    reply: oneshot::Sender<Result<TransportWritten, Error>>,
}

/// Every queued I-frame is bounded by MAX_FRAME_BYTES before admission.
#[derive(Debug)]
struct OutboundI {
    asdu: Asdu,
    priority: Priority,
    control: Option<ControlWrite>,
    application: Option<Box<application::Pending>>,
}

impl OutboundI {
    fn new(mut asdu: Asdu, priority: Priority) -> Result<Self, Error> {
        if Apdu::information_wire_size(&asdu) > MAX_FRAME_BYTES {
            return Err(Error::ErrFrameTooLarge);
        }
        asdu.identifier.validate_payload(&asdu.raw)?;
        // A small Bytes view must not keep an arbitrarily large source frame alive.
        asdu.raw = bytes::Bytes::copy_from_slice(&asdu.raw);
        Ok(Self {
            asdu,
            priority,
            control: None,
            application: None,
        })
    }

    fn rejection(&self) -> Option<Error> {
        let control = self.control.as_ref()?;
        if control.cancel.is_cancelled()
            || control.reply.is_closed()
            || control.phase.load(Ordering::Acquire) != CONTROL_QUEUED
        {
            Some(Error::ErrSendRequestCancelled)
        } else if Instant::now() >= control.deadline {
            Some(Error::ErrSendRequestTimeout)
        } else {
            None
        }
    }

    fn reject(&mut self, error: Error) {
        if let Some(control) = self.control.take() {
            let _ = control.phase.compare_exchange(
                CONTROL_QUEUED,
                CONTROL_ABANDONED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            let _ = control.reply.send(Err(error));
        }
    }
}

/// Dropping the caller future closes the same admission gate as explicit cancel.
struct ControlWaitGuard {
    cancel: ng_gateway_runtime::cancellation::Cancellation,
    phase: Arc<AtomicU8>,
    /// A terminal writer reply must not revoke an enclosing read exchange.
    completed: bool,
}

impl ControlWaitGuard {
    fn abandon(&self, timed_out: bool) -> Error {
        let previous = self.phase.compare_exchange(
            CONTROL_QUEUED,
            CONTROL_ABANDONED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        // Another rejection can already have abandoned this unsent item. Only
        // the writer's claim makes cancellation potentially transport-visible.
        let unsent = !matches!(previous, Err(CONTROL_WRITING));
        self.cancel.cancel();
        match (unsent, timed_out) {
            (true, true) => Error::ErrSendRequestTimeout,
            (true, false) => Error::ErrSendRequestCancelled,
            (false, true) => Error::ErrControlWriteTimeout,
            (false, false) => Error::ErrControlWriteCancelled,
        }
    }
}

impl Drop for ControlWaitGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let _ = self.phase.compare_exchange(
            CONTROL_QUEUED,
            CONTROL_ABANDONED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.cancel.cancel();
    }
}

pub struct Connection {
    control_budget: Option<confirmation::Budget>,
    interrogation_budget: Option<interrogation::Budget>,
    sender: Arc<ArcSwapOption<mpsc::Sender<Request>>>,
    events_tx: broadcast::Sender<SessionEvent>,
    asdu_tx: mpsc::Sender<ReceivedAsdu>,
    asdu_rx: Mutex<Option<mpsc::Receiver<ReceivedAsdu>>>,
    asdu_drops: AtomicU64,
    lifecycle_tx: watch::Sender<ConnectionLifecycle>,
    lifecycle_rx: watch::Receiver<ConnectionLifecycle>,
}

impl Connection {
    /// Wait for the actual local transport write using one absolute deadline.
    /// Queue admission is not success. Expiry/cancel before the writer claims
    /// the request prevents transmission; interruption after that claim discards
    /// the association because the transport may have accepted a frame prefix.
    pub async fn send_control_asdu(
        &self,
        asdu: Asdu,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<TransportWritten, Error> {
        let request = OutboundI::new(asdu, Priority::High)?;
        self.submit_control(request, deadline, cancel.child_token().into())
            .await
    }

    /// A single writer admission gate covers ordinary and correlated controls.
    async fn submit_control(
        &self,
        mut request: OutboundI,
        deadline: Instant,
        cancel: ng_gateway_runtime::cancellation::Cancellation,
    ) -> Result<TransportWritten, Error> {
        if cancel.is_cancelled() {
            return Err(Error::ErrSendRequestCancelled);
        }
        if Instant::now() >= deadline {
            return Err(Error::ErrSendRequestTimeout);
        }
        if !self.is_active().await {
            return Err(Error::ErrNotActive);
        }
        let sender = self
            .sender
            .load_full()
            .ok_or(Error::ErrUseClosedConnection)?;
        let phase = Arc::new(AtomicU8::new(CONTROL_QUEUED));
        let mut guard = ControlWaitGuard {
            cancel,
            phase: Arc::clone(&phase),
            completed: false,
        };
        let (reply, receiver) = oneshot::channel();
        request.control = Some(ControlWrite {
            deadline,
            cancel: guard.cancel.clone(),
            phase,
            reply,
        });
        let deadline = tokio::time::Instant::from_std(deadline);
        tokio::select! {
            biased;
            _ = guard.cancel.cancelled() => return Err(guard.abandon(false)),
            _ = sleep_until(deadline) => return Err(guard.abandon(true)),
            result = sender.send(Request::I(request)) => result.map_err(|_| Error::ErrUseClosedConnection)?,
        }
        tokio::select! {
            biased;
            result = receiver => {
                guard.completed = true;
                result.map_err(|_| Error::ErrUseClosedConnection)?
            },
            _ = guard.cancel.cancelled() => Err(guard.abandon(false)),
            _ = sleep_until(deadline) => Err(guard.abandon(true)),
        }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<SessionEvent> {
        self.events_tx.subscribe()
    }

    pub async fn take_asdu_receiver(&self) -> Option<mpsc::Receiver<ReceivedAsdu>> {
        let mut guard = self.asdu_rx.lock().await;
        guard.take()
    }

    /// Cumulative application-queue loss on this exact association, not point coverage.
    pub fn dropped_asdus(&self) -> u64 {
        self.asdu_drops.load(Ordering::Acquire)
    }

    pub fn lifecycle(&self) -> watch::Receiver<ConnectionLifecycle> {
        self.lifecycle_rx.clone()
    }

    pub fn current_lifecycle(&self) -> ConnectionLifecycle {
        self.lifecycle_rx.borrow().clone()
    }

    pub async fn is_connected(&self) -> bool {
        if let Some(sender) = self.sender.load().as_ref() {
            return !sender.is_closed();
        }
        false
    }

    pub async fn is_active(&self) -> bool {
        self.is_connected().await
            && matches!(
                self.lifecycle_rx.borrow().clone(),
                ConnectionLifecycle::Active
            )
    }

    /// Wait until lifecycle reaches the expected state. Returns false if the
    /// lifecycle channel or association terminates before reaching it.
    pub async fn wait_for_state(&self, expected: ConnectionLifecycle) -> bool {
        if *self.lifecycle_rx.borrow() == expected {
            return true;
        }
        let mut rx = self.lifecycle();
        let reached = match rx
            .wait_for(|state| {
                *state == expected
                    || matches!(
                        state,
                        ConnectionLifecycle::Closed | ConnectionLifecycle::Failed(_)
                    )
            })
            .await
        {
            Ok(state) => *state == expected,
            Err(_) => false,
        };
        reached
    }

    /// Wait until the transport is connected (i.e., sender is available) and
    /// the session has entered at least Handshaking/Inactive/Active.
    /// Returns false if the lifecycle goes to Closed/Failed before that.
    pub async fn wait_for_connection(&self) -> bool {
        if self.is_connected().await {
            return true;
        }
        let mut rx = self.lifecycle();
        rx.wait_for(|s| {
            matches!(
                *s,
                ConnectionLifecycle::Handshaking
                    | ConnectionLifecycle::Inactive
                    | ConnectionLifecycle::Active
                    | ConnectionLifecycle::Closed
                    | ConnectionLifecycle::Failed(_)
            )
        })
        .await
        .map(|s| match *s {
            ConnectionLifecycle::Handshaking
            | ConnectionLifecycle::Inactive
            | ConnectionLifecycle::Active => true,
            ConnectionLifecycle::Closed | ConnectionLifecycle::Failed(_) => false,
            _ => false,
        })
        .unwrap_or(false)
    }

    async fn send(&self, req: Request) -> Result<(), Error> {
        if let Some(sender) = self.sender.load_full() {
            sender
                .send(req)
                .await
                .map_err(|_| Error::ErrUseClosedConnection)
                .map(|_| ())
        } else {
            Err(Error::ErrUseClosedConnection)
        }
    }

    pub async fn send_asdu(&self, asdu: Asdu) -> Result<(), Error> {
        if !self.is_connected().await {
            return Err(Error::ErrUseClosedConnection);
        }
        if !self.is_active().await {
            return Err(Error::ErrNotActive);
        }
        self.send(Request::I(OutboundI::new(asdu, Priority::High)?))
            .await
    }

    pub async fn send_asdu_low_priority(&self, asdu: Asdu) -> Result<(), Error> {
        if !self.is_connected().await {
            return Err(Error::ErrUseClosedConnection);
        }
        if !self.is_active().await {
            return Err(Error::ErrNotActive);
        }
        self.send(Request::I(OutboundI::new(asdu, Priority::Low)?))
            .await
    }

    pub async fn send_start_dt(&self) -> Result<(), Error> {
        if !self.is_connected().await {
            return Err(Error::ErrUseClosedConnection);
        }
        self.send(Request::U(Function::StartActivation)).await
    }

    pub async fn send_stop_dt(&self) -> Result<(), Error> {
        if !self.is_connected().await {
            return Err(Error::ErrUseClosedConnection);
        }
        self.send(Request::U(Function::StopActivation)).await
    }
}

/// Production owns an existing transport; only fault tests may request a lab TCP open.
enum TransportBinding {
    Connected(Transport),
    #[cfg(test)]
    Connect(SocketAddr),
}

pub struct ConnectionTask {
    session: Arc<Connection>,
    inner_cancel: CancellationToken,
    config: ConnectionConfig,
    binding: TransportBinding,
}

impl ConnectionTask {
    /// Clone the internal cancellation token used by the IO driver.
    ///
    /// # Notes
    /// - Calling `cancel()` on the returned token will stop the IO driver task owned by `run/spawn`.
    /// - This is required by the SDK supervision layer to avoid leaking background tasks across reconnect attempts.
    #[inline]
    pub fn cancel_token(&self) -> CancellationToken {
        self.inner_cancel.clone()
    }

    /// Own the real transport loop; completion proves the writer was dropped.
    pub async fn run(self) {
        match self.binding {
            TransportBinding::Connected(stream) => {
                io::run_connection_with_stream(self.session, stream, self.config, self.inner_cancel)
                    .await
            }
            #[cfg(test)]
            TransportBinding::Connect(address) => {
                io::run_connection(self.session, address, self.config, self.inner_cancel).await
            }
        }
    }

    pub fn spawn(self) -> JoinHandle<()> {
        let span = tracing::Span::current();
        tokio::spawn(async move { self.run().await }.instrument(span))
    }

    pub fn cancel(&self) {
        self.inner_cancel.cancel();
    }
}

impl Connection {
    /// Bind queues, native budgets and a single task owner to an already owned transport.
    fn bind(config: ConnectionConfig, binding: TransportBinding) -> (Arc<Self>, ConnectionTask) {
        let (events_tx, _rx) = broadcast::channel::<SessionEvent>(1024);
        let (lifecycle_tx, lifecycle_rx) = watch::channel(ConnectionLifecycle::Idle);
        let (asdu_tx, asdu_rx) = mpsc::channel::<ReceivedAsdu>(1024);
        let sender: Arc<ArcSwapOption<mpsc::Sender<Request>>> = Arc::new(ArcSwapOption::from(None));

        let session = Arc::new(Connection {
            control_budget: confirmation::Budget::new(&config),
            interrogation_budget: interrogation::Budget::new(&config),
            sender,
            events_tx,
            asdu_tx,
            asdu_rx: Mutex::new(Some(asdu_rx)),
            asdu_drops: AtomicU64::new(0),
            lifecycle_tx: lifecycle_tx.clone(),
            lifecycle_rx,
        });
        let event_loop = ConnectionTask {
            session: Arc::clone(&session),
            inner_cancel: CancellationToken::new(),
            config,
            binding,
        };
        (session, event_loop)
    }

    /// Transfer an owned metered transport into exactly one connection/task pair.
    pub fn with_stream(
        config: ConnectionConfig,
        stream: impl Iec104Stream + 'static,
    ) -> (Arc<Self>, ConnectionTask) {
        Self::bind(config, TransportBinding::Connected(Box::new(stream)))
    }
}

/// Only fault-injection tests exercise a task that opens its own unmetered lab socket.
#[cfg(test)]
fn create(socket_addr: SocketAddr, config: ConnectionConfig) -> (Arc<Connection>, ConnectionTask) {
    Connection::bind(config, TransportBinding::Connect(socket_addr))
}

#[cfg(test)]
#[path = "../tests/unit/connection/control.rs"]
mod control_tests;
#[cfg(test)]
#[path = "../tests/unit/connection/interrogation.rs"]
mod interrogation_tests;

#[cfg(test)]
#[path = "../tests/unit/connection/confirmation.rs"]
mod confirmation_tests;
