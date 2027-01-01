//! Bounded transport ownership over the runtime-free native MC transaction owner.

use mpsc::{Receiver as MpscReceiver, Sender as MpscSender};
use oneshot::Sender;
use serde_json::Value;
use watch::{Receiver, Sender as WatchSender};
mod io;
mod write_guard;
pub mod write_report;

use self::write_report::{WriteFrameResult, WriteReport};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use ng_gateway_sdk::{
    cancellation::Cancellation,
    control,
    error::{DriverError, DriverResult},
};

#[cfg(test)]
use ng_proto_mc::planner::{ReadPlan, ReadResult, ReadSpec};
use ng_proto_mc::{
    command::Access,
    error::Error as ErrorError,
    frame::{Route, Status},
    planner::{Limits, ReadFrame, ReadReply, WriteFrame, WritePlan, WriteSpec},
    transaction::Prepared,
};
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot, watch, AcquireError, OwnedSemaphorePermit, Semaphore},
    time,
};
use tokio_util::sync::CancellationToken;

/// Connected transport owned by exactly one attempt-scoped I/O task.
trait McStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> McStream for T {}

/// Adapter policy validated before a transport is opened or a queue is allocated.
#[derive(Debug, Clone)]
pub struct ConnectionConfig {
    /// Complete native planner/resource profile.
    pub limits: Limits,
    /// Original route used for every request and qualified response.
    pub route: Route,
    /// Native monitoring timer, in 250 ms units.
    pub monitoring_timer: u16,
    /// Per-frame receive budget, additionally bounded by the original operation deadline.
    pub read_timeout: Duration,
    /// Per-frame send budget, additionally bounded by the original operation deadline.
    pub write_timeout: Duration,
    /// Active plus waiting request count bound.
    pub queue_items: usize,
    /// Actual active plus waiting outbound wire-byte bound.
    pub queue_bytes: usize,
}

impl ConnectionConfig {
    /// Reject unusable capacities and time budgets before allocating owner state.
    pub fn validate(&self) -> DriverResult<()> {
        self.limits.validate().map_err(configuration)?;
        let now = Instant::now();
        if self.queue_items == 0
            || self.queue_items > Semaphore::MAX_PERMITS
            || self.queue_bytes < self.limits.frame_bytes
            || self.queue_bytes > u32::MAX as usize
            || self.queue_bytes > Semaphore::MAX_PERMITS
            || self.monitoring_timer == 0
            || self.read_timeout.is_zero()
            || self.write_timeout.is_zero()
            || now.checked_add(self.read_timeout).is_none()
            || now.checked_add(self.write_timeout).is_none()
        {
            return Err(DriverError::ConfigurationError(
                "invalid MC queue or time budget".into(),
            ));
        }
        Ok(())
    }
}

/// Lifecycle of the single connected transport owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionLifecycle {
    /// The task has not yet taken ownership of its connected transport.
    Idle,
    /// The admitted binary transport is ready for a native request.
    Active,
    /// All owned transport resources have been dropped.
    Closed,
    /// The association ended with a protocol or transport failure.
    Failed,
}

/// Actual complete native reply, retaining original status and error information.
#[derive(Debug)]
struct Reply {
    status: Status,
    payload: Bytes,
    received_at: DateTime<Utc>,
}

/// Actual owner failure, including proof that no byte reached the transport.
#[derive(Debug)]
struct RequestFailure {
    attempted: bool,
    reason: String,
}

impl RequestFailure {
    /// Queue admission has not granted physical send ownership.
    fn unsent(reason: impl Into<String>) -> Self {
        Self {
            attempted: false,
            reason: reason.into(),
        }
    }
}

/// Dropping an awaiting caller revokes its child send capability at the actual socket fence.
struct PendingRequest {
    cancel: Cancellation,
}

