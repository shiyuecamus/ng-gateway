//! The single S7 transport owner drives scoped reader/writer futures and native state.
use super::write_guard::{Guarded, WriteBudget};
use super::{
    handshake, Connection, ConnectionConfig, ConnectionLifecycle, InflightEntry, ReceivedResponse,
    SessionRequest, Transport,
};
use crate::{
    error::{Error, Result},
    framing::Codec,
};
use arc_swap::ArcSwapOption;
use bytes::Bytes;
use chrono::Utc;
use futures_util::{
    stream::{SplitSink, SplitStream},
    SinkExt, StreamExt,
};
use ng_gateway_runtime::cancellation::Cancellation;
use ng_proto_s7::{
    error::Error as NativeError,
    reassembly::Assembly,
    transaction::Transactions,
    transport::{data_packets, Packet, Tpdu},
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
#[cfg(test)]
use tokio::net::TcpStream;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, watch, Semaphore},
};
use tokio_util::{codec::Framed, sync::CancellationToken};

/// Optional TCP-opening path retained for the explicitly ignored device tests.
#[cfg(test)]
pub(super) async fn run_connection(
    session: Arc<Connection>,
    config: Arc<ConnectionConfig>,
    cancel: CancellationToken,
) {
    match tokio::time::timeout(
        config.connect_timeout,
        TcpStream::connect(config.socket_addr),
    )
    .await
    {
        Ok(Ok(stream)) => {
            if let Err(error) = stream.set_nodelay(config.tcp_nodelay) {
                tracing::warn!(%error, "S7 TCP_NODELAY configuration failed");
            }
            run_connection_with_stream(session, Box::new(stream), config, cancel).await;
        }
        _ => publish_lifecycle(&session.lifecycle_tx, ConnectionLifecycle::Failed),
    }
}

/// Run one exact association and always clear publication, close permits and finish lifecycle.
pub(super) async fn run_connection_with_stream(
    session: Arc<Connection>,
    stream: Transport,
    config: Arc<ConnectionConfig>,
    cancel: CancellationToken,
) {
    publish_lifecycle(&session.lifecycle_tx, ConnectionLifecycle::Handshaking);
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Ok(()),
        result = run_transport(&session, stream, &config, &cancel) => result,
    };
    session.request_tx.store(None);
    if let Some(semaphore) = session.request_semaphore.swap(None) {
        semaphore.close();
    }
    session.planner_config.store(None);
    session.inflight_gauge.store(0, Ordering::Relaxed);
    match result {
        Ok(()) => publish_lifecycle(&session.lifecycle_tx, ConnectionLifecycle::Closed),
        Err(error) => {
            tracing::warn!(%error, "S7 association owner ended; pending controls are not replayed");
            publish_lifecycle(&session.lifecycle_tx, ConnectionLifecycle::Failed);
        }
    }
}

/// One queued native PDU, bounded by the negotiated window and PDU byte limit.
struct WriteJob {
    reference: u16,
    packets: Bytes,
    deadline: Instant,
    cancel: Cancellation,
}

/// A queued native request can be refused without inventing a deadline expiry.
enum UnsentReason {
    /// Cancellation was observed before the original deadline.
    Cancelled,
    /// The original deadline elapsed before I/O was attempted.
    Expired,
}

/// Actual writer events; queue admission alone cannot become application acceptance.
enum WriteReceipt {
    Sent(u16),
    NotAttempted(u16, UnsentReason),
    Failed(u16),
}

/// Both halves remain child futures of this one owner. Joining them creates no
/// detached task; failure cancels its sibling before the association terminates.
async fn run_transport(
    session: &Connection,
    stream: Transport,
    config: &Arc<ConnectionConfig>,
    cancel: &CancellationToken,
) -> Result<()> {
    config.validate()?;
    let budget = Arc::new(ArcSwapOption::empty());
    let stream = Guarded::new(stream, Arc::clone(&budget));
    let mut framed = Framed::new(stream, Codec::default());
    let maximum_tpdu = handshake::iso_connect(
        &mut framed,
        Arc::clone(config),
        Arc::clone(&budget),
        cancel.clone(),
    )
    .await?;
    let negotiated = handshake::negotiation(
        &mut framed,
        Arc::clone(config),
        0,
        maximum_tpdu,
        Arc::clone(&budget),
        cancel.clone(),
    )
    .await?;
    let maximum_inflight = usize::from(negotiated.amq_caller).min(config.max_concurrent_requests);
    let transactions = Transactions::new(maximum_inflight, usize::from(negotiated.pdu_len))?;
    let assembly = Assembly::new(
        usize::from(negotiated.pdu_len),
        config.maximum_fragments,
        config.read_timeout,
    )?;
    let (request_tx, request_rx) = mpsc::channel(config.send_queue_capacity);
    let (write_tx, write_rx) = mpsc::channel(maximum_inflight);
    let (receipt_tx, receipt_rx) = mpsc::channel(maximum_inflight);
    session
        .planner_config
        .store(Some(Arc::new(config.planner(negotiated.pdu_len))));
    session
        .request_semaphore
        .store(Some(Arc::new(Semaphore::new(maximum_inflight))));
    session.request_tx.store(Some(Arc::new(request_tx)));
    let (writer, reader) = framed.split();
    let work_cancel = cancel.child_token();
    publish_lifecycle(&session.lifecycle_tx, ConnectionLifecycle::Active);
    let (written, received) = tokio::join!(
        async {
            let result = write_loop(writer, write_rx, receipt_tx, &budget, &work_cancel).await;
            if result.is_ok() {
                work_cancel.cancel();
            }
            result
        },
        async {
            let result = ReadOwner {
                session,
                reader,
                requests: request_rx,
                writer: write_tx,
                receipts: receipt_rx,
                transactions,
                assembly,
                maximum_tpdu,
                cancel: &work_cancel,
            }
            .run()
            .await;
            work_cancel.cancel();
            result
        }
    );
    received?;
    written
}

