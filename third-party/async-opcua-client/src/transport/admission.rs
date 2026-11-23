//! Native request lanes, admitted queue backing, and reply ownership.

use crate::transport::{pending::PendingRequests, OutgoingMessage};
use opcua_core::{messages::body::MessageBody, sync::RwLock, RequestMessage, ResponseMessage};
use opcua_types::{
    admission::{shared::SharedDecoded, Decoded},
    ContextOwned, StatusCode,
};
use queue::Queue;
use reply::AdmissionData;
use std::{fmt, future::poll_fn, num::NonZeroUsize, sync::Arc, time::Instant};

mod queue;
pub mod reply;

/// A dedicated native receive operation is either pending or permanently closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiveError {
    /// No message is currently available.
    Empty,
    /// Its publisher has permanently retired.
    Closed,
}

impl fmt::Display for ReceiveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "native receive is empty",
            Self::Closed => "native receive is closed",
        })
    }
}
impl std::error::Error for ReceiveError {}

#[derive(Clone, Copy)]
#[repr(usize)]
enum Lane {
    Service,
    Publish,
    Maintenance,
}

/// One association's fixed service/Publish/maintenance lanes and admitted binary queue.
pub struct RequestSend {
    pub(super) encoding_context: Arc<RwLock<ContextOwned>>,
    queue: SharedDecoded<Queue>,
}

impl Clone for RequestSend {
    fn clone(&self) -> Self {
        self.queue.retain_sender();
        Self {
            encoding_context: Arc::clone(&self.encoding_context),
            queue: self.queue.clone(),
        }
    }
}

impl Drop for RequestSend {
    fn drop(&mut self) {
        self.queue.retire_sender();
    }
}

/// The sole transport receiver also carries its preallocated pending-request storage.
pub struct RequestRecv {
    queue: SharedDecoded<Queue>,
    pub(super) pending: Option<PendingRequests>,
}

impl RequestRecv {
    /// Wait without removing a message until this receive future completes.
    pub async fn recv(&mut self) -> Option<OutgoingMessage> {
        poll_fn(|context| self.queue.poll_recv(context)).await
    }
    /// Take one buffered native handoff without waiting.
    pub fn try_recv(&mut self) -> Result<OutgoingMessage, ReceiveError> {
        self.queue.try_recv()
    }
    /// Reject new handoffs while allowing the existing queue to drain.
    pub fn close(&mut self) {
        self.queue.close();
    }
}

impl Drop for RequestRecv {
    fn drop(&mut self) {
        self.queue.discard();
    }
}

impl RequestSend {
    /// Default ordinary service work, excluding Publish and maintenance.
    pub const DEFAULT_SERVICE_LIMIT: NonZeroUsize = NonZeroUsize::MIN.saturating_add(63);
    const MAINTENANCE_LIMIT: usize = 2;

    /// Admit bounded outgoing queue and pending request storage before creating the transport.
    pub(crate) fn new(
        service: NonZeroUsize,
        publish: NonZeroUsize,
        encoding_context: Arc<RwLock<ContextOwned>>,
    ) -> Result<(Self, RequestRecv), StatusCode> {
        let capacity = service
            .get()
            .checked_add(publish.get())
            .and_then(|n| n.checked_add(Self::MAINTENANCE_LIMIT))
            .filter(|n| u32::try_from(*n).is_ok())
            .ok_or(StatusCode::BadOutOfRange)?;
        let budget = encoding_context.read().allocation_budget().clone();
        let pending = PendingRequests::new(capacity, &budget)?;
        let queue = Queue::new(
            [service.get(), publish.get(), Self::MAINTENANCE_LIMIT],
            &budget,
        )?;
        let receiver = RequestRecv {
            queue: queue.clone(),
            pending: Some(pending),
        };
        Ok((
            Self {
                encoding_context,
                queue,
            },
            receiver,
        ))
    }

    /// Reserve one slot in the native lane selected by the request kind.
    pub(crate) fn admit(&self, request: &RequestMessage) -> Result<RequestAdmission, StatusCode> {
        let lane = match request {
            RequestMessage::Publish(_) => Lane::Publish,
            RequestMessage::OpenSecureChannel(_) | RequestMessage::CloseSecureChannel(_) => {
                Lane::Maintenance
            }
            _ => Lane::Service,
        };
        self.queue.acquire(lane)?;
        let budget = self.encoding_context.read().allocation_budget().clone();
        Ok(RequestAdmission {
            inner: AdmissionData::new(self.queue.clone(), lane, &budget)?,
        })
    }

