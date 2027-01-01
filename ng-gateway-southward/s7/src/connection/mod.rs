use mpsc::Sender as MpscSender;
#[cfg(test)]
use ng_proto_s7::planner::ReadItemMerged;
use oneshot::Sender;
use watch::{Receiver, Sender as WatchSender};
mod handshake;
mod io;
mod window;
mod write_guard;
pub mod write_report;

use self::{
    window::{Class, Slot, Window},
    write_report::{WriteBatchResult, WriteReport},
};
use super::error::{Error, Result};
use arc_swap::ArcSwapOption;
use bytes::{Bytes, BytesMut};
use chrono::{DateTime, Utc};
use futures_util::{stream::FuturesUnordered, StreamExt};
#[cfg(test)]
use ng_gateway_sdk::admission::ByteBudget;
use ng_gateway_sdk::{admission::ByteLease, cancellation::Cancellation, control};
use ng_proto_s7::{
    address::Address,
    error::Error as NativeError,
    negotiation::Setup,
    planner::{
        PlannerConfig, ReadBatch, ReadItemTyped, ReadOrder, ReadPlan, ReadResults, WritePlan,
    },
    value::Value,
    variable::{read_request, response, write_request, Variable},
};
use std::{
    result::Result as GenericResult,
    sync::{
        atomic::{AtomicU64, AtomicUsize},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time,
};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, Span};

#[cfg(test)]
#[path = "../../tests/unit/connection/control.rs"]
mod control_tests;

#[cfg(test)]
#[path = "../../tests/unit/connection/admission.rs"]
mod admission_tests;

#[cfg(test)]
#[path = "../../tests/unit/connection/reference.rs"]
mod reference_tests;

/// Public lifecycle state exposed to API consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionLifecycle {
    /// Initial idle state before any connection attempt
    Idle,
    /// Protocol handshaking (TPKT/COTP/S7)
    Handshaking,
    /// Fully active/established
    Active,
    /// Graceful closing in progress
    Closing,
    /// Fully closed/disconnected
    Closed,
    /// Failed/backoff state after error
    Failed,
}

/// Connection configuration for S7 connection handshake and runtime behavior.
#[derive(Debug, Clone)]
pub struct ConnectionConfig {
    /// Explicit TSAP override values. If provided, override `tsap`.
    pub tsap_src: u16,
    pub tsap_dst: u16,
    /// Preferred S7 PDU size (bytes); if None, accept peer
    pub preferred_pdu_size: Option<u16>,
    /// Preferred AmQ Caller & Callee; if None, accept peer
    pub preferred_amq_caller: Option<u16>,
    pub preferred_amq_callee: Option<u16>,
    /// Connection timeout
    pub connect_timeout: Duration,
    /// Read timeout
    pub read_timeout: Duration,
    /// Write timeout
    pub write_timeout: Duration,
    /// Outbound queue capacity
    pub send_queue_capacity: usize,
    /// Maximum concurrent requests (back pressure control)
    pub max_concurrent_requests: usize,
    /// Maximum transport fragments in one application TSDU.
    pub maximum_fragments: usize,
    /// All logical input variables, including aliases, in one collection round.
    pub maximum_logical_items: usize,
    /// Unique observations per native read group or write set.
    pub maximum_group_items: usize,
    /// Maximum native memory result bytes retained by one operation.
    pub maximum_operation_bytes: usize,
    /// Maximum request batches and their bounded projection metadata.
    pub maximum_operation_batches: usize,
    /// Peer-compatible ReadVar/WriteVar item limit, independent of PDU byte capacity.
    pub maximum_items_per_request: usize,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            tsap_src: 0x0100,
            tsap_dst: 0x0100,
            preferred_pdu_size: Some(960),
            preferred_amq_caller: Some(8),
            preferred_amq_callee: Some(80),
            connect_timeout: Duration::from_millis(10_000),
            read_timeout: Duration::from_millis(5_000),
            write_timeout: Duration::from_millis(5_000),
            send_queue_capacity: 256,
            max_concurrent_requests: 32,
            maximum_fragments: 1024,
            maximum_logical_items: 100_000,
            maximum_group_items: 4096,
            maximum_operation_bytes: 8 * 1024 * 1024,
            maximum_operation_batches: 4096,
            maximum_items_per_request: 20,
        }
    }
}

