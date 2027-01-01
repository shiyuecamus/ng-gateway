use super::{
    io::{register_inflight_request, run_connection_with_stream},
    window::{Class, Window},
    write_report::WriteBatchResult,
    Connection, ConnectionConfig, ConnectionLifecycle, SessionRequest,
};
use crate::{
    control,
    error::Error,
    framing::Codec,
    handle::S7Handle,
    types::{CpuType, S7Channel, S7ChannelConfig, TsapConfig},
};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    control::ControlOutcome,
    southward::{
        model::ConnectionPolicy,
        supervised::SouthwardHandle,
        types::{CollectionType, ReportType, Status},
    },
};
use ng_proto_s7::{
    address::Address, error::Error as S7Error, pdu::Pdu, planner::ReadBatch,
    transaction::Transactions, value::Value,
};
use std::{
    collections::HashMap,
    error::Error as StdError,
    io::Result as StdResult,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
    thread,
    time::{Duration, Instant},
};
use tokio::{
    io::{self as tokio_io, AsyncRead, AsyncReadExt, AsyncWrite, DuplexStream, ReadBuf},
    sync::oneshot,
    time,
};
use tokio_util::{codec::Framed, sync::CancellationToken};

type TestResult<T = ()> = Result<T, Box<dyn StdError + Send + Sync>>;

/// Fault harness emulating scheduler preemption between successful partial writes.
struct PreemptedWrites {
    inner: DuplexStream,
    active: Arc<AtomicBool>,
}

impl AsyncRead for PreemptedWrites {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<StdResult<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buffer)
    }
}