impl Drop for PendingRequest {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Count, byte and serial-window permits live until the actual owner finishes this request.
struct Request {
    prepared: Prepared,
    deadline: Instant,
    cancel: Cancellation,
    response: Sender<Result<Reply, RequestFailure>>,
    _slots: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
    _window: OwnedSemaphorePermit,
}

/// An encoded observation capability cannot carry a prepared control write.
#[derive(Debug, Clone)]
pub(crate) struct PreparedRead(Prepared);

impl PreparedRead {
    /// Return the encoded wire frame length in bytes.
    pub(crate) fn wire_len(&self) -> usize {
        self.0.bytes().len()
    }
}

/// Entirely encoded original write sequence; no application validation occurs after dispatch.
pub struct PreparedWrites {
    requests: Vec<Prepared>,
}

impl PreparedWrites {
    /// Transmission stops at the first error. A complete acknowledged prefix,
    /// unsent suffix and one maximal rejection dominate each outcome.
    pub(crate) fn completion_bound(&self) -> Value {
        let count = self.requests.len();
        let mut frames = Vec::with_capacity(count + 1);
        frames.extend((0..count).map(|_| WriteFrameResult::Acknowledged));
        frames.push(WriteFrameResult::Rejected {
            end_code: u16::MAX,
            abnormal_code: Some(u8::MAX),
            error_information: Bytes::from(vec![u8::MAX; write_report::ERROR_PREFIX]),
            information_bytes: usize::MAX,
        });
        serde_json::json!({"protocol":"mc","acceptedRequests":count,"rejectedRequests":count,
            "indeterminateRequests":count,"notAttemptedRequests":count,"frames":frames})
    }
}

/// Published association handle. Transport mutation remains exclusively in its event loop.
pub struct Connection {
    config: Arc<ConnectionConfig>,
    tx: MpscSender<Request>,
    cancel: CancellationToken,
    lifecycle: Receiver<ConnectionLifecycle>,
    slots: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    window: Arc<Semaphore>,
}

/// Attempt-scoped task owns its mailbox, native transaction state and connected transport.
pub struct ConnectionTask {
    session: Arc<Connection>,
    receiver: MpscReceiver<Request>,
    lifecycle: WatchSender<ConnectionLifecycle>,
    stream: Box<dyn McStream>,
}

impl Connection {
    /// Validate and bind one connected transport to one shared cancellation owner.
    pub fn with_stream<T>(
        config: Arc<ConnectionConfig>,
        stream: T,
    ) -> DriverResult<(Arc<Self>, ConnectionTask)>
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        config.validate()?;
        let (tx, receiver) = mpsc::channel(config.queue_items);
        let (lifecycle, lifecycle_rx) = watch::channel(ConnectionLifecycle::Idle);
        let session = Arc::new(Self {
            slots: Arc::new(Semaphore::new(config.queue_items)),
            bytes: Arc::new(Semaphore::new(config.queue_bytes)),
            window: Arc::new(Semaphore::new(1)),
            config,
            tx,
            cancel: CancellationToken::new(),
            lifecycle: lifecycle_rx,
        });
        let event_loop = ConnectionTask {
            session: Arc::clone(&session),
            receiver,
            lifecycle,
            stream: Box::new(stream),
        };
        Ok((session, event_loop))
    }

    /// Subscribe to lifecycle facts for supervision and owner joining.
    pub fn lifecycle(&self) -> Receiver<ConnectionLifecycle> {
        self.lifecycle.clone()
    }

    /// Await actual transport-owner activation or a terminal state.
    pub async fn wait_for_active(&self) -> bool {
        let mut lifecycle = self.lifecycle();
        let active = match lifecycle
            .wait_for(|state| *state != ConnectionLifecycle::Idle)
            .await
        {
            Ok(state) => *state == ConnectionLifecycle::Active,
            Err(_) => false,
        };
        active
    }

    /// Cancel the same token polled by the actual task; joining belongs to the attempt owner.
    pub fn shutdown(&self) {
        self.cancel.cancel();
        self.slots.close();
        self.bytes.close();
        self.window.close();
    }