/// Admission is shared by configuration validation and live negotiation.
/// The caller retains its lease through the last use of the resulting plan.
pub(crate) fn admitted_read_plan(
    config: &PlannerConfig,
    specs: &[Variable],
    lease: &mut ByteLease,
) -> Result<ReadPlan> {
    let projection = ReadOrder::projection_bytes(specs.len()).ok_or(Error::PlanAdmission)?;
    if !lease.grow(projection) {
        return Err(Error::PlanAdmission);
    }
    let order = ReadOrder::new(config, specs)?;
    if !lease.grow(order.physical_bytes()) {
        return Err(Error::PlanAdmission);
    }
    Ok(order.try_into()?)
}

impl ConnectionConfig {
    /// Supply explicit negotiated PDU and operation resource bounds to the native owner.
    pub(crate) fn planner(&self, pdu_len: u16) -> PlannerConfig {
        PlannerConfig {
            s7_pdu_len: pdu_len,
            maximum_logical_items: self.maximum_logical_items,
            maximum_group_items: self.maximum_group_items,
            maximum_result_bytes: self.maximum_operation_bytes,
            maximum_batches: self.maximum_operation_batches,
            gap_bytes: None,
            max_items_per_request: Some(self.maximum_items_per_request),
            area_switch_penalty_bytes: None,
        }
    }

    /// Reject invalid capacities and unusable original durations before opening owners.
    pub(crate) fn validate(&self) -> Result<()> {
        self.planner(self.preferred_pdu_size.unwrap_or(960))
            .validate()?;
        let now = Instant::now();
        if [self.connect_timeout, self.read_timeout, self.write_timeout]
            .iter()
            .any(|duration| now.checked_add(*duration).is_none())
            || !(1..=20).contains(&self.maximum_items_per_request)
        {
            return Err(Error::ErrInvalidParam);
        }
        if self.send_queue_capacity == 0
            || self.send_queue_capacity > 65535
            || self.max_concurrent_requests == 0
            || self.max_concurrent_requests > 65535
            || self.maximum_fragments == 0
            || self.maximum_fragments > 65535
            || self.read_timeout.is_zero()
            || self.write_timeout.is_zero()
            || self.connect_timeout.is_zero()
        {
            return Err(Error::ErrInvalidParam);
        }
        Setup {
            pdu_len: self.preferred_pdu_size.unwrap_or(960),
            amq_caller: self.preferred_amq_caller.unwrap_or(8),
            amq_callee: self.preferred_amq_callee.unwrap_or(80),
        }
        .validate()?;
        Ok(())
    }
}

/// Actual adapter transport, never a protocol-kernel dependency.
pub trait S7Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T> S7Stream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}
type Transport = Box<dyn S7Stream>;

/// Fully encoded write with the response item count required for acceptance.
pub struct PreparedWrite {
    payload: Bytes,
    pub(crate) expected_items: usize,
}

/// Complete correlated response with the original adapter reception clock.
#[derive(Debug)]
pub struct ReceivedResponse {
    /// Original native S7 PDU.
    pub bytes: Bytes,
    /// Wall clock captured when reassembly completed, before waiter scheduling.
    pub received_at: DateTime<Utc>,
    /// Monotonic ordering prevents wall-clock adjustments from reordering fragments.
    pub received_monotonic: Instant,
}

/// One typed original result and the completion time of all its response fragments.
#[derive(Debug)]
pub struct ReadObservation {
    /// Native decoded status and optional complete scalar.
    pub item: ReadItemTyped,
    /// Absent when the original did not obtain a complete accepted value.
    pub received_at: Option<DateTime<Utc>>,
}

/// Request message for the session
#[derive(Debug)]
struct SessionRequest {
    /// Request payload
    pub payload: Bytes,
    /// Absolute deadline retained through queueing and transport send.
    pub deadline: Instant,
    pub cancel: Cancellation,
    /// Response channel
    pub response_tx: Sender<Result<ReceivedResponse>>,
    /// Concurrency permit carried across the lifetime of this request
    pub permit: Slot,
}