/// Serialize actual sends while the independent read future continues to progress.
async fn write_loop<T: AsyncRead + AsyncWrite + Unpin>(
    mut writer: SplitSink<Framed<Guarded<T>, Codec>, Bytes>,
    mut jobs: mpsc::Receiver<WriteJob>,
    receipts: mpsc::Sender<WriteReceipt>,
    budget: &Arc<ArcSwapOption<WriteBudget>>,
    cancel: &CancellationToken,
) -> Result<()> {
    loop {
        let job = tokio::select! { biased; _ = cancel.cancelled() => return Ok(()), job = jobs.recv() => job };
        let Some(job) = job else {
            return Ok(());
        };
        let refusal = if Instant::now() >= job.deadline {
            Some(UnsentReason::Expired)
        } else if job.cancel.is_cancelled() {
            Some(UnsentReason::Cancelled)
        } else {
            None
        };
        if let Some(reason) = refusal {
            receipts
                .send(WriteReceipt::NotAttempted(job.reference, reason))
                .await
                .map_err(|_| Error::ErrUseClosedConnection)?;
            continue;
        }
        budget.store(Some(Arc::new(WriteBudget {
            deadline: job.deadline,
            cancel: job.cancel.clone(),
        })));
        let sent = tokio::select! {
            biased;
            _ = cancel.cancelled() => false,
            _ = job.cancel.cancelled() => false,
            result = tokio::time::timeout_at(job.deadline.into(), writer.send(job.packets)) => matches!(result, Ok(Ok(()))),
        };
        budget.store(None);
        receipts
            .send(if sent {
                WriteReceipt::Sent(job.reference)
            } else {
                WriteReceipt::Failed(job.reference)
            })
            .await
            .map_err(|_| Error::ErrUseClosedConnection)?;
        if !sent {
            return Err(Error::ErrUseClosedConnection);
        }
    }
}

/// Every reply is qualified by the unique native owner, including a reply racing
/// its writer receipt. Retained replies consume at most window * negotiated-PDU bytes.
struct ReadOwner<'a, T> {
    /// Adapter publication and original waiter metrics.
    session: &'a Connection,
    /// This exact association's read half.
    reader: SplitStream<Framed<Guarded<T>, Codec>>,
    /// Count-bounded admitted adapter requests.
    requests: mpsc::Receiver<SessionRequest>,
    /// Window-bounded owned encoded sends.
    writer: mpsc::Sender<WriteJob>,
    /// Actual transport events, bounded by the same window.
    receipts: mpsc::Receiver<WriteReceipt>,
    /// Unique native correlation and timer facts.
    transactions: Transactions,
    /// One bounded native TSDU assembly.
    assembly: Assembly,
    /// Original qualified class-0 transport limit.
    maximum_tpdu: usize,
    /// Sibling cancellation within this one joined owner.
    cancel: &'a CancellationToken,
}

