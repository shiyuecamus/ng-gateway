use super::{
    io::{register_inflight_request, run_connection_with_stream},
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
    control::ControlOutcome,
    southward::{
        model::ConnectionPolicy,
        supervised::SouthwardHandle,
        types::{CollectionType, ReportType, Status},
    },
};
use ng_proto_s7::{
    address::Address, error::Error as S7Error, pdu::Pdu, transaction::Transactions, value::Value,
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
    sync::{oneshot, Semaphore},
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
    let permit = Arc::new(Semaphore::new(1)).acquire_owned().await?;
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
        cancel.cancel();
        runner.await?;
    }
    Ok(())
}

/// Cancelling a queued request proves no I/O without claiming its future deadline elapsed.
#[tokio::test]
async fn queued_cancellation_is_unsent_and_distinct_from_deadline_expiry() -> TestResult {
    let semaphore = Arc::new(Semaphore::new(1));
    let permit = Arc::clone(&semaphore).acquire_owned().await?;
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
    assert_eq!(semaphore.available_permits(), 1);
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
    let semaphore = session
        .request_semaphore
        .load_full()
        .ok_or("native request semaphore missing")?;
    let available = semaphore.available_permits();
    let occupied = Arc::clone(&semaphore)
        .acquire_many_owned(u32::try_from(available)?)
        .await?;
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
        assert_eq!(semaphore.available_permits(), 0);
        assert!(time::timeout(Duration::from_millis(20), peer.next())
            .await
            .is_err());
    }
    drop(occupied);
    assert_eq!(semaphore.available_permits(), available);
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
    assert_eq!(semaphore.available_permits(), available);
    semaphore.close();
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
