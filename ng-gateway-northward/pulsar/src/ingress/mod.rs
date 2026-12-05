//! Core ingress admission preserves the durable-control boundary before protocol acknowledgement.

use ng_gateway_sdk::{
    northward::event_ingress::NorthwardEventSender,
    northward::{NorthwardEvent, NorthwardIngress},
};
use tokio::time;

use std::{
    error::Error as StdError,
    fmt::{Display, Formatter, Result as FmtResult},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// Exact local milestone reached before the subscription applies its acknowledgement policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IngressOutcome {
    /// A non-control event is owned by the host queue.
    Queued,
    /// Core returned the operation ID of a durably registered control.
    DurablyRegistered,
    /// The original attempt ended without confirming ingress.
    Cancelled,
}

/// Failure to confirm host ownership or durable registration; no execution outcome is inferred.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IngressFailure {
    /// Host ingress closed before accepting the event.
    Closed,
    /// Core rejected or abandoned the control without returning a durable operation ID.
    NotRegistered,
    /// The observation deadline expired; late registration or execution remains possible.
    Deadline,
}

impl Display for IngressFailure {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter.write_str(match self {
            Self::Closed => "Core ingress closed before admission",
            Self::NotRegistered => "Core did not durably register control",
            Self::Deadline => {
                "Core ingress or durable registration timed out; outcome remains unconfirmed"
            }
        })
    }
}

impl StdError for IngressFailure {}

/// Borrow the original bounded queue, cancellation and configured registration deadline.
pub(crate) struct CoreIngress<'a> {
    /// Existing original host ingress; no replacement queue is created.
    pub(crate) sender: &'a NorthwardEventSender,
    /// Original subscription attempt cancellation.
    pub(crate) cancel: &'a CancellationToken,
    /// Covers queue admission and the durable registration receipt, not physical completion.
    pub(crate) registration_timeout: Duration,
}

impl CoreIngress<'_> {
    /// Transfer the event once and await the exact host milestone required by its kind.
    pub(crate) async fn forward(
        &self,
        event: NorthwardEvent,
    ) -> Result<IngressOutcome, IngressFailure> {
        let (event, receipt) = NorthwardIngress::awaiting_durable_control(event);
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Ok(IngressOutcome::Cancelled),
            result = time::timeout(self.registration_timeout, async {
                self.sender.send(event).await.map_err(|_| IngressFailure::Closed)?;
                if let Some(receipt) = receipt {
                    let operation_id = receipt.await.map_err(|_| IngressFailure::NotRegistered)?;
                    tracing::debug!(%operation_id, "Pulsar control durably registered by Core");
                    Ok(IngressOutcome::DurablyRegistered)
                } else {
                    Ok(IngressOutcome::Queued)
                }
            }) => result.map_err(|_| IngressFailure::Deadline)?,
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ingress.rs"]
mod tests;