    /// Enqueue admitted content without growing or waiting for queue capacity.
    pub(crate) fn enqueue(&self, message: OutgoingMessage) -> Result<(), StatusCode> {
        self.queue.enqueue(message)
    }

    #[cfg(test)]
    pub(super) fn queue_len(&self) -> usize {
        self.queue.len()
    }
}

/// Opaque ownership of one admitted native request; no external weak observer can detach credit.
pub struct RequestAdmission {
    inner: SharedDecoded<AdmissionData>,
}

impl Clone for RequestAdmission {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl fmt::Debug for RequestAdmission {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RequestAdmission")
            .finish_non_exhaustive()
    }
}

/// Binary request and lane ownership transferred to the actual transport writer.
pub struct AdmittedRequest {
    /// Admitted service payload awaiting secure-channel framing.
    pub request: MessageBody,
    /// Association-owned identifier that is never reused.
    pub request_id: u32,
    /// Original absolute deadline.
    pub deadline: Instant,
    /// Retained until the actual writer/response owners retire.
    pub admission: RequestAdmission,
}

/// A delivered reply retains its original lane permit until the consumer releases it.
#[derive(Debug)]
pub struct RequestResponse {
    /// Typed native response or terminal failure.
    pub result: Result<Decoded<ResponseMessage>, opcua_types::Error>,
    pub(crate) admission: RequestAdmission,
}

#[cfg(test)]
mod metadata_tests {
    use super::reply::ReplySender;
    use super::*;
    use futures::FutureExt;
    use ng_gateway_runtime::admission::ByteBudget;

    /// Construct the same finite native context used at the association boundary.
    fn context(budget: &ByteBudget) -> Arc<RwLock<ContextOwned>> {
        Arc::new(RwLock::new(ContextOwned::new_default(
            opcua_types::namespaces::NamespaceMap::new(budget.clone()),
            Default::default(),
        )))
    }

    #[test]
    fn native_request_metadata_zero_quota_refuses_lane_and_queue_construction(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        let result = RequestSend::new(NonZeroUsize::MIN, NonZeroUsize::MIN, context(&budget));
        assert!(
            matches!(result, Err(StatusCode::BadEncodingLimitsExceeded)),
            "native lanes and outgoing queue allocated with zero aggregate byte admission"
        );
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn native_request_metadata_queue_and_admission_keep_actual_owner_credit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let baseline = budget.used_bytes();
        let slots = NonZeroUsize::MIN;
        let (sender, receiver) = RequestSend::new(slots, slots, context(&budget))?;
        let queue_bytes = (2 * slots.get() + RequestSend::MAINTENANCE_LIMIT)
            * std::mem::size_of::<OutgoingMessage>();
        assert!(sender.queue.is_admitted_by(&budget));
        let request: RequestMessage = opcua_types::ReadRequest::default().into();
        let admission = sender.admit(&request)?;
        assert!(admission.inner.is_admitted_by(&budget));
        let observer = admission.clone();
        assert_eq!(sender.queue.active_count(Lane::Service), 1);
        drop(admission);
        assert!(matches!(
            sender.admit(&request),
            Err(StatusCode::BadTcpNotEnoughResources)
        ));
        assert_eq!(sender.queue_len(), 0);

        drop(observer);
        let admission = sender.admit(&request)?;
        drop(sender);
        drop(receiver);
        assert!(
            budget.used_bytes() >= baseline + queue_bytes,
            "the last request owner must retain the original queue backing"
        );
        drop(admission);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }
    /// Build a real binary handoff while selecting its exact admitted native owner.
    fn outgoing(
        sender: &RequestSend,
        admission: RequestAdmission,
    ) -> Result<OutgoingMessage, StatusCode> {
        let request: RequestMessage = opcua_types::ReadRequest::default().into();
        let request =
            MessageBody::new(&request, &sender.encoding_context.read()).map_err(|e| e.status())?;
        Ok(OutgoingMessage {
            request,
            callback: None,
            deadline: Instant::now() + std::time::Duration::from_secs(5),
            admission,
        })
    }

