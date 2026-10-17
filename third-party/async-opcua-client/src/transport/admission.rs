//! Pending native requests retain count admission until every actual owner exits.

use std::{num::NonZeroUsize, sync::Arc, time::Instant};

use opcua_core::{RequestMessage, ResponseMessage};
use opcua_types::StatusCode;
use tokio::sync::{oneshot, OwnedSemaphorePermit};

use crate::transport::OutgoingMessage;

/// One association's finite service, Publish and channel-maintenance admission.
#[derive(Clone)]
pub struct RequestSend {
    outgoing: tokio::sync::mpsc::Sender<OutgoingMessage>,
    service: Arc<tokio::sync::Semaphore>,
    publish: Arc<tokio::sync::Semaphore>,
    maintenance: Arc<tokio::sync::Semaphore>,
}

impl RequestSend {
    /// Default simultaneous ordinary service work, excluding Publish and maintenance.
    pub const DEFAULT_SERVICE_LIMIT: NonZeroUsize = NonZeroUsize::MIN.saturating_add(63);
    /// One renewal and one close retain independent progress under service saturation.
    const MAINTENANCE_LIMIT: usize = 2;

    /// Construct a finite queue with the same maximum total as its owning lanes.
    pub(crate) fn new(
        service: NonZeroUsize,
        publish: NonZeroUsize,
    ) -> Result<(Self, tokio::sync::mpsc::Receiver<OutgoingMessage>), StatusCode> {
        let capacity = service
            .get()
            .checked_add(publish.get())
            .and_then(|value| value.checked_add(Self::MAINTENANCE_LIMIT))
            .filter(|value| {
                *value <= tokio::sync::Semaphore::MAX_PERMITS && u32::try_from(*value).is_ok()
            })
            .ok_or(StatusCode::BadOutOfRange)?;
        let (outgoing, receive) = tokio::sync::mpsc::channel(capacity);
        Ok((
            Self {
                outgoing,
                service: Arc::new(tokio::sync::Semaphore::new(service.get())),
                publish: Arc::new(tokio::sync::Semaphore::new(publish.get())),
                maintenance: Arc::new(tokio::sync::Semaphore::new(Self::MAINTENANCE_LIMIT)),
            },
            receive,
        ))
    }

    /// Reserve before renewal, queue insertion or retaining a native request.
    pub(crate) fn admit(
        &self,
        request: &RequestMessage,
    ) -> Result<Arc<RequestAdmission>, StatusCode> {
        let lane = match request {
            RequestMessage::Publish(_) => &self.publish,
            RequestMessage::OpenSecureChannel(_) | RequestMessage::CloseSecureChannel(_) => {
                &self.maintenance
            }
            _ => &self.service,
        };
        Arc::clone(lane)
            .try_acquire_owned()
            .map(RequestAdmission::new)
            .map_err(|_| StatusCode::BadTcpNotEnoughResources)
    }

    /// Enqueue only work that already owns one of the exact lane credits.
    pub(crate) fn enqueue(&self, message: OutgoingMessage) -> Result<(), StatusCode> {
        self.outgoing
            .try_send(message)
            .map_err(|error| match error {
                tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                    StatusCode::BadConnectionClosed
                }
                tokio::sync::mpsc::error::TrySendError::Full(_) => {
                    StatusCode::BadTcpNotEnoughResources
                }
            })
    }

    /// Payloads physically retained by the association's outgoing queue.
    #[cfg(test)]
    pub(super) fn queue_len(&self) -> usize {
        self.outgoing.max_capacity() - self.outgoing.capacity()
    }
}

/// An admitted queue handoff with its association-owned request identifier.
pub struct AdmittedRequest {
    /// The request payload awaiting native encoding.
    pub request: RequestMessage,
    /// An identifier that is never reused within this association.
    pub request_id: u32,
    /// The original absolute deadline, preserved through encoding and writing.
    pub deadline: Instant,
    /// Declared after the payload so abandoned handoffs release ownership first.
    /// Custom transports retain this opaque charge with their encoded send owner.
    pub admission: Arc<RequestAdmission>,
}

/// An unforgeable count charge for one admitted native request.
#[derive(Debug)]
pub struct RequestAdmission {
    /// Dropped only after queued work, transport send and reply owners are gone.
    _permit: OwnedSemaphorePermit,
}

impl RequestAdmission {
    /// Bind the exact lane permit to the resulting request lifetime.
    pub(crate) fn new(permit: OwnedSemaphorePermit) -> Arc<Self> {
        Arc::new(Self { _permit: permit })
    }
}

/// A reply and its admission remain together until the observer accepts or drops it.
#[derive(Debug)]
pub struct RequestResponse {
    /// The native reply or terminal transport failure.
    pub result: Result<ResponseMessage, StatusCode>,
    /// Retained after publication, including when the observer has not been polled.
    pub(crate) admission: Arc<RequestAdmission>,
}

/// The sole reply publisher, owning admission independently of the caller future.
#[derive(Debug)]
pub struct ReplySender {
    sender: oneshot::Sender<RequestResponse>,
    admission: Arc<RequestAdmission>,
}

impl ReplySender {
    /// Create the reply owner from an already admitted native request.
    pub(crate) fn new(
        sender: oneshot::Sender<RequestResponse>,
        admission: Arc<RequestAdmission>,
    ) -> Self {
        Self { sender, admission }
    }

    /// Transfer the final credit with the reply; abandoned observers drop both.
    pub fn complete(self, result: Result<ResponseMessage, StatusCode>) {
        let Self { sender, admission } = self;
        let _ = sender.send(RequestResponse { result, admission });
    }

    /// Whether the caller has dropped its response observer.
    pub fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }

    /// Observe cancellation without giving up the actual transport's count charge.
    pub async fn closed(&mut self) {
        self.sender.closed().await;
    }
}