/// Entry stored for each inflight request.
///
/// Holding an instance of this struct implies that one concurrency slot
/// has been acquired from the session window. The slot is
/// represented by the `_permit` field. When this struct is dropped
/// (on response, timeout, IO error, or connection teardown), the permit
/// is released automatically via RAII, ensuring precise back-pressure
/// without scattered manual releases.
#[derive(Debug)]
struct InflightEntry {
    /// Response channel bound to the specific PDU reference
    tx: Sender<Result<ReceivedResponse>>,
    /// RAII guard for the concurrency slot acquired at API boundary
    _permit: Slot,
    /// Actual complete transport receipt has reached this owner.
    sent: bool,
    /// One qualified original response can precede its local writer receipt.
    early: Option<(ReceivedResponse, Instant)>,
}

/// S7 session runtime state and IO with state machine
#[derive(Debug)]
pub struct Connection {
    /// Connection configuration
    config: Arc<ConnectionConfig>,
    /// Request channel for incoming requests
    request_tx: Arc<ArcSwapOption<MpscSender<SessionRequest>>>,
    /// Cancellation token for cooperative shutdown
    cancel: CancellationToken,
    /// Lifecycle watch channel (tx side)
    lifecycle_tx: WatchSender<ConnectionLifecycle>,
    /// Lifecycle watch channel (rx side)
    lifecycle_rx: Receiver<ConnectionLifecycle>,
    /// The negotiated AMQ window for this exact association.
    window: ArcSwapOption<Window>,
    /// Metrics: current inflight requests gauge
    inflight_gauge: Arc<AtomicUsize>,
    /// Metrics: total request timeouts observed
    timeouts_total: Arc<AtomicU64>,
    /// Negotiated planner configuration after handshake (lock-free reads).
    planner_config: Arc<ArcSwapOption<PlannerConfig>>,
    /// Negotiated Setup parameters after handshake (lock-free reads).
    negotiated_setup: Arc<ArcSwapOption<Setup>>,
}

/// Actual transport task owned and joined by the supervised attempt.
pub struct ConnectionTask {
    session: Arc<Connection>,
    config: Arc<ConnectionConfig>,
    transport: Transport,
}

impl ConnectionTask {
    /// Own the actual IO loop; completion proves the transport owner has exited.
    pub async fn run(self) {
        let cancel = self.session.cancel.child_token();
        io::run_connection_with_stream(self.session, self.transport, self.config, cancel).await;
    }

    /// Spawn a background task to drain the event stream
    pub fn spawn(self) -> JoinHandle<()> {
        let span = Span::current();
        tokio::spawn(async move { self.run().await }.instrument(span))
    }
}

impl Connection {
    /// Create a new session (returns Arc<Self>)
    pub fn new(config: Arc<ConnectionConfig>, cancel: CancellationToken) -> Arc<Self> {
        let request_tx: Arc<ArcSwapOption<MpscSender<SessionRequest>>> =
            Arc::new(ArcSwapOption::from(None));
        let (lifecycle_tx, lifecycle_rx) = watch::channel(ConnectionLifecycle::Idle);

        let inflight_gauge = Arc::new(AtomicUsize::new(0));
        let timeouts_total = Arc::new(AtomicU64::new(0));
        let planner_config = Arc::new(ArcSwapOption::from(None));
        let negotiated_setup = Arc::new(ArcSwapOption::from(None));

        Arc::new(Connection {
            config,
            request_tx,
            cancel: cancel.clone(),
            lifecycle_tx,
            lifecycle_rx,
            window: ArcSwapOption::empty(),
            inflight_gauge,
            timeouts_total,
            planner_config,
            negotiated_setup,
        })
    }

    /// Return the negotiated Setup parameters once handshake completes.
    pub(crate) fn negotiated_setup(&self) -> Option<Setup> {
        self.negotiated_setup.load().as_ref().map(|setup| **setup)
    }