impl<T: AsyncRead + AsyncWrite + Unpin> ReadOwner<'_, T> {
    /// Drive response qualification, native deadlines and adapter completion together.
    async fn run(self) -> Result<()> {
        let Self {
            session,
            mut reader,
            mut requests,
            writer,
            mut receipts,
            mut transactions,
            mut assembly,
            maximum_tpdu,
            cancel,
        } = self;
        let mut inflight: HashMap<u16, InflightEntry> = HashMap::new();
        loop {
            let now = Instant::now();
            for reference in transactions.expire(now) {
                if let Some(entry) = inflight.remove(&reference) {
                    let _ = entry.tx.send(Err(Error::ErrRequestTimeout));
                    session.inflight_gauge.fetch_sub(1, Ordering::Relaxed);
                    session.timeouts_total.fetch_add(1, Ordering::Relaxed);
                }
            }
            assembly.expire(now)?;
            if transactions.exhausted() {
                tracing::info!("S7 association references drained; requesting a fresh association");
                return Ok(());
            }
            let next_deadline = transactions
                .deadline()
                .into_iter()
                .chain(assembly.deadline())
                .min()
                .unwrap_or(now + Duration::from_secs(3600));
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(()),
                receipt = receipts.recv() => {
                    match receipt.ok_or(Error::ErrUseClosedConnection)? {
                        WriteReceipt::Sent(reference) => {
                            let Some(entry) = inflight.get_mut(&reference) else { continue; };
                            transactions.sent(reference)?;
                            entry.sent = true;
                            if let Some((raw, received_at)) = entry.early.take() {
                                if transactions.receive(&raw.bytes, received_at)?.is_some() { complete_reply(session, &mut inflight, reference, raw); }
                            }
                        }
                        WriteReceipt::NotAttempted(reference, reason) => {
                            transactions.remove(reference);
                            if let Some(entry) = inflight.remove(&reference) {
                                let error = match reason {
                                    UnsentReason::Cancelled => Error::ErrRequestCancelledBeforeDispatch,
                                    UnsentReason::Expired => Error::NotDispatched(NativeError::Deadline { operation: "writer admission" }),
                                };
                                let _ = entry.tx.send(Err(error));
                                session.inflight_gauge.fetch_sub(1, Ordering::Relaxed);
                            }
                        }
                        WriteReceipt::Failed(reference) => {
                            if let Some(entry) = inflight.get_mut(&reference) {
                                transactions.send_failed(reference)?;
                                if let Some((raw, received_at)) = entry.early.take() {
                                    if transactions.receive(&raw.bytes, received_at)?.is_some() { complete_reply(session, &mut inflight, reference, raw); }
                                }
                            }
                            return Err(Error::ErrUseClosedConnection);
                        }
                    }
                }
                _ = tokio::time::sleep_until(next_deadline.into()) => {},
                request = requests.recv() => {
                    let Some(request) = request else { return Ok(()); };
                    if let Some((reference, payload, deadline, request_cancel)) = register_inflight_request(request, &mut transactions, &mut inflight, &session.inflight_gauge) {
                        let packets = data_packets(&payload, maximum_tpdu)?;
                        writer.try_send(WriteJob { reference, packets, deadline, cancel: request_cancel }).map_err(|_| Error::ErrUseClosedConnection)?;
                    }
                }
                packet = reader.next() => {
                    let raw = packet.ok_or(Error::ErrUseClosedConnection)??;
                    let received_at = Instant::now();
                    let Tpdu::Data { end, payload } = Packet::decode(&raw, maximum_tpdu)?.tpdu else { return Err(Error::ErrUnexpectedPdu); };
                    if let Some(bytes) = assembly.receive(payload, end, received_at)? {
                        let raw = ReceivedResponse { bytes, received_at: Utc::now(), received_monotonic: received_at };
                        if let Some(reference) = transactions.qualify(&raw.bytes, received_at)? {
                            let Some(entry) = inflight.get_mut(&reference) else { return Err(Error::ErrUnexpectedPdu); };
                            if entry.sent {
                                if transactions.receive(&raw.bytes, received_at)?.is_some() { complete_reply(session, &mut inflight, reference, raw); }
                            } else if entry.early.replace((raw, received_at)).is_some() { return Err(Error::ErrUnexpectedPdu); }
                        }
                    }
                }
            }
        }
    }
}

/// Release exactly the correlated original waiter and its concurrency permit.
fn complete_reply(
    session: &Connection,
    inflight: &mut HashMap<u16, InflightEntry>,
    reference: u16,
    raw: ReceivedResponse,
) {
    if let Some(entry) = inflight.remove(&reference) {
        let _ = entry.tx.send(Ok(raw));
        session.inflight_gauge.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Bind one adapter waiter to the native admission receipt. Native failures prove no send.
pub(super) fn register_inflight_request(
    request: SessionRequest,
    transactions: &mut Transactions,
    inflight: &mut HashMap<u16, InflightEntry>,
    inflight_gauge: &AtomicUsize,
) -> Option<(u16, Bytes, Instant, Cancellation)> {
    let now = Instant::now();
    let refusal = if now >= request.deadline {
        Some(Error::NotDispatched(NativeError::Deadline {
            operation: "queued request admission",
        }))
    } else if request.cancel.is_cancelled() || request.response_tx.is_closed() {
        Some(Error::ErrRequestCancelledBeforeDispatch)
    } else {
        None
    };
    if let Some(error) = refusal {
        let _ = request.response_tx.send(Err(error));
        return None;
    }
    let (reference, payload) = match transactions.prepare(request.payload, now, request.deadline) {
        Ok(prepared) => prepared,
        Err(error) => {
            let _ = request.response_tx.send(Err(Error::NotDispatched(error)));
            return None;
        }
    };
    inflight.insert(
        reference,
        InflightEntry {
            tx: request.response_tx,
            _permit: request.permit,
            sent: false,
            early: None,
        },
    );
    inflight_gauge.fetch_add(1, Ordering::Relaxed);
    Some((reference, payload, request.deadline, request.cancel))
}

/// Publish only adapter lifecycle; protocol acceptance is carried by the actual reply.
pub(super) fn publish_lifecycle(
    lifecycle: &watch::Sender<ConnectionLifecycle>,
    state: ConnectionLifecycle,
) {
    lifecycle.send_replace(state);
}
