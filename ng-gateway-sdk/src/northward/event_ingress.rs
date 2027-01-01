//! Local and installed native publishers for the same application ingress.

use super::{model::WritePoint, NorthwardEvent, NorthwardIngress, NorthwardInput};
use crate::{
    allocation::Shared,
    error::{NorthwardError, NorthwardResult},
    ffi::ingress::{NativeIngressReservation, NativeNorthwardIngress},
};
use mpsc::{Permit, Sender};
use ng_gateway_models::broker::IngressReceipt;

use tokio::sync::mpsc;

/// One application's local queue or retained native ingress.
#[derive(Clone)]
pub enum NorthwardEventSender {
    Local(Sender<NorthwardIngress>),
    Native(Shared<NativeNorthwardIngress>),
}

impl From<Sender<NorthwardIngress>> for NorthwardEventSender {
    fn from(sender: Sender<NorthwardIngress>) -> Self {
        Self::Local(sender)
    }
}

impl NorthwardEventSender {
    /// Await the host decision for a control. A closed receipt is always
    /// ambiguous, even if the local queue successfully accepted its payload.
    pub async fn forward(&self, input: NorthwardInput) -> NorthwardResult<IngressReceipt> {
        match self {
            Self::Local(sender) => {
                let (ingress, wait) = NorthwardIngress::open(input);
                sender
                    .send(ingress)
                    .await
                    .map_err(|_| NorthwardError::NotConnected)?;
                Ok(match wait {
                    Some(wait) => wait.await.unwrap_or(IngressReceipt::Unknown),
                    None => IngressReceipt::Queued,
                })
            }
            Self::Native(sender) => sender.forward(input).await,
        }
    }

    /// Wait only for one actual queue slot; the caller rechecks cancellation before publish.
    pub async fn reserve_write(&self) -> NorthwardResult<WriteResponsePermit<'_>> {
        match self {
            Self::Local(sender) => sender
                .reserve()
                .await
                .map(WriteResponsePermit::Local)
                .map_err(|_| NorthwardError::NotConnected),
            Self::Native(sender) => sender
                .reserve_write()
                .await
                .map(WriteResponsePermit::Native),
        }
    }

    /// Check whether the original application's ingress still accepts calls.
    pub fn is_closed(&self) -> bool {
        match self {
            Self::Local(sender) => sender.is_closed(),
            Self::Native(sender) => sender.is_closed(),
        }
    }
}

/// One reserved write whose terminal service response has a separate waiting owner.
pub enum WriteResponsePermit<'sender> {
    Local(Permit<'sender, NorthwardIngress>),
    Native(NativeIngressReservation<'sender>),
}

impl WriteResponsePermit<'_> {
    /// Consume the original held slot in one synchronous publication.
    pub fn submit(self, request: WritePoint) -> NorthwardResult<()> {
        match self {
            Self::Local(permit) => {
                permit.send(NorthwardEvent::WritePoint(request).into());
                Ok(())
            }
            Self::Native(permit) => permit.submit(request),
        }
    }
}