    /// The adapter can enforce a smaller active window than the PLC.
    pub(crate) fn window_size(&self, setup: Setup) -> u16 {
        setup
            .amq_caller
            .min(self.config.max_concurrent_requests as u16)
    }

    /// Return the configured per-request ReadVar item ceiling.
    pub(crate) fn max_items_per_request(&self) -> usize {
        self.config.maximum_items_per_request
    }

    /// Get a lifecycle watch receiver clone.
    pub fn lifecycle(&self) -> Receiver<ConnectionLifecycle> {
        self.lifecycle_rx.clone()
    }

    /// Get current lifecycle state.
    pub fn current_lifecycle(&self) -> ConnectionLifecycle {
        *self.lifecycle_rx.borrow()
    }

    /// Whether lifecycle is currently Active (fast path, no await).
    pub fn is_active(&self) -> bool {
        matches!(self.current_lifecycle(), ConnectionLifecycle::Active)
    }

    /// Graceful shutdown
    pub async fn shutdown(&self) {
        // Trigger cooperative cancellation for the session state machine
        io::publish_lifecycle(&self.lifecycle_tx, ConnectionLifecycle::Closing);
        self.cancel.cancel();
        // Refuse waiting work before closing the transport.
        if let Some(window) = self.window.load().as_ref() {
            window.close();
        }
    }

    /// Wait until the transport is connected and session enters at least
    /// Handshaking/Active. Returns false if lifecycle goes to Closed/Failed.
    pub async fn wait_for_active(&self) -> bool {
        if self.is_active() {
            return true;
        }
        let mut rx = self.lifecycle();
        rx.wait_for(|s| {
            matches!(
                *s,
                ConnectionLifecycle::Active
                    | ConnectionLifecycle::Closed
                    | ConnectionLifecycle::Failed
            )
        })
        .await
        .map(|s| match *s {
            ConnectionLifecycle::Active => true,
            ConnectionLifecycle::Closed | ConnectionLifecycle::Failed => false,
            _ => false,
        })
        .unwrap_or(false)
    }
}

