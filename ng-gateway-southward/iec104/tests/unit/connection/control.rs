use super::{
    state::{ConnectionConfig, ConnectionLifecycle},
    Connection, Error, TransportWritten,
};
use crate::framing::Codec;
use anyhow::{Error as AnyhowError, Result as AnyhowResult};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use ng_proto_iec104::{
    asdu::{
        Address, Asdu, Cause, Error as AsduError, Identifier, Transmission, TypeId,
        VariableStructure,
    },
    command::{Message, Object, OutputMode, Request, Single, Value},
    frame::{Apdu, Function, Kind, Sequence},
    window::{Limits, Window},
};
use std::{
    io::{Error as IoError, Result as StdResult},
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinHandle,
    time::{self, timeout},
};
use tokio_util::{codec::Framed, sync::CancellationToken};

pub(super) fn command(address: u16) -> Result<Asdu, Error> {
    let message = Message::try_from((
        Identifier {
            type_id: TypeId::C_SC_NA_1,
            variable: VariableStructure::try_from((false, 1))?,
            transmission: Transmission {
                test: false,
                negative: false,
                cause: Cause::Activation,
            },
            originator: 0,
            common_address: 1,
        },
        Object {
            address: Address::try_from(u32::from(address))?,
            value: Value::Single(Single::new(true, false, OutputMode::DeviceDefault)),
            time: None,
        },
    ))?;
    Asdu::try_from(Request::try_from(message)?).map_err(Error::OwnedAsdu)
}
pub(super) fn config() -> ConnectionConfig {
    ConnectionConfig {
        k_window: 1,
        w_threshold: 1,
        send_queue_capacity: 2,
        t0_ms: 60_000,
        t1_ms: 60_000,
        t2_ms: 10,
        t3_ms: 60_000,
        ..ConnectionConfig::default()
    }
}
pub(super) async fn frame(peer: &mut Framed<TcpStream, Codec>) -> AnyhowResult<Apdu> {
    timeout(Duration::from_secs(2), peer.next())
        .await?
        .ok_or_else(|| anyhow::anyhow!("peer unexpectedly closed"))?
}
async fn handshake(session: &Connection, peer: &mut Framed<TcpStream, Codec>) -> AnyhowResult<()> {
    assert!(matches!(
        frame(peer).await?.header.kind(),
        Kind::Unnumbered(Function::StartActivation)
    ));
    peer.send(Apdu::unnumbered(Function::StartConfirmation)?)
        .await?;
    assert!(
        timeout(
            Duration::from_secs(2),
            session.wait_for_state(ConnectionLifecycle::Active)
        )
        .await?
    );
    Ok(())
}
pub(super) struct Connected {
    pub(super) session: Arc<Connection>,
    pub(super) peer: Framed<TcpStream, Codec>,
    pub(super) cancel: CancellationToken,
    pub(super) io: JoinHandle<()>,
}

pub(super) async fn connect_socket(
    listener: &TcpListener,
    config: &ConnectionConfig,
) -> AnyhowResult<TcpStream> {
    let stream = timeout(
        Duration::from_millis(config.t0_ms),
        TcpStream::connect(listener.local_addr()?),
    )
    .await??;
    stream.set_nodelay(config.tcp_nodelay)?;
    Ok(stream)
}

impl Connected {
    pub(super) async fn new(settings: ConnectionConfig) -> AnyhowResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let stream = connect_socket(&listener, &settings).await?;
        let (session, event_loop) = Connection::with_stream(settings, stream);
        let cancel = event_loop.cancel_token();
        let io = event_loop.spawn();
        let (socket, _) = timeout(Duration::from_secs(2), listener.accept()).await??;
        let mut peer = Framed::new(socket, Codec);
        handshake(&session, &mut peer).await?;
        Ok(Self {
            session,
            peer,
            cancel,
            io,
        })
    }
    pub(super) async fn write(&self, address: u16) -> Result<TransportWritten, Error> {
        self.session
            .send_control_asdu(
                command(address)?,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new(),
            )
            .await
    }
    pub(super) async fn stop(self) -> AnyhowResult<()> {
        self.cancel.cancel();
        timeout(Duration::from_secs(2), self.io).await??;
        assert!(!self.session.is_connected().await);
        assert_eq!(
            self.session.current_lifecycle(),
            ConnectionLifecycle::Closed
        );
        Ok(())
    }
}

