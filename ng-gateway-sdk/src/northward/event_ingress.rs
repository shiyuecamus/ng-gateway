//! Local and installed native publishers for the same application ingress.

use super::{NorthwardEvent, NorthwardIngress};
use crate::{
    allocation::Shared,
    error::{NorthwardError, NorthwardResult},
    ffi::ingress::{NativeIngressReservation, NativeNorthwardIngress},
};
use mpsc::{Permit, Sender};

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
    /// Transfer an event to the installed app. Its optional receipt confirms durable registration.
    pub async fn send(&self, ingress: NorthwardIngress) -> NorthwardResult<()> {
        match self {
            Self::Local(sender) => sender
                .send(ingress)
                .await
                .map_err(|_| NorthwardError::NotConnected),
            Self::Native(sender) => {
                let durable = ingress.receipt.is_some();
                match sender.forward(ingress).await {
                    // The queue accepted the event. The separate durable waiter has already closed.
                    Err(NorthwardError::ControlReceiptMissing) if durable => Ok(()),
                    result => result,
                }
            }
        }
    }

    /// Wait only for one actual queue slot; the caller rechecks cancellation before publish.
    pub async fn reserve(&self) -> NorthwardResult<NorthwardEventPermit<'_>> {
        match self {
            Self::Local(sender) => sender
                .reserve()
                .await
                .map(NorthwardEventPermit::Local)
                .map_err(|_| NorthwardError::NotConnected),
            Self::Native(sender) => sender.reserve().await.map(NorthwardEventPermit::Native),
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

/// One exclusive slot in the originating application's queue.
pub enum NorthwardEventPermit<'sender> {
    Local(Permit<'sender, NorthwardIngress>),
    Native(NativeIngressReservation<'sender>),
}

impl NorthwardEventPermit<'_> {
    /// Consume the original held slot in one synchronous publication.
    pub fn send(self, event: NorthwardEvent) -> NorthwardResult<()> {
        match self {
            Self::Local(permit) => {
                permit.send(event.into());
                Ok(())
            }
            Self::Native(permit) => permit.send(event),
        }
    }
}