    /// Prequalify and encode the complete original control sequence before Core's send fence.
    pub fn prepare_writes(&self, specs: &[WriteSpec]) -> DriverResult<PreparedWrites> {
        let plan = WritePlan::new(self.config.limits, specs).map_err(configuration)?;
        let requests = plan
            .frames()
            .iter()
            .map(|frame| {
                Prepared::write(
                    frame,
                    self.config.limits.format,
                    self.config.route,
                    self.config.monitoring_timer,
                    if matches!(frame, WriteFrame::BitRandom(_)) {
                        self.config.limits.random_bit_items
                    } else {
                        self.config.limits.random_write_weight
                    },
                    self.config.limits.frame_bytes,
                )
                .map_err(configuration)
            })
            .collect::<DriverResult<Vec<_>>>()?;
        Ok(PreparedWrites { requests })
    }

    /// Preserve earlier qualified acknowledgements and a provably unsent tail on failure.
    pub async fn send_prepared_writes(
        &self,
        prepared: PreparedWrites,
        deadline: Instant,
        cancel: impl Into<Cancellation>,
    ) -> WriteReport {
        let cancel: Cancellation = cancel.into();
        let count = prepared.requests.len();
        let mut frames = Vec::with_capacity(count);
        for request in prepared.requests {
            let result = match self.request(request, deadline, cancel.clone()).await {
                Ok(reply) if reply.status.code == 0 => WriteFrameResult::Acknowledged,
                Ok(reply) => WriteFrameResult::Rejected {
                    end_code: reply.status.code,
                    abnormal_code: reply.status.abnormal,
                    information_bytes: reply.payload.len(),
                    error_information: Bytes::copy_from_slice(
                        &reply.payload[..reply.payload.len().min(write_report::ERROR_PREFIX)],
                    ),
                },
                Err(failure) if failure.attempted => WriteFrameResult::Indeterminate {
                    reason: control::control_diagnostic(failure.reason),
                },
                Err(_) => WriteFrameResult::NotAttempted,
            };
            let accepted = matches!(result, WriteFrameResult::Acknowledged);
            frames.push(result);
            if !accepted {
                break;
            }
        }
        frames.resize_with(count, || WriteFrameResult::NotAttempted);
        WriteReport { frames }
    }

    /// Independent/fault tests exercise complete native projection without a second production facade.
    #[cfg(test)]
    pub async fn read(
        &self,
        specs: &[ReadSpec],
        deadline: Instant,
        cancel: impl Into<Cancellation>,
    ) -> DriverResult<Vec<(ReadResult, Option<DateTime<Utc>>)>> {
        let cancel: Cancellation = cancel.into();
        let plan = ReadPlan::new(self.config.limits, specs).map_err(configuration)?;
        let requests = self.prepare_reads(plan.frames())?;
        let mut replies = Vec::with_capacity(requests.len());
        let mut reception_times = Vec::with_capacity(requests.len());
        for request in requests {
            let (reply, received_at) = self.read_request(request, deadline, cancel.clone()).await;
            let unavailable = matches!(reply, ReadReply::Unavailable);
            replies.push(reply);
            reception_times.push(received_at);
            if unavailable {
                break;
            }
        }
        Ok(plan
            .project(&replies)
            .into_iter()
            .zip(plan.frame_indices())
            .map(|(result, frame)| (result, reception_times.get(frame).copied().flatten()))
            .collect())
    }

    /// Encode one complete canonical operation before its frames are distributed to the pool.
    pub(crate) fn prepare_reads(&self, frames: &[ReadFrame]) -> DriverResult<Vec<PreparedRead>> {
        if frames.len() > self.config.limits.frames {
            return Err(DriverError::ValidationError(
                "MC read exceeds the operation frame budget".into(),
            ));
        }
        let mut retained = 0usize;
        let mut requests = Vec::with_capacity(frames.len());
        for frame in frames {
            retained = retained
                .checked_add(frame.payload_bytes())
                .filter(|bytes| *bytes <= self.config.limits.retained_bytes)
                .ok_or_else(|| {
                    DriverError::ValidationError(
                        "MC read exceeds the complete operation byte budget".into(),
                    )
                })?;
            let valid = match frame {
                ReadFrame::Batch(batch) => {
                    batch.addressing == self.config.limits.addressing
                        && batch.points
                            <= if batch.access == Access::Bits {
                                self.config.limits.batch_bits
                            } else {
                                self.config.limits.batch_words
                            }
                }
                ReadFrame::Random(read) => read.addressing == self.config.limits.addressing,
            };
            if !valid {
                return Err(DriverError::ValidationError(
                    "MC read plan belongs to another target profile".into(),
                ));
            }
            requests.push(PreparedRead(
                Prepared::read(
                    frame,
                    self.config.limits.format,
                    self.config.route,
                    self.config.monitoring_timer,
                    self.config.limits.random_read_items,
                    self.config.limits.frame_bytes,
                )
                .map_err(configuration)?,
            ));
        }
        Ok(requests)
    }