fn assert_command(frame: Apdu, sequence: u16, address: u16) -> AnyhowResult<()> {
    assert!(
        matches!(frame.header.kind(), Kind::Information {send,..} if u16::from(send) == sequence)
    );
    let actual = frame
        .asdu
        .ok_or_else(|| anyhow::anyhow!("I-frame has no ASDU"))?;
    assert_eq!(actual.raw, command(address)?.raw);
    Ok(())
}

/// A completed STARTDT activation waits under t1; t0 cannot extend the confirmation deadline.
#[tokio::test]
async fn startdt_confirmation_uses_t1_and_runtime_joins_on_expiry() -> AnyhowResult<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut settings = config();
    settings.t0_ms = 60_000;
    settings.t1_ms = 80;
    let stream = connect_socket(&listener, &settings).await?;
    let (session, event_loop) = Connection::with_stream(settings, stream);
    let cancel = event_loop.cancel_token();
    let io = event_loop.spawn();
    let outcome = async {
        let (peer, _) = timeout(Duration::from_secs(2), listener.accept()).await??;
        let mut peer = Framed::new(peer, Codec);
        assert!(matches!(
            frame(&mut peer).await?.header.kind(),
            Kind::Unnumbered(Function::StartActivation)
        ));
        assert!(timeout(Duration::from_secs(2), peer.next())
            .await?
            .is_none());
        assert!(!session.wait_for_state(ConnectionLifecycle::Active).await);
        Ok::<_, AnyhowError>(())
    }
    .await;
    cancel.cancel();
    timeout(Duration::from_secs(2), io).await??;
    assert_eq!(session.current_lifecycle(), ConnectionLifecycle::Closed);
    outcome
}

