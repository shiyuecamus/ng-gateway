//! Core ingress admission preserves the durable-control boundary before protocol acknowledgement.

use ng_gateway_models::broker::IngressReceipt;
use ng_gateway_sdk::{northward::event_ingress::NorthwardEventSender, northward::NorthwardInput};
use tokio::time;

use std::{
    error::Error as StdError,
    fmt::{Display, Formatter, Result as FmtResult},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// Failure to confirm host ownership or durable registration; no execution outcome is inferred.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IngressFailure {
    /// Session cancellation relinquishes only this observer.
    Cancelled,
    /// Host admission or persistence capacity was unavailable.
    Unavailable,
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
            Self::Cancelled => "subscription cancelled",
            Self::Unavailable => "host cannot currently admit this control",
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
        input: NorthwardInput,
    ) -> Result<IngressReceipt, IngressFailure> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(IngressFailure::Cancelled),
            result = time::timeout(self.registration_timeout, self.sender.forward(input)) => {
                match result {
                    Err(_) => Err(IngressFailure::Deadline),
                    Ok(Err(_)) => Err(IngressFailure::Closed),
                    Ok(Ok(IngressReceipt::Unknown)) => Err(IngressFailure::NotRegistered),
                    Ok(Ok(IngressReceipt::Unavailable)) => Err(IngressFailure::Unavailable),
                    Ok(Ok(proof)) => Ok(proof),
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ingress.rs"]
mod tests;