    #[test]
    fn native_request_metadata_exact_constructor_refusal_recovers_without_retaining_partial_storage(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let measured = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let (sender, receiver) =
            RequestSend::new(NonZeroUsize::MIN, NonZeroUsize::MIN, context(&measured))?;
        let exact = measured.used_bytes();
        drop(receiver);
        drop(sender);
        assert_eq!(
            measured.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let short = ByteBudget::try_new(exact - 1).expect("test budget admission");
        assert!(matches!(
            RequestSend::new(NonZeroUsize::MIN, NonZeroUsize::MIN, context(&short)),
            Err(StatusCode::BadEncodingLimitsExceeded)
        ));
        assert_eq!(
            short.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let exact_budget = ByteBudget::try_new(exact).expect("test budget admission");
        let (sender, receiver) =
            RequestSend::new(NonZeroUsize::MIN, NonZeroUsize::MIN, context(&exact_budget))?;
        assert_eq!(exact_budget.used_bytes(), exact);
        drop(sender);
        drop(receiver);
        assert_eq!(
            exact_budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn native_request_metadata_foreign_or_replayed_handoff_cannot_consume_another_queue_slot(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let (sender, receiver) =
            RequestSend::new(NonZeroUsize::MIN, NonZeroUsize::MIN, context(&budget))?;
        let (other, other_receiver) =
            RequestSend::new(NonZeroUsize::MIN, NonZeroUsize::MIN, context(&budget))?;
        let request: RequestMessage = opcua_types::ReadRequest::default().into();
        let admission = sender.admit(&request)?;
        sender.enqueue(outgoing(&sender, admission.clone())?)?;
        assert_eq!(
            other.enqueue(outgoing(&other, admission.clone())?),
            Err(StatusCode::BadInvalidArgument)
        );
        assert_eq!(
            sender.enqueue(outgoing(&sender, admission.clone())?),
            Err(StatusCode::BadInvalidState)
        );
        assert_eq!(sender.queue_len(), 1);
        assert_eq!(other.queue_len(), 0);
        drop(receiver);
        drop(sender);
        drop(other_receiver);
        drop(other);
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        drop(admission);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[tokio::test]
    async fn native_request_metadata_reply_publication_and_abandonment_preserve_real_last_owner(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let (sender, receiver) =
            RequestSend::new(NonZeroUsize::MIN, NonZeroUsize::MIN, context(&budget))?;
        let request: RequestMessage = opcua_types::ReadRequest::default().into();
        let admission = sender.admit(&request)?;
        let (publisher, mut observer) = ReplySender::new(admission.clone())?;
        assert!((&mut observer).now_or_never().is_none());
        publisher.complete(Err(StatusCode::BadTimeout.into()));
        let response = observer.await?;
        assert!(
            matches!(response.result, Err(ref error) if error.status() == StatusCode::BadTimeout)
        );
        drop(admission);
        drop(sender);
        drop(receiver);
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        drop(response);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );

        let (sender, receiver) =
            RequestSend::new(NonZeroUsize::MIN, NonZeroUsize::MIN, context(&budget))?;
        let admission = sender.admit(&request)?;
        let (mut publisher, observer) = ReplySender::new(admission.clone())?;
        assert!(publisher.closed().now_or_never().is_none());
        drop(observer);
        publisher.closed().await;
        assert!(publisher.is_closed());
        drop(admission);
        drop(sender);
        drop(receiver);
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        drop(publisher);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[tokio::test]
    async fn native_request_metadata_receiver_close_drains_and_last_sender_wakes_without_lost_delivery(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let (sender, mut receiver) =
            RequestSend::new(NonZeroUsize::MIN, NonZeroUsize::MIN, context(&budget))?;
        assert!(receiver.recv().now_or_never().is_none());
        let request: RequestMessage = opcua_types::ReadRequest::default().into();
        sender.enqueue(outgoing(&sender, sender.admit(&request)?)?)?;
        receiver.close();
        assert!(matches!(
            sender.admit(&request),
            Err(StatusCode::BadConnectionClosed)
        ));
        assert!(receiver.recv().await.is_some());
        assert!(receiver.recv().await.is_none());
        drop(sender);
        drop(receiver);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let (sender, mut receiver) =
            RequestSend::new(NonZeroUsize::MIN, NonZeroUsize::MIN, context(&budget))?;
        assert!(receiver.recv().now_or_never().is_none());
        drop(sender);
        assert!(receiver.recv().await.is_none());
        drop(receiver);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