    /// A single actual frame has one qualified reception time, shared by all of its projections.
    pub(crate) async fn read_request(
        &self,
        request: PreparedRead,
        deadline: Instant,
        cancel: impl Into<Cancellation>,
    ) -> (ReadReply, Option<DateTime<Utc>>) {
        let cancel: Cancellation = cancel.into();
        match self.request(request.0, deadline, cancel).await {
            Ok(reply) if reply.status.code == 0 => {
                (ReadReply::Data(reply.payload), Some(reply.received_at))
            }
            Ok(reply) => (ReadReply::Rejected(reply.status), None),
            Err(failure) => {
                tracing::debug!(attempted = failure.attempted, reason = %failure.reason, "MC read transaction unavailable");
                (ReadReply::Unavailable, None)
            }
        }
    }

    /// Admit count and bytes before serial-window waiting, all against the original deadline.
    async fn request(
        &self,
        prepared: Prepared,
        deadline: Instant,
        cancel: impl Into<Cancellation>,
    ) -> Result<Reply, RequestFailure> {
        let cancel: Cancellation = cancel.into();
        let wire_bytes = u32::try_from(prepared.bytes().len())
            .map_err(|_| RequestFailure::unsent("outbound byte capacity exceeded"))?;
        let admission = async {
            let slots = Arc::clone(&self.slots).acquire_owned().await?;
            let bytes = Arc::clone(&self.bytes)
                .acquire_many_owned(wire_bytes)
                .await?;
            let window = Arc::clone(&self.window).acquire_owned().await?;
            Ok::<_, AcquireError>((slots, bytes, window))
        };
        let (slots, bytes, window) = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(RequestFailure::unsent("association closed")),
            _ = cancel.cancelled() => return Err(RequestFailure::unsent("original request cancelled before send")),
            result = time::timeout_at(deadline.into(), admission) => match result {
                Ok(Ok(permits)) if Instant::now() < deadline => permits,
                _ => return Err(RequestFailure::unsent("original request expired or admission closed before send")),
            },
        };
        let cancel = cancel
            .request()
            .map_err(|error| RequestFailure::unsent(error.to_string()))?;
        let _pending = PendingRequest {
            cancel: cancel.clone(),
        };
        let (response, receiver) = oneshot::channel();
        let request = Request {
            prepared,
            deadline,
            cancel,
            response,
            _slots: slots,
            _bytes: bytes,
            _window: window,
        };
        // The serial-window permit proves the mailbox has no earlier admitted request.
        self.tx
            .try_send(request)
            .map_err(|_| RequestFailure::unsent("association mailbox closed or unavailable"))?;
        receiver.await.map_err(|_| RequestFailure {
            attempted: true,
            reason: "actual MC transport owner ended without a receipt".into(),
        })?
    }
}

/// Preserve exact native validation as an adapter configuration error before I/O.
fn configuration(error: ErrorError) -> DriverError {
    DriverError::ValidationError(format!("MC native: {error}"))
}

/// The transport owner retains native field context instead of reducing it to a generic failure.
fn native_io(error: ErrorError) -> IoError {
    IoError::new(StdErrorKind::InvalidData, error)
}

#[cfg(test)]
#[path = "../../tests/unit/connection/control.rs"]
mod control_tests;

#[cfg(test)]
#[path = "../../tests/unit/connection/reference.rs"]
mod reference_tests;