/// Connection external API
impl Connection {
    /// Send a raw S7 payload (pre-encoded S7 PDU bytes to be wrapped by COTP-D) and await its response.
    ///
    /// This API will:
    /// - ensure lifecycle is Active
    /// - acquire the request semaphore (back pressure)
    /// - enqueue the request through `request_tx`
    /// - await the paired response
    async fn send_raw(
        &self,
        class: Class,
        payload: Bytes,
        deadline: Instant,
        cancel: impl Into<Cancellation>,
    ) -> Result<ReceivedResponse> {
        let cancel: Cancellation = cancel.into();
        let request_cancel = cancel.request()?;
        let cancel_guard = request_cancel.clone().cancel_on_drop();
        // No native owner can observe this request until the reserved queue slot
        // is committed synchronously. Every earlier refusal proves zero send.
        let admission = async {
            if !self.is_active() {
                return Err(Error::ErrAssociationUnavailableBeforeDispatch);
            }
            let maximum = self
                .planner_config
                .load()
                .as_ref()
                .map(|config| usize::from(config.s7_pdu_len))
                .ok_or(Error::ErrAssociationUnavailableBeforeDispatch)?;
            if payload.len() > maximum {
                return Err(Error::NotDispatched(NativeError::Capacity {
                    resource: "request PDU",
                    limit: maximum,
                }));
            }
            let window = self
                .window
                .load_full()
                .ok_or(Error::ErrAssociationUnavailableBeforeDispatch)?;
            let permit = window.acquire(class, deadline).await?;
            let sender = self
                .request_tx
                .load_full()
                .ok_or(Error::ErrAssociationUnavailableBeforeDispatch)?;
            let queue = sender
                .reserve()
                .await
                .map_err(|_| Error::ErrAssociationUnavailableBeforeDispatch)?;
            if Instant::now() >= deadline {
                return Err(Error::NotDispatched(NativeError::Deadline {
                    operation: "request queue admission",
                }));
            }
            if cancel.is_cancelled() || request_cancel.is_cancelled() {
                return Err(Error::ErrRequestCancelledBeforeDispatch);
            }
            let (response_tx, response_rx) = oneshot::channel();
            let request = SessionRequest {
                payload,
                deadline,
                cancel: request_cancel,
                response_tx,
                permit,
            };
            queue.send(request);
            Ok(response_rx)
        };
        let response_rx = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::ErrRequestCancelledBeforeDispatch),
            result = time::timeout_at(deadline.into(), admission) => result.map_err(|_| Error::NotDispatched(NativeError::Deadline {
                operation: "request queue admission",
            }))?,
        }?;
        // After commit, only the native owner can prove that no socket write
        // was attempted; caller cancellation alone must remain conservative.
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(if Instant::now() >= deadline {
                Error::ErrRequestTimeout
            } else {
                Error::ErrRequestCancelled
            }),
            result = time::timeout_at(deadline.into(), response_rx) => result
                .map_err(|_| Error::ErrRequestTimeout)?
                .map_err(|_| Error::ErrUseClosedConnection)?,
        };
        drop(cancel_guard);
        result
    }

    /// Compile an immutable ReadVar plan and pre-encoded request PDUs for the active session.
    pub(crate) fn compile_read_plan(
        &self,
        addresses: &[&Address],
        lease: &mut ByteLease,
    ) -> Result<(ReadPlan, Vec<Bytes>)> {
        let config = self
            .planner_config
            .load()
            .as_ref()
            .map(|config| **config)
            .ok_or(Error::ErrNotActive)?;
        let before = lease.bytes();
        let refused = || Error::PlanAdmission;
        if !lease.grow(
            addresses
                .len()
                .checked_mul(size_of::<Variable>())
                .ok_or_else(refused)?,
        ) {
            return Err(refused());
        }
        let specs: Vec<Variable> = addresses
            .iter()
            .map(|address| Variable::try_from(*address))
            .collect::<GenericResult<_, _>>()?;
        let plan = admitted_read_plan(&config, &specs, lease)?;
        drop(specs);
        if !lease.shrink_to(
            before
                .checked_add(plan.retained_heap_bytes())
                .ok_or_else(refused)?,
        ) {
            return Err(refused());
        }
        let frame_bytes = plan
            .batches
            .iter()
            .try_fold(0usize, |sum, batch| {
                sum.checked_add(12 + batch.len() * 12 + size_of::<Bytes>() + 3 * size_of::<usize>())
            })
            .ok_or_else(refused)?;
        // The encoder briefly holds the parameter block alongside its completed PDU.
        let scratch = plan
            .batches
            .iter()
            .map(|batch| 2 + batch.len() * 12)
            .max()
            .unwrap_or(0);
        if !lease.grow(frame_bytes.checked_add(scratch).ok_or_else(refused)?) {
            return Err(refused());
        }
        let mut frames = Vec::with_capacity(plan.batches.len());
        for batch in &plan.batches {
            frames.push(read_request(batch)?);
        }
        lease.shrink_to(lease.bytes() - scratch);
        Ok((plan, frames))
    }

    /// Execute pre-encoded native ReadVar batches concurrently under the negotiated caller window.
    async fn execute_compiled_read_batches(
        &self,
        plan: &ReadPlan,
        frames: &[Bytes],
        deadline: Instant,
        cancel: impl Into<Cancellation>,
    ) -> Result<(Vec<ReadBatch>, Vec<Option<(Instant, DateTime<Utc>)>>)> {
        if plan.batches.len() != frames.len() {
            return Err(Error::ErrInvalidParam);
        }
        let cancel: Cancellation = cancel.into();
        let deadline = deadline.min(Instant::now() + self.config.read_timeout);
        let maximum = self
            .negotiated_setup()
            .map(|setup| usize::from(self.window_size(setup)))
            .ok_or(Error::ErrNotActive)?;
        let mut responses = vec![ReadBatch::Unavailable; frames.len()];
        let mut received = vec![None; frames.len()];
        let mut pending = FuturesUnordered::new();
        let mut next = 0;
        let mut any_response = false;
        loop {
            // Only create a request while a slot may become available. The
            // original operation deadline also covers every subsequent group.
            while pending.len() < maximum
                && next < frames.len()
                && !cancel.is_cancelled()
                && Instant::now() < deadline
                && self.is_active()
            {
                let index = next;
                let call =
                    self.send_raw(Class::Read, frames[index].clone(), deadline, cancel.clone());
                pending.push(async move { (index, call.await) });
                next += 1;
            }
            let Some((index, raw)) = pending.next().await else {
                break;
            };
            match raw.and_then(|raw| {
                let pdu = response(&raw.bytes, 4, plan.batches[index].len())?;
                let offset = raw.bytes.len() - pdu.data().len();
                Ok((
                    raw.bytes.slice(offset..),
                    (raw.received_monotonic, raw.received_at),
                ))
            }) {
                Ok((bytes, at)) => {
                    any_response = true;
                    responses[index] = ReadBatch::Payload(bytes);
                    received[index] = Some(at);
                }
                Err(Error::Protocol(NativeError::Rejected { code })) => {
                    any_response = true;
                    responses[index] = ReadBatch::HeaderRejected(code);
                }
                Err(error) => {
                    tracing::warn!(batch=index,%error,"S7 read batch did not obtain a complete accepted response");
                }
            }
        }
        if !any_response && !plan.batches.is_empty() {
            return Err(Error::AllBatchesFailed);
        }
        Ok((responses, received))
    }

    /// Execute a precompiled read plan and project typed scalar observations in point order.
    pub(crate) async fn execute_compiled_reads(
        &self,
        plan: &ReadPlan,
        frames: &[Bytes],
        deadline: Instant,
        cancel: impl Into<Cancellation>,
    ) -> Result<ReadResults<ReadObservation>> {
        let (responses, received) = self
            .execute_compiled_read_batches(plan, frames, deadline, cancel)
            .await?;
        Ok(plan.merge_typed(&responses, |item, sources| {
            let received_at = if item.value.is_some() {
                sources
                    .batches()
                    .filter_map(|batch| received[batch])
                    .max_by_key(|(instant, _)| *instant)
                    .map(|(_, wall)| wall)
            } else {
                None
            };
            ReadObservation { item, received_at }
        }))
    }

    /// Read raw memory using the only native planner and preserving partial result cardinality.
    #[cfg(test)]
    async fn read_var(
        &self,
        specs: &[Variable],
        deadline: Instant,
        cancel: impl Into<Cancellation>,
    ) -> Result<ReadResults<ReadItemMerged>> {
        let cancel: Cancellation = cancel.into();
        let config = self
            .planner_config
            .load()
            .as_ref()
            .map(|config| **config)
            .ok_or(Error::ErrNotActive)?;
        let plan = ReadPlan::new(&config, specs)?;
        let mut frames = Vec::with_capacity(plan.batches.len());
        for batch in &plan.batches {
            frames.push(read_request(batch)?);
        }
        let (responses, _) = self
            .execute_compiled_read_batches(&plan, &frames, deadline, cancel)
            .await?;
        Ok(plan.merge(&responses))
    }

    /// Send each prepared frame at most once and preserve all definite item results.
    pub async fn send_prepared_writes(
        &self,
        writes: Vec<PreparedWrite>,
        deadline: Instant,
        cancel: impl Into<Cancellation>,
    ) -> WriteReport {
        let cancel: Cancellation = cancel.into();
        let mut report = WriteReport {
            batches: writes
                .iter()
                .map(|write| WriteBatchResult::NotAttempted {
                    item_count: write.expected_items,
                })
                .collect(),
        };
        for (index, write) in writes.into_iter().enumerate() {
            // No request future has been created for this or subsequent batches.
            if cancel.is_cancelled() || Instant::now() >= deadline {
                break;
            }
            let result = async {
                let raw = self
                    .send_raw(Class::Control, write.payload, deadline, cancel.clone())
                    .await?;
                let pdu = response(&raw.bytes, 5, write.expected_items)?;
                if pdu.data().len() != write.expected_items {
                    return Err(Error::ErrInvalidFrame);
                }
                let codes = pdu.data().to_vec();
                Ok(codes)
            }
            .await;
            match result {
                Ok(return_codes) => {
                    let all_accepted = return_codes.iter().all(|code| *code == 0xff);
                    report.batches[index] = WriteBatchResult::Acknowledged { return_codes };
                    if !all_accepted {
                        break;
                    }
                }
                Err(Error::Protocol(NativeError::Rejected { code })) => {
                    report.batches[index] = WriteBatchResult::Rejected {
                        header_code: code,
                        item_count: write.expected_items,
                    };
                    break;
                }
                Err(
                    Error::NotDispatched(_)
                    | Error::ErrRequestCancelledBeforeDispatch
                    | Error::ErrAssociationUnavailableBeforeDispatch
                    | Error::Admission(_),
                ) => {
                    break;
                }
                Err(error) => {
                    report.batches[index] = WriteBatchResult::Indeterminate {
                        item_count: write.expected_items,
                        reason: control::control_diagnostic(error.to_string()),
                    };
                    break;
                }
            }
        }
        report
    }

    /// WriteVar (typed): encode provided typed values per `Variable` and send sequential batches.
    ///
    /// Only scalar writes are supported (spec.count must be 1). For Bit writes, the boolean value
    /// is encoded as a single byte 0x00/0x01; the target bit is specified by `spec.bit_index`.
    /// Encode every parameter and planned PDU before a control dispatch grant.
    pub fn prepare_write_addresses_typed(
        &self,
        items: &[(&Address, Value)],
    ) -> Result<Vec<PreparedWrite>> {
        if items.is_empty() {
            return Err(Error::ErrInvalidParam);
        }
        let mut encoded = Vec::with_capacity(items.len());
        for (address, value) in items {
            let spec = Variable::try_from(*address)?;
            if value.scalar_type() != spec.transport_size {
                return Err(Error::ErrInvalidParam);
            }
            if spec.count != 1 {
                return Err(Error::UnsupportedFeature {
                    feature: "typed write requires scalar address",
                });
            }
            let mut bytes = BytesMut::with_capacity(value.encoded_len());
            value.encode(&mut bytes)?;
            encoded.push((spec, bytes.freeze()));
        }
        let planner = self
            .planner_config
            .load()
            .as_ref()
            .map(|config| **config)
            .ok_or(Error::ErrNotActive)?;
        let plan = WritePlan::new(&planner, &encoded)?;
        let mut prepared = Vec::with_capacity(plan.batches.len());
        for batch in &plan.batches {
            let values: Vec<_> = batch
                .iter()
                .map(|(spec, data)| (*spec, data.as_ref()))
                .collect();
            prepared.push(PreparedWrite {
                payload: write_request(&values)?,
                expected_items: batch.len(),
            });
        }
        Ok(prepared)
    }

    /// Batch read a list of `Address` and decode them as typed values.
    #[cfg(test)]
    pub async fn read_addresses_typed(
        &self,
        addresses: &[&Address],
        deadline: Instant,
        cancel: impl Into<Cancellation>,
    ) -> Result<ReadResults<ReadObservation>> {
        let cancel: Cancellation = cancel.into();
        if addresses.is_empty() {
            return Ok(ReadResults::default());
        }
        let budget = ByteBudget::try_new(16 * 1024 * 1024).map_err(|_| Error::PlanAdmission)?;
        let mut lease = ByteLease::new(budget);
        let (plan, frames) = self.compile_read_plan(addresses, &mut lease)?;
        self.execute_compiled_reads(&plan, &frames, deadline, cancel)
            .await
    }
}

/// Create a new S7 session and event loop with a pre-connected TcpStream (IEC104-aligned)
impl Connection {
    pub fn with_stream(
        config: Arc<ConnectionConfig>,
        stream: impl S7Stream + 'static,
    ) -> (Arc<Connection>, ConnectionTask) {
        let cancel = CancellationToken::new();
        let session = Connection::new(Arc::clone(&config), cancel);
        let ev = ConnectionTask {
            session: Arc::clone(&session),
            config: Arc::clone(&config),
            transport: Box::new(stream),
        };
        (session, ev)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/connection.rs"]
mod tests;