impl AsyncWrite for PreemptedWrites {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<StdResult<usize>> {
        if !self.active.load(Ordering::Relaxed) {
            return Pin::new(&mut self.inner).poll_write(cx, bytes);
        }
        let result = Pin::new(&mut self.inner).poll_write(cx, &bytes[..bytes.len().min(1)]);
        if matches!(result, Poll::Ready(Ok(count)) if count > 0) {
            thread::sleep(Duration::from_millis(15));
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn a_blocked_second_send_cannot_block_the_first_application_response() -> TestResult {
    let config = Arc::new(ConnectionConfig {
        preferred_amq_caller: Some(2),
        ..ConnectionConfig::default()
    });
    let cancel = CancellationToken::new();
    let session = Connection::new(Arc::clone(&config), cancel.clone());
    let (stream, peer) = tokio_io::duplex(1);
    let mut peer = Framed::new(peer, Codec::default());
    let mut lifecycle = session.lifecycle();
    let runner = tokio::spawn(run_connection_with_stream(
        Arc::clone(&session),
        Box::new(stream),
        config,
        cancel.clone(),
    ));
    handshake(&mut peer).await?;
    lifecycle
        .wait_for(|state| *state == ConnectionLifecycle::Active)
        .await?;
    let address: Address = "DB1.W0".parse()?;
    let first = session.prepare_write_addresses_typed(&[(&address, Value::Word(1))])?;
    let first = tokio::spawn({
        let session = Arc::clone(&session);
        async move {
            session
                .send_prepared_writes(
                    first,
                    Instant::now() + Duration::from_secs(2),
                    CancellationToken::new(),
                )
                .await
        }
    });
    let raw = peer.next().await.ok_or("missing first job")??;
    let reference = Pdu::try_from(&raw[7..])?.reference();
    let second = session.prepare_write_addresses_typed(&[(&address, Value::Word(2))])?;
    let second = tokio::spawn({
        let session = Arc::clone(&session);
        async move {
            session
                .send_prepared_writes(
                    second,
                    Instant::now() + Duration::from_secs(2),
                    CancellationToken::new(),
                )
                .await
        }
    });
    let mut first_byte = [0];
    time::timeout(
        Duration::from_millis(200),
        peer.get_mut().read_exact(&mut first_byte),
    )
    .await??;
    assert_eq!(first_byte, [3]);
    let sent_response = time::timeout(
        Duration::from_millis(150),
        peer.send(ack_bytes(reference, &[5, 1], &[0xff])),
    )
    .await;
    let first_result = if sent_response.is_ok() {
        Some(time::timeout(Duration::from_millis(150), first).await??)
    } else {
        None
    };
    cancel.cancel();
    time::timeout(Duration::from_secs(1), runner).await??;
    second.await?;
    assert!(
        sent_response.is_ok(),
        "outbound backpressure blocked inbound application acknowledgement"
    );
    let result = first_result.ok_or("first application response was lost")?;
    assert!(matches!(
        control::outcome(result)?,
        ControlOutcome::ServiceAccepted { .. }
    ));
    Ok(())
}

#[tokio::test]
async fn preemption_between_ready_writes_cannot_send_bytes_after_the_original_deadline(
) -> TestResult {
    let config = Arc::new(ConnectionConfig::default());
    let cancel = CancellationToken::new();
    let session = Connection::new(Arc::clone(&config), cancel.clone());
    let (stream, peer) = tokio_io::duplex(4096);
    let active = Arc::new(AtomicBool::new(false));
    let stream = PreemptedWrites {
        inner: stream,
        active: Arc::clone(&active),
    };
    let mut peer = Framed::new(peer, Codec::default());
    let mut lifecycle = session.lifecycle();
    let runner = tokio::spawn(run_connection_with_stream(
        Arc::clone(&session),
        Box::new(stream),
        config,
        cancel.clone(),
    ));
    handshake(&mut peer).await?;
    lifecycle
        .wait_for(|state| *state == ConnectionLifecycle::Active)
        .await?;
    let address: Address = "DB1.W0".parse()?;
    let writes = session.prepare_write_addresses_typed(&[(&address, Value::Word(1))])?;
    active.store(true, Ordering::Relaxed);
    let report = session
        .send_prepared_writes(
            writes,
            Instant::now() + Duration::from_millis(10),
            CancellationToken::new(),
        )
        .await;
    cancel.cancel();
    time::timeout(Duration::from_secs(1), runner).await??;
    let mut actual = Vec::new();
    peer.into_inner().read_to_end(&mut actual).await?;
    assert!(matches!(
        report.batches[0],
        WriteBatchResult::Indeterminate { .. }
    ));
    assert_eq!(actual, vec![3], "the timer wrapper polled a buffered send after deadline instead of fencing every actual write");
    Ok(())
}

/// Independent test fixture; no production request/response builder is used.
fn ack_bytes(reference: u16, parameters: &[u8], data: &[u8]) -> Bytes {
    let mut raw = vec![3, 0, 0, 0, 2, 0xf0, 0x80, 0x32, 3, 0, 0];
    raw.extend_from_slice(&reference.to_be_bytes());
    raw.extend_from_slice(&(parameters.len() as u16).to_be_bytes());
    raw.extend_from_slice(&(data.len() as u16).to_be_bytes());
    raw.extend_from_slice(&[0, 0]);
    raw.extend_from_slice(parameters);
    raw.extend_from_slice(data);
    let length = raw.len() as u16;
    raw[2..4].copy_from_slice(&length.to_be_bytes());
    Bytes::from(raw)
}

/// Observe original request identities while replying with independent class-0/S7 bytes.
async fn handshake(peer: &mut Framed<DuplexStream, Codec>) -> TestResult {
    let request = peer.next().await.ok_or("missing COTP request")??;
    assert_eq!(request[5] & 0xf0, 0xe0);
    let mut confirmation = request.to_vec();
    confirmation[5] = 0xd0;
    confirmation[6..8].copy_from_slice(&request[8..10]);
    confirmation[8..10].copy_from_slice(&[0, 1]);
    peer.send(Bytes::from(confirmation)).await?;
    let request = peer.next().await.ok_or("missing S7 setup")??;
    let pdu = Pdu::try_from(&request[7..])?;
    peer.send(ack_bytes(pdu.reference(), pdu.parameters(), &[]))
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_negative_write_item_is_rejected_and_stops_remaining_prepared_frames() -> TestResult {
    let config = Arc::new(ConnectionConfig::default());
    let cancel = CancellationToken::new();
    let session = Connection::new(Arc::clone(&config), cancel.clone());
    let (transport, peer) = tokio_io::duplex(2048);
    let mut peer = Framed::new(peer, Codec::default());
    let mut lifecycle = session.lifecycle();
    let runner = tokio::spawn(run_connection_with_stream(
        Arc::clone(&session),
        Box::new(transport),
        config,
        cancel.clone(),
    ));
    handshake(&mut peer).await?;
    lifecycle
        .wait_for(|state| *state == ConnectionLifecycle::Active)
        .await?;
    let address = "DB1.W0".parse::<Address>()?;
    let mut prepared = session.prepare_write_addresses_typed(&[(&address, Value::Word(1))])?;
    prepared.extend(session.prepare_write_addresses_typed(&[(&address, Value::Word(2))])?);
    let operation = tokio::spawn({
        let session = Arc::clone(&session);
        async move {
            session
                .send_prepared_writes(
                    prepared,
                    Instant::now() + Duration::from_secs(2),
                    CancellationToken::new(),
                )
                .await
        }
    });
    let message = peer.next().await.ok_or("missing write request")??;
    let request = Pdu::try_from(&message[7..])?;
    peer.send(ack_bytes(request.reference(), &[5, 1], &[5]))
        .await?;
    let report = operation.await?;
    assert!(
        matches!(&report.batches[0], WriteBatchResult::Acknowledged { return_codes } if return_codes == &[0x05])
    );
    assert!(matches!(
        &report.batches[1],
        WriteBatchResult::NotAttempted { item_count: 1 }
    ));
    assert!(matches!(
        control::outcome(report)?,
        ControlOutcome::ProtocolRejected { .. }
    ));
    assert!(time::timeout(Duration::from_millis(30), peer.next())
        .await
        .is_err());
    cancel.cancel();
    runner.await?;
    Ok(())
}

#[tokio::test]
async fn a_partial_send_expiring_drops_the_stream_instead_of_flushing_later() -> TestResult {
    let config = Arc::new(ConnectionConfig::default());
    let cancel = CancellationToken::new();
    let session = Connection::new(Arc::clone(&config), cancel.clone());
    let (transport, peer) = tokio_io::duplex(1);
    let mut peer = Framed::new(peer, Codec::default());
    let mut lifecycle = session.lifecycle();
    let runner = tokio::spawn(run_connection_with_stream(
        Arc::clone(&session),
        Box::new(transport),
        config,
        cancel,
    ));
    handshake(&mut peer).await?;
    lifecycle
        .wait_for(|state| *state == ConnectionLifecycle::Active)
        .await?;
    let address = "DB1.W0".parse::<Address>()?;
    let prepared = session.prepare_write_addresses_typed(&[(&address, Value::Word(1))])?;
    let report = session
        .send_prepared_writes(
            prepared,
            Instant::now() + Duration::from_millis(100),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(
        &report.batches[0],
        WriteBatchResult::Indeterminate { .. }
    ));
    runner.await?;
    let mut bytes = Vec::new();
    peer.into_inner().read_to_end(&mut bytes).await?;
    assert_eq!(
        bytes,
        vec![0x03],
        "no buffered COTP/S7 remainder may be flushed after expiry"
    );
    Ok(())
}

#[tokio::test]
async fn queued_expiry_does_not_register_an_inflight_write() -> TestResult {
    let permit = Window::new(1, 1)
        .acquire(Class::Control, Instant::now() + Duration::from_secs(5))
        .await?;
    let (reply, result) = oneshot::channel();
    let request = SessionRequest {
        payload: Bytes::from_static(&[0x32, 1, 0, 0, 0, 1, 0, 0, 0, 0]),
        deadline: Instant::now() - Duration::from_millis(1),
        cancel: CancellationToken::new().into(),
        response_tx: reply,
        permit,
    };
    let mut inflight = HashMap::new();
    let mut transactions = Transactions::new(1, 960)?;
    assert!(register_inflight_request(
        request,
        &mut transactions,
        &mut inflight,
        &AtomicUsize::new(0)
    )
    .is_none());
    assert!(matches!(
        result.await?,
        Err(Error::NotDispatched(S7Error::Deadline {
            operation: "queued request admission"
        }))
    ));
    assert!(inflight.is_empty() && transactions.deadline().is_none());
    Ok(())
}

async fn reply_write(peer: &mut Framed<DuplexStream, Codec>, codes: &'static [u8]) -> TestResult {
    let message = peer.next().await.ok_or("missing write request")??;
    let request = Pdu::try_from(&message[7..])?;
    let count = u8::try_from(codes.len())?;
    peer.send(ack_bytes(request.reference(), &[5, count], codes))
        .await?;
    Ok(())
}

#[tokio::test]
async fn mixed_items_in_one_frame_preserve_both_codes_and_never_send_the_next_frame() -> TestResult
{
    let config = Arc::new(ConnectionConfig::default());
    let cancel = CancellationToken::new();
    let session = Connection::new(Arc::clone(&config), cancel.clone());
    let (transport, peer) = tokio_io::duplex(2048);
    let mut peer = Framed::new(peer, Codec::default());
    let mut lifecycle = session.lifecycle();
    let runner = tokio::spawn(run_connection_with_stream(
        Arc::clone(&session),
        Box::new(transport),
        config,
        cancel.clone(),
    ));
    handshake(&mut peer).await?;
    lifecycle
        .wait_for(|state| *state == ConnectionLifecycle::Active)
        .await?;
    let first = "DB1.W0".parse::<Address>()?;
    let second = "DB1.W4".parse::<Address>()?;
    let mut prepared = session
        .prepare_write_addresses_typed(&[(&first, Value::Word(1)), (&second, Value::Word(2))])?;
    assert_eq!(prepared.len(), 1);
    prepared.extend(session.prepare_write_addresses_typed(&[(&first, Value::Word(3))])?);
    let bound = control::completion_bound(&prepared);
    let operation = tokio::spawn({
        let session = Arc::clone(&session);
        async move {
            session
                .send_prepared_writes(
                    prepared,
                    Instant::now() + Duration::from_secs(2),
                    CancellationToken::new(),
                )
                .await
        }
    });
    reply_write(&mut peer, &[0xff, 0x05]).await?;
    let outcome = control::outcome(operation.await?)?;
    let ControlOutcome::PartialServiceAcceptance { evidence } = outcome else {
        return Err("mixed item codes lost".into());
    };
    assert_eq!(evidence["acceptedItems"], 1);
    assert_eq!(evidence["rejectedItems"], 1);
    assert_eq!(evidence["notAttemptedItems"], 1);
    assert!(serde_json::to_vec(&evidence)?.len() <= serde_json::to_vec(&bound)?.len());
    assert!(time::timeout(Duration::from_millis(20), peer.next())
        .await
        .is_err());
    cancel.cancel();
    runner.await?;
    Ok(())
}

#[tokio::test]
async fn later_rejection_or_missing_response_retains_earlier_acceptance() -> TestResult {
    for reject in [true, false] {
        let config = Arc::new(ConnectionConfig::default());
        let cancel = CancellationToken::new();
        let session = Connection::new(Arc::clone(&config), cancel.clone());
        let (transport, peer) = tokio_io::duplex(2048);
        let mut peer = Framed::new(peer, Codec::default());
        let mut lifecycle = session.lifecycle();
        let runner = tokio::spawn(run_connection_with_stream(
            Arc::clone(&session),
            Box::new(transport),
            config,
            cancel.clone(),
        ));
        handshake(&mut peer).await?;
        lifecycle
            .wait_for(|state| *state == ConnectionLifecycle::Active)
            .await?;
        let address = "DB1.W0".parse::<Address>()?;
        let mut prepared = Vec::new();
        for value in 1..=3 {
            prepared
                .extend(session.prepare_write_addresses_typed(&[(&address, Value::Word(value))])?);
        }
        let bound = control::completion_bound(&prepared);
        let operation = tokio::spawn({
            let session = Arc::clone(&session);
            async move {
                session
                    .send_prepared_writes(
                        prepared,
                        Instant::now() + Duration::from_millis(150),
                        CancellationToken::new(),
                    )
                    .await
            }
        });
        reply_write(&mut peer, &[0xff]).await?;
        if reject {
            reply_write(&mut peer, &[0x05]).await?;
        } else {
            peer.next().await.ok_or("missing second write")??;
        }
        let outcome = control::outcome(operation.await?)?;
        let evidence = match outcome {
            ControlOutcome::PartialServiceAcceptance { evidence } if reject => evidence,
            ControlOutcome::Indeterminate {
                evidence: Some(evidence),
                ..
            } if !reject => evidence,
            _ => return Err("incorrect aggregate certainty".into()),
        };
        assert_eq!(evidence["acceptedItems"], 1);
        assert_eq!(evidence["notAttemptedItems"], 1);
        assert_eq!(evidence["indeterminateItems"], usize::from(!reject));
        assert!(serde_json::to_vec(&evidence)?.len() <= serde_json::to_vec(&bound)?.len());
        cancel.cancel();
        runner.await?;
    }
    Ok(())
}

/// Cancelling a queued request proves no I/O without claiming its future deadline elapsed.
#[tokio::test]
async fn queued_cancellation_is_unsent_and_distinct_from_deadline_expiry() -> TestResult {
    let window = Window::new(1, 1);
    let permit = window
        .acquire(Class::Control, Instant::now() + Duration::from_secs(5))
        .await?;
    let (reply, result) = oneshot::channel();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let deadline = Instant::now() + Duration::from_secs(60);
    let request = SessionRequest {
        payload: Bytes::from_static(&[0x32, 1, 0, 0, 0, 1, 0, 0, 0, 0]),
        deadline,
        cancel: cancelled.into(),
        response_tx: reply,
        permit,
    };
    let mut inflight = HashMap::new();
    let mut transactions = Transactions::new(1, 960)?;
    assert!(register_inflight_request(
        request,
        &mut transactions,
        &mut inflight,
        &AtomicUsize::new(0)
    )
    .is_none());
    assert!(matches!(
        result.await?,
        Err(Error::ErrRequestCancelledBeforeDispatch)
    ));
    assert!(Instant::now() < deadline);
    assert!(inflight.is_empty() && transactions.deadline().is_none());
    assert_eq!(window.available(), 1);
    Ok(())
}

/// A fully sent request stays Unknown on caller cancellation and retains native ownership until join.
#[tokio::test]
async fn cancelling_a_sent_write_does_not_fabricate_deadline_expiry_or_replay() -> TestResult {
    let config = Arc::new(ConnectionConfig::default());
    let owner_cancel = CancellationToken::new();
    let session = Connection::new(Arc::clone(&config), owner_cancel.clone());
    let (stream, peer) = tokio_io::duplex(4096);
    let mut peer = Framed::new(peer, Codec::default());
    let mut lifecycle = session.lifecycle();
    let runner = tokio::spawn(run_connection_with_stream(
        Arc::clone(&session),
        Box::new(stream),
        config,
        owner_cancel.clone(),
    ));
    handshake(&mut peer).await?;
    lifecycle
        .wait_for(|state| *state == ConnectionLifecycle::Active)
        .await?;
    let address: Address = "DB1.W0".parse()?;
    let prepared = session.prepare_write_addresses_typed(&[(&address, Value::Word(1))])?;
    let caller_cancel = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    let operation = tokio::spawn({
        let session = Arc::clone(&session);
        let caller_cancel = caller_cancel.clone();
        async move {
            session
                .send_prepared_writes(prepared, deadline, caller_cancel)
                .await
        }
    });
    let raw = peer.next().await.ok_or("missing original native write")??;
    assert_eq!(Pdu::try_from(&raw[7..])?.parameters().first(), Some(&5));
    caller_cancel.cancel();
    let report = operation.await?;
    assert!(Instant::now() < deadline);
    assert!(matches!(
        report.batches.as_slice(),
        [WriteBatchResult::Indeterminate { item_count: 1, reason }] if reason == "S7 request cancelled"
    ));
    assert!(matches!(
        control::outcome(report)?,
        ControlOutcome::Indeterminate { .. }
    ));
    assert_eq!(session.inflight_gauge.load(Ordering::Relaxed), 1);
    assert!(time::timeout(Duration::from_millis(30), peer.next())
        .await
        .is_err());
    owner_cancel.cancel();
    runner.await?;
    assert_eq!(session.inflight_gauge.load(Ordering::Relaxed), 0);
    Ok(())
}

/// Actual prepared jobs cancelled or expired before request creation prove zero wire and preserve recovery.
#[tokio::test]
async fn unsent_prepared_jobs_return_not_sent_without_consuming_wire_identity_or_permits(
) -> TestResult {
    let config = Arc::new(ConnectionConfig::default());
    let owner_cancel = CancellationToken::new();
    let session = Connection::new(Arc::clone(&config), owner_cancel.clone());
    let (stream, peer) = tokio_io::duplex(4096);
    let mut peer = Framed::new(peer, Codec::default());
    let mut lifecycle = session.lifecycle();
    let runner = tokio::spawn(run_connection_with_stream(
        Arc::clone(&session),
        Box::new(stream),
        config,
        owner_cancel.clone(),
    ));
    handshake(&mut peer).await?;
    lifecycle
        .wait_for(|state| *state == ConnectionLifecycle::Active)
        .await?;
    let first: Address = "DB1.W0".parse()?;
    let second: Address = "DB1.W2".parse()?;
    for expired in [false, true] {
        let prepared = session.prepare_write_addresses_typed(&[
            (&first, Value::Word(1)),
            (&second, Value::Word(2)),
        ])?;
        let caller = CancellationToken::new();
        let deadline = if expired {
            Instant::now() - Duration::from_millis(1)
        } else {
            caller.cancel();
            Instant::now() + Duration::from_secs(60)
        };
        let report = session
            .send_prepared_writes(prepared, deadline, caller)
            .await;
        let ControlOutcome::NotSent { evidence, .. } = control::outcome(report)? else {
            return Err("native producer zero-send proof lost its SDK result".into());
        };
        assert_eq!(evidence["notAttemptedItems"], 2);
        assert_eq!(evidence["acceptedItems"], 0);
        assert_eq!(evidence["indeterminateItems"], 0);
        assert_eq!(session.inflight_gauge.load(Ordering::Relaxed), 0);
        assert!(time::timeout(Duration::from_millis(30), peer.next())
            .await
            .is_err());
    }
    let prepared = session.prepare_write_addresses_typed(&[(&first, Value::Word(3))])?;
    let response = async {
        let raw = peer
            .next()
            .await
            .ok_or("missing recovered native write")??;
        let request = Pdu::try_from(&raw[7..])?;
        assert_eq!(
            request.reference(),
            1,
            "unsent work must not consume a native reference"
        );
        peer.send(ack_bytes(request.reference(), &[5, 1], &[0xff]))
            .await?;
        Ok::<_, Box<dyn StdError + Send + Sync>>(())
    };
    let (report, replied) = tokio::join!(
        session.send_prepared_writes(
            prepared,
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new()
        ),
        response,
    );
    replied?;
    assert!(matches!(
        control::outcome(report)?,
        ControlOutcome::ServiceAccepted { .. }
    ));
    assert_eq!(session.inflight_gauge.load(Ordering::Relaxed), 0);
    owner_cancel.cancel();
    runner.await?;
    Ok(())
}

/// Permit wait cancellation/expiry never commits a native job or consumes its identity.
#[tokio::test]
async fn permit_wait_refusals_are_not_sent_and_the_original_association_recovers() -> TestResult {
    let config = Arc::new(ConnectionConfig::default());
    let owner_cancel = CancellationToken::new();
    let session = Connection::new(Arc::clone(&config), owner_cancel.clone());
    let (stream, peer) = tokio_io::duplex(4096);
    let mut peer = Framed::new(peer, Codec::default());
    let mut lifecycle = session.lifecycle();
    let runner = tokio::spawn(run_connection_with_stream(
        Arc::clone(&session),
        Box::new(stream),
        config,
        owner_cancel.clone(),
    ));
    handshake(&mut peer).await?;
    lifecycle
        .wait_for(|state| *state == ConnectionLifecycle::Active)
        .await?;
    let window = session
        .window
        .load_full()
        .ok_or("missing native AMQ window")?;
    let available = window.available();
    let mut occupied = Vec::with_capacity(available);
    for _ in 0..available {
        occupied.push(
            window
                .acquire(Class::Read, Instant::now() + Duration::from_secs(5))
                .await?,
        );
    }
    let address: Address = "DB1.W0".parse()?;
    for expires in [false, true] {
        let prepared = session.prepare_write_addresses_typed(&[(&address, Value::Word(1))])?;
        let caller = CancellationToken::new();
        let deadline = Instant::now()
            + if expires {
                Duration::from_millis(80)
            } else {
                Duration::from_secs(2)
            };
        let mut operation =
            Box::pin(session.send_prepared_writes(prepared, deadline, caller.clone()));
        assert!(time::timeout(Duration::from_millis(20), &mut operation)
            .await
            .is_err());
        if !expires {
            caller.cancel();
        }
        let ControlOutcome::NotSent { evidence, .. } = control::outcome(operation.await)? else {
            return Err("permit wait refusal lost its zero-send proof".into());
        };
        assert_eq!(evidence["notAttemptedItems"], 1);
        assert_eq!(evidence["indeterminateItems"], 0);
        assert_eq!(session.inflight_gauge.load(Ordering::Relaxed), 0);
        assert_eq!(window.available(), 0);
        assert!(time::timeout(Duration::from_millis(20), peer.next())
            .await
            .is_err());
    }
    drop(occupied);
    assert_eq!(window.available(), available);
    let prepared = session.prepare_write_addresses_typed(&[(&address, Value::Word(3))])?;
    let reply = async {
        let raw = peer.next().await.ok_or("missing recovered request")??;
        let request = Pdu::try_from(&raw[7..])?;
        assert_eq!(request.reference(), 1);
        peer.send(ack_bytes(request.reference(), &[5, 1], &[0xff]))
            .await?;
        Ok::<_, Box<dyn StdError + Send + Sync>>(())
    };
    let (report, replied) = tokio::join!(
        session.send_prepared_writes(
            prepared,
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new()
        ),
        reply,
    );
    replied?;
    assert!(matches!(
        control::outcome(report)?,
        ControlOutcome::ServiceAccepted { .. }
    ));
    assert_eq!(window.available(), available);
    window.close();
    let prepared = session.prepare_write_addresses_typed(&[(&address, Value::Word(4))])?;
    assert!(matches!(
        control::outcome(
            session
                .send_prepared_writes(
                    prepared,
                    Instant::now() + Duration::from_secs(2),
                    CancellationToken::new()
                )
                .await
        )?,
        ControlOutcome::NotSent { .. }
    ));
    assert!(time::timeout(Duration::from_millis(20), peer.next())
        .await
        .is_err());
    owner_cancel.cancel();
    runner.await?;
    assert_eq!(session.inflight_gauge.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn session_capabilities_publish_negotiated_setup_and_clear_on_disconnect() -> TestResult {
    let channel = Arc::new(S7Channel {
        id: 1,
        name: "s7-cap".into(),
        driver_id: 1,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Change,
        period: Some(1000),
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        config: S7ChannelConfig {
            cpu: CpuType::S71200,
            host: "127.0.0.1".into(),
            port: 102,
            tsap: TsapConfig::RackSlot { rack: 0, slot: 1 },
            preferred_pdu_size: Some(480),
            preferred_amq_caller: Some(2),
            preferred_amq_callee: Some(2),
        },
    });
    let handle = S7Handle::new(channel);
    assert!(handle.session_capabilities().is_none());

    let config = Arc::new(ConnectionConfig {
        preferred_pdu_size: Some(480),
        preferred_amq_caller: Some(2),
        preferred_amq_callee: Some(2),
        ..ConnectionConfig::default()
    });
    let cancel = CancellationToken::new();
    let session = Connection::new(Arc::clone(&config), cancel.clone());
    handle.attach_session(Arc::clone(&session));
    assert!(
        handle.session_capabilities().is_none(),
        "capabilities must remain None before S7 SetupCommunication handshake completes"
    );

    let (stream, peer) = tokio_io::duplex(4096);
    let mut peer = Framed::new(peer, Codec::default());
    let mut lifecycle = session.lifecycle();
    let runner = tokio::spawn(run_connection_with_stream(
        Arc::clone(&session),
        Box::new(stream),
        config,
        cancel.clone(),
    ));
    handshake(&mut peer).await?;
    lifecycle
        .wait_for(|state| *state == ConnectionLifecycle::Active)
        .await?;

    let negotiated = handle
        .session_capabilities()
        .ok_or("capabilities missing after S7 handshake")?;
    assert_eq!(negotiated.pdu_bytes, 480);
    assert_eq!(negotiated.max_in_flight_requests, 2);
    assert_eq!(negotiated.max_items_per_request, 20);

    cancel.cancel();
    runner.await?;
    assert!(
        handle.session_capabilities().is_none(),
        "capabilities must clear once S7 connection exits"
    );
    Ok(())
}

/// The host pays for every logical projection, but an alias must not
/// reserve a second physical transfer, result or fragment list.
#[tokio::test]
async fn admitted_aliases_share_wire_storage_but_keep_every_logical_ordinal() -> TestResult {
    let (stream, peer) = tokio_io::duplex(4096);
    let (session, owner) = Connection::with_stream(Arc::new(ConnectionConfig::default()), stream);
    let owner = owner.spawn();
    let mut peer = Framed::new(peer, Codec::default());
    handshake(&mut peer).await?;
    assert!(time::timeout(Duration::from_secs(3), session.wait_for_active()).await?);
    let left: Address = "DB1.W3500".parse()?;
    let right: Address = "DB1.W3520".parse()?;
    let addresses = [&right, &left].repeat(50_000);
    let budget = ByteBudget::try_new(64 * 1024 * 1024)?;
    let baseline = budget.used_bytes();
    {
        let mut lease = ByteLease::new(budget.clone());
        let (plan, frames) = session.compile_read_plan(&addresses, &mut lease)?;
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0][10..12], [4, 2]);
        assert_eq!(plan.batches[0].len(), 2);
        assert!(lease.bytes() >= plan.retained_heap_bytes());
        assert_eq!(budget.used_bytes(), baseline + lease.bytes());
        let response =
            Bytes::from_static(&[0xff, 4, 0, 16, 0x12, 0x34, 0xff, 4, 0, 16, 0x56, 0x78]);
        let samples = plan.merge_typed(&[ReadBatch::Payload(response)], |item, _| item);
        assert_eq!(samples.iter().len(), addresses.len());
        for (i, sample) in samples.iter().enumerate() {
            assert_eq!(
                sample.value,
                Some(Value::Word(if i % 2 == 0 { 0x5678 } else { 0x1234 }))
            );
        }
    }
    assert_eq!(budget.used_bytes(), baseline);
    {
        let held = budget
            .reserve(budget.limit() - baseline - 1)
            .ok_or("missing test hold")?;
        let mut lease = ByteLease::new(budget.clone());
        assert!(matches!(
            session.compile_read_plan(&addresses, &mut lease),
            Err(Error::PlanAdmission)
        ));
        drop(held);
    }
    assert_eq!(budget.used_bytes(), baseline);
    assert_eq!(session.inflight_gauge.load(Ordering::Relaxed), 0);
    session.shutdown().await;
    time::timeout(Duration::from_secs(3), owner).await??;
    Ok(())
}

/// Independent S7ANY wire oracle. Return the logical ordinal as the
/// DWORD so that a swapped reply cannot pass by returning identical bytes.
async fn sparse_request(
    peer: &mut Framed<DuplexStream, Codec>,
    next: &mut u32,
) -> TestResult<Bytes> {
    let raw = time::timeout(Duration::from_secs(2), peer.next())
        .await?
        .ok_or("missing sparse request")??;
    let p = &raw[7..];
    assert!(p.len() <= 240);
    assert_eq!(p[10], 4);
    let n = usize::from(p[11]);
    assert_eq!(n, 19.min(4096 - *next as usize));
    assert_eq!(p.len(), 12 + n * 12);
    let mut result = Vec::new();
    for variable in p[12..].as_chunks::<12>().0 {
        assert_eq!(&variable[..9], &[0x12, 10, 0x10, 2, 0, 4, 0, 1, 0x84]);
        let bit = u32::from_be_bytes([0, variable[9], variable[10], variable[11]]);
        assert_eq!(bit, *next * 8 * 8);
        result.extend_from_slice(&[0xff, 4, 0, 32]);
        result.extend_from_slice(&next.to_be_bytes());
        *next += 1;
    }
    let reference = u16::from_be_bytes([p[4], p[5]]);
    Ok(ack_bytes(reference, &[4, p[11]], &result))
}

#[tokio::test]
async fn sparse_collection_releases_the_next_native_slot_to_a_control() -> TestResult {
    let addresses = (0..4096)
        .map(|i| format!("DB1.DWORD{}", 8 * i).parse::<Address>())
        .collect::<Result<Vec<_>, _>>()?;
    let target: Address = "DB2.W0".parse()?;
    for amq in [1, 2, 8] {
        let config = Arc::new(ConnectionConfig {
            preferred_pdu_size: Some(240),
            preferred_amq_caller: Some(amq),
            ..ConnectionConfig::default()
        });
        let (stream, peer) = tokio_io::duplex(65536);
        let mut peer = Framed::new(peer, Codec::default());
        let (session, owner) = Connection::with_stream(config, stream);
        let owner = owner.spawn();
        handshake(&mut peer).await?;
        assert!(session.wait_for_active().await);
        let deadline = Instant::now() + Duration::from_secs(5);
        let read = tokio::spawn({
            let session = Arc::clone(&session);
            let addresses = addresses.clone();
            async move {
                let inputs = addresses.iter().collect::<Vec<_>>();
                session
                    .read_addresses_typed(&inputs, deadline, CancellationToken::new())
                    .await
            }
        });
        let mut replies = Vec::new();
        let mut next = 0;
        for _ in 0..amq {
            replies.push(sparse_request(&mut peer, &mut next).await?);
        }
        let peak = session.inflight_gauge.load(Ordering::Relaxed);
        assert_eq!(peak, usize::from(amq));
        let mut count = 0;
        for ordinal in 0..100 {
            let write =
                session.prepare_write_addresses_typed(&[(&target, Value::Word(ordinal))])?;
            let mut control =
                Box::pin(session.send_prepared_writes(write, deadline, CancellationToken::new()));
            assert!(futures::poll!(&mut control).is_pending());
            // Return in reverse arrival order, leaving the first requests pending.
            peer.send(replies.pop().ok_or("no held response")?).await?;
            count += 1;
            let serve = async {
                let raw = time::timeout(Duration::from_secs(2), peer.next())
                    .await?
                    .ok_or("missing write")??;
                assert!(
                    Instant::now() < deadline,
                    "control arrived after its original deadline"
                );
                let p = &raw[7..];
                assert_eq!(&p[10..12], &[5, 1], "queued control lost slot at AMQ {amq}");
                assert_eq!(&p[p.len() - 2..], &ordinal.to_be_bytes());
                peer.send(ack_bytes(
                    u16::from_be_bytes([p[4], p[5]]),
                    &[5, 1],
                    &[0xff],
                ))
                .await?;
                Ok::<_, Box<dyn StdError + Send + Sync>>(())
            };
            let (sent, served) = tokio::join!(control, serve);
            served?;
            assert!(matches!(
                control::outcome(sent)?,
                ControlOutcome::ServiceAccepted { .. }
            ));
            replies.push(sparse_request(&mut peer, &mut next).await?);
        }
        while let Some(reply) = replies.pop() {
            peer.send(reply).await?;
            count += 1;
            if next < 4096 {
                replies.push(sparse_request(&mut peer, &mut next).await?);
            }
        }
        let data = read.await??;
        assert_eq!(next, 4096);
        assert_eq!(count, 216);
        assert_eq!(data.iter().len(), 4096);
        for (index, item) in data.iter().enumerate() {
            assert_eq!(item.item.value, Some(Value::DWord(index as u32)));
            assert!(item.received_at.is_some());
        }
        session.shutdown().await;
        owner.await?;
    }
    Ok(())
}

#[tokio::test]
async fn reply_loss_and_the_original_deadline_cannot_issue_a_new_read_wave() -> TestResult {
    let config = Arc::new(ConnectionConfig {
        preferred_pdu_size: Some(240),
        preferred_amq_caller: Some(2),
        ..ConnectionConfig::default()
    });
    let (stream, peer) = tokio_io::duplex(65536);
    let mut peer = Framed::new(peer, Codec::default());
    let (session, owner) = Connection::with_stream(config, stream);
    let owner = owner.spawn();
    handshake(&mut peer).await?;
    assert!(session.wait_for_active().await);
    let addresses = (0..4097)
        .map(|i| format!("DB1.DWORD{}", 8 * i).parse::<Address>())
        .collect::<Result<Vec<_>, _>>()?;
    let inputs = addresses.iter().collect::<Vec<_>>();
    let deadline = Instant::now() + Duration::from_millis(350);
    let read = session.read_addresses_typed(&inputs, deadline, CancellationToken::new());
    let serve = async {
        let mut next = 0;
        let late = sparse_request(&mut peer, &mut next).await?;
        let second = sparse_request(&mut peer, &mut next).await?;
        peer.send(second).await?;
        let _lost = sparse_request(&mut peer, &mut next).await?;
        assert_eq!(next, 57);
        time::sleep_until(deadline.into()).await;
        peer.send(late).await?;
        assert!(time::timeout(Duration::from_millis(40), peer.next())
            .await
            .is_err());
        Ok::<_, Box<dyn StdError + Send + Sync>>(())
    };
    let (read, served) = tokio::join!(read, serve);
    served?;
    let result = read?;
    assert_eq!(result.iter().len(), 4097);
    for (index, item) in result.iter().enumerate() {
        assert_eq!(
            item.item.value,
            (19..38)
                .contains(&index)
                .then_some(Value::DWord(index as u32))
        );
        assert_eq!(item.received_at.is_some(), (19..38).contains(&index));
    }
    session.shutdown().await;
    owner.await?;
    Ok(())
}

#[tokio::test]
async fn amq_arbitration_honors_urgency_fifo_ties_bounded_bursts_and_retirement() -> TestResult {
    let window = Window::new(1, 8);
    let start = Instant::now() + Duration::from_secs(1);
    let held = window.acquire(Class::Read, start).await?;
    let mut read = Box::pin(window.acquire(Class::Read, start));
    assert!(futures::poll!(&mut read).is_pending());
    let mut controls = Vec::new();
    for extra in [50, 20, 30, 20, 40, 60, 0] {
        let mut next =
            Box::pin(window.acquire(Class::Control, start + Duration::from_millis(extra)));
        assert!(futures::poll!(&mut next).is_pending());
        controls.push(Some(next));
    }
    assert!(matches!(
        window.acquire(Class::Control, start).await,
        Err(Error::NotDispatched(S7Error::Capacity { .. }))
    ));
    drop(controls.pop());
    drop(held);
    for index in [1, 3, 2, 4] {
        let pending = controls[index].take().ok_or("missing waiter")?;
        drop(time::timeout(Duration::from_millis(50), pending).await??);
    }
    let next = time::timeout(Duration::from_millis(50), read).await??;
    window.close();
    for pending in controls.into_iter().flatten() {
        assert!(matches!(
            pending.await,
            Err(Error::ErrAssociationUnavailableBeforeDispatch)
        ));
    }
    drop(next);
    assert_eq!(window.available(), 1);
    Ok(())
}