/// Invalid runtime bounds fail before sender publication without panicking or leaving waiters alive.
#[tokio::test]
async fn invalid_runtime_window_and_queue_fail_before_active_publication() -> AnyhowResult<()> {
    for queue in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let socket = TcpStream::connect(address).await?;
        let (mut peer, _) = listener.accept().await?;
        let mut settings = config();
        if queue {
            settings.send_queue_capacity = 0;
        } else {
            settings.k_window = 0;
        }
        let (session, event_loop) = Connection::with_stream(settings, socket);
        let io = event_loop.spawn();
        timeout(Duration::from_secs(2), io).await??;
        assert!(matches!(
            session.current_lifecycle(),
            ConnectionLifecycle::Failed(_)
        ));
        assert!(!session.is_connected().await);
        assert!(
            !timeout(
                Duration::from_secs(2),
                session.wait_for_state(ConnectionLifecycle::Active)
            )
            .await?
        );
        let mut received = Vec::new();
        peer.read_to_end(&mut received).await?;
        assert!(received.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn queued_control_expiry_never_reappears_when_peer_reopens_the_window() -> AnyhowResult<()> {
    let mut connected = Connected::new(config()).await?;
    // The peer deliberately does not send S-ACK or ACT_CON. Local transport flush
    // is real evidence, while the k=1 window prevents the next queued I-frame.
    let written = connected.write(1).await?;
    assert_eq!(written.send_sequence, 0);
    assert_eq!(written.wire_bytes, 16);
    assert_command(frame(&mut connected.peer).await?, 0, 1)?;
    let result = connected
        .session
        .send_control_asdu(
            command(2)?,
            Instant::now() + Duration::from_millis(80),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(result, Err(Error::ErrSendRequestTimeout)));
    connected.peer.send(Apdu::supervisory(1)?).await?;
    assert!(timeout(Duration::from_millis(160), connected.peer.next())
        .await
        .is_err());
    connected.write(3).await?;
    assert_command(frame(&mut connected.peer).await?, 1, 3)?;
    connected.stop().await
}

#[tokio::test]
async fn queued_explicit_cancel_and_dropped_call_never_transmit_later() -> AnyhowResult<()> {
    for drop_caller in [false, true] {
        let mut connected = Connected::new(config()).await?;
        connected.write(1).await?;
        assert_command(frame(&mut connected.peer).await?, 0, 1)?;
        let session = Arc::clone(&connected.session);
        let cancel = CancellationToken::new();
        let operation_cancel = cancel.clone();
        let pending = tokio::spawn(async move {
            session
                .send_control_asdu(
                    command(2)?,
                    Instant::now() + Duration::from_secs(2),
                    operation_cancel,
                )
                .await
        });
        time::sleep(Duration::from_millis(30)).await;
        assert!(
            !pending.is_finished(),
            "queue admission was incorrectly reported as a write"
        );
        if drop_caller {
            pending.abort();
            assert!(matches!(pending.await, Err(error) if error.is_cancelled()));
        } else {
            cancel.cancel();
            assert!(matches!(
                pending.await?,
                Err(Error::ErrSendRequestCancelled)
            ));
        }
        connected.peer.send(Apdu::supervisory(1)?).await?;
        assert!(timeout(Duration::from_millis(150), connected.peer.next())
            .await
            .is_err());
        connected.write(3).await?;
        assert_command(frame(&mut connected.peer).await?, 1, 3)?;
        connected.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn oversized_expired_and_precancelled_requests_never_enter_the_wire_queue() -> AnyhowResult<()>
{
    let mut connected = Connected::new(config()).await?;
    let mut oversized = command(1)?;
    oversized.raw = Bytes::from(vec![0; 256]);
    assert!(matches!(
        connected
            .session
            .send_control_asdu(
                oversized,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new()
            )
            .await,
        Err(Error::ErrFrameTooLarge)
    ));
    for payload in [
        Bytes::from_static(&[1, 0, 0]),
        Bytes::from_static(&[1, 0, 0, 1, 0]),
    ] {
        let mut malformed = command(1)?;
        malformed.raw = payload;
        assert!(matches!(
            connected
                .session
                .send_control_asdu(
                    malformed,
                    Instant::now() + Duration::from_secs(2),
                    CancellationToken::new()
                )
                .await,
            Err(Error::Asdu(AsduError::Payload))
        ));
    }
    assert!(matches!(
        connected
            .session
            .send_control_asdu(command(1)?, Instant::now(), CancellationToken::new())
            .await,
        Err(Error::ErrSendRequestTimeout)
    ));
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        connected
            .session
            .send_control_asdu(
                command(1)?,
                Instant::now() + Duration::from_secs(2),
                cancelled
            )
            .await,
        Err(Error::ErrSendRequestCancelled)
    ));
    connected.write(4).await?;
    assert_command(frame(&mut connected.peer).await?, 0, 4)?;
    connected.stop().await
}

/// Deterministic partial transport writes still reach a real TCP loopback peer.
/// Once the configured prefix is accepted by the socket, remaining writes block.
struct WriteGate {
    remaining: AtomicUsize,
    waiter: Mutex<Option<Waker>>,
    blocked: Notify,
}
impl WriteGate {
    fn new() -> Self {
        Self {
            remaining: AtomicUsize::new(usize::MAX),
            waiter: Mutex::new(None),
            blocked: Notify::new(),
        }
    }
    fn release(&self, bytes: usize) -> StdResult<()> {
        self.remaining.store(bytes, Ordering::Release);
        if let Some(waker) = self
            .waiter
            .lock()
            .map_err(|_| IoError::other("test gate poisoned"))?
            .take()
        {
            waker.wake();
        }
        Ok(())
    }
}
struct GatedTcp {
    socket: TcpStream,
    gate: Arc<WriteGate>,
}

/// A partial U-frame write has the same t1 bound and is discarded without a shutdown flush.
#[tokio::test]
async fn partial_startdt_write_expires_without_late_control_octets() -> AnyhowResult<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let client = TcpStream::connect(address).await?;
    let (mut peer, _) = listener.accept().await?;
    let gate = Arc::new(WriteGate::new());
    gate.release(2)?;
    let mut settings = config();
    settings.t1_ms = 80;
    let (session, event_loop) = Connection::with_stream(
        settings,
        GatedTcp {
            socket: client,
            gate: Arc::clone(&gate),
        },
    );
    let cancel = event_loop.cancel_token();
    let io = event_loop.spawn();
    let outcome = async {
        let mut prefix = [0; 2];
        timeout(Duration::from_secs(2), peer.read_exact(&mut prefix)).await??;
        assert_eq!(prefix, [0x68, 4]);
        timeout(Duration::from_secs(2), gate.blocked.notified()).await?;
        let mut remaining = Vec::new();
        timeout(Duration::from_secs(2), peer.read_to_end(&mut remaining)).await??;
        assert!(
            remaining.is_empty(),
            "abandoned STARTDT must not flush control octets"
        );
        gate.release(usize::MAX)?;
        Ok::<_, AnyhowError>(())
    }
    .await;
    cancel.cancel();
    timeout(Duration::from_secs(2), io).await??;
    assert_eq!(session.current_lifecycle(), ConnectionLifecycle::Closed);
    outcome
}
impl AsyncRead for GatedTcp {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<StdResult<()>> {
        Pin::new(&mut self.socket).poll_read(cx, buffer)
    }
}
impl AsyncWrite for GatedTcp {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<StdResult<usize>> {
        let remaining = self.gate.remaining.load(Ordering::Acquire);
        if remaining == 0 {
            match self.gate.waiter.lock() {
                Ok(mut waiter) => *waiter = Some(cx.waker().clone()),
                Err(_) => return Poll::Ready(Err(IoError::other("test gate poisoned"))),
            }
            self.gate.blocked.notify_one();
            return Poll::Pending;
        }
        let size = remaining.min(bytes.len());
        let result = Pin::new(&mut self.socket).poll_write(cx, &bytes[..size]);
        if let Poll::Ready(Ok(written)) = result {
            if remaining != usize::MAX {
                self.gate.remaining.fetch_sub(written, Ordering::AcqRel);
            }
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn interrupted_partial_control_write_discards_association_without_flushing_old_bytes(
) -> AnyhowResult<()> {
    for explicit_cancel in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let socket = TcpStream::connect(address).await?;
        let (peer, _) = listener.accept().await?;
        let gate = Arc::new(WriteGate::new());
        let (session, event_loop) = Connection::with_stream(
            config(),
            GatedTcp {
                socket,
                gate: Arc::clone(&gate),
            },
        );
        let io = event_loop.spawn();
        let mut peer = Framed::new(peer, Codec);
        handshake(&session, &mut peer).await?;
        gate.release(2)?;
        let call_session = Arc::clone(&session);
        let cancel = CancellationToken::new();
        let call_cancel = cancel.clone();
        let request = tokio::spawn(async move {
            call_session
                .send_control_asdu(
                    command(9)?,
                    Instant::now() + Duration::from_millis(120),
                    call_cancel,
                )
                .await
        });
        timeout(Duration::from_secs(2), gate.blocked.notified()).await?;
        if explicit_cancel {
            cancel.cancel();
        }
        let result = timeout(Duration::from_secs(2), request).await??;
        if explicit_cancel {
            assert!(matches!(result, Err(Error::ErrControlWriteCancelled)));
        } else {
            assert!(matches!(result, Err(Error::ErrControlWriteTimeout)));
        }
        // The returned task now owns the actual IO loop; joining it is the proof
        // that no detached writer can flush the remaining command afterwards.
        timeout(Duration::from_secs(2), io).await??;
        assert_eq!(session.current_lifecycle(), ConnectionLifecycle::Closed);
        gate.release(usize::MAX)?;
        let mut peer = peer.into_inner();
        let mut bytes = Vec::new();
        timeout(Duration::from_secs(2), peer.read_to_end(&mut bytes)).await??;
        assert_eq!(bytes, [0x68, 14]);
        assert!(matches!(
            session
                .send_control_asdu(
                    command(10)?,
                    Instant::now() + Duration::from_secs(1),
                    CancellationToken::new()
                )
                .await,
            Err(Error::ErrNotActive)
        ));
    }
    Ok(())
}

#[tokio::test]
async fn byte_and_backlog_limits_reject_with_no_sequence_or_wire_side_effect() -> AnyhowResult<()> {
    for count_limit in [false, true] {
        let mut settings = config();
        if count_limit {
            settings.send_queue_capacity = 1;
        } else {
            settings.k_window = 2;
            settings.max_pending_asdu_bytes = 16;
        }
        let mut connected = Connected::new(settings).await?;
        connected.write(1).await?;
        assert_command(frame(&mut connected.peer).await?, 0, 1)?;
        let cancel = CancellationToken::new();
        let pending = if count_limit {
            let session = Arc::clone(&connected.session);
            let operation_cancel = cancel.clone();
            Some(tokio::spawn(async move {
                session
                    .send_control_asdu(
                        command(2)?,
                        Instant::now() + Duration::from_secs(2),
                        operation_cancel,
                    )
                    .await
            }))
        } else {
            None
        };
        if pending.is_some() {
            time::sleep(Duration::from_millis(20)).await;
        }
        let rejected = timeout(Duration::from_secs(1), connected.write(3)).await?;
        assert!(matches!(rejected, Err(Error::ErrControlQueueFull)));
        if let Some(pending) = pending {
            cancel.cancel();
            assert!(matches!(
                pending.await?,
                Err(Error::ErrSendRequestCancelled)
            ));
        }
        connected.peer.send(Apdu::supervisory(1)?).await?;
        connected
            .peer
            .send(Apdu::unnumbered(Function::TestActivation)?)
            .await?;
        assert!(matches!(
            frame(&mut connected.peer).await?.header.kind(),
            Kind::Unnumbered(Function::TestConfirmation)
        ));
        connected.write(4).await?;
        assert_command(frame(&mut connected.peer).await?, 1, 4)?;
        connected.stop().await?;
    }
    Ok(())
}

#[test]
fn t1_expiry_never_fabricates_acknowledgement_or_releases_pending_bytes() -> AnyhowResult<()> {
    let zero = Sequence::try_from(0)?;
    let mut state = Window::new(
        Limits {
            maximum_pending: 1,
            maximum_bytes: 1024,
            receive_threshold: 1,
            acknowledgement_timeout: Duration::from_millis(80),
            receive_delay: Duration::from_millis(10),
        },
        zero,
        zero,
        Duration::ZERO,
    )?;
    state.written(zero, 16, Duration::ZERO)?;
    assert_eq!(state.expired(Duration::from_secs(1))?, Some(zero));
    assert_eq!(state.pending_count(), 1);
    assert_eq!(state.pending_bytes(), 16);
    assert_eq!(state.available_slots(), 0);
    state.acknowledge(Sequence::try_from(1)?)?;
    assert_eq!(state.pending_bytes(), 0);
    assert_eq!(state.pending_count(), 0);
    Ok(())
}

#[tokio::test]
async fn t1_expiry_closes_tcp_before_a_second_unacknowledged_command_can_send() -> AnyhowResult<()>
{
    let mut settings = config();
    settings.t1_ms = 80;
    let mut connected = Connected::new(settings).await?;
    connected.write(1).await?;
    assert_command(frame(&mut connected.peer).await?, 0, 1)?;
    let result = connected.write(2).await;
    assert!(matches!(
        result,
        Err(Error::ErrControlNotSent)
            | Err(Error::ErrUseClosedConnection)
            | Err(Error::ErrNotActive)
    ));
    assert!(timeout(Duration::from_secs(2), connected.peer.next())
        .await?
        .is_none());
    connected.stop().await?;
    Ok(())
}
