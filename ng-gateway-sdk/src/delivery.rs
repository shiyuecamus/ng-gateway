//! Bounded admission and asynchronous northward delivery confirmation.

use crate::{
    admission::DataLease,
    allocation::{BackingOwner, Shared},
    error::{NorthwardError, NorthwardResult},
    northward::NorthwardData,
};
use oneshot::{Receiver, Sender};

use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    sync::Arc,
    time::Instant,
};
use tokio::sync::oneshot;
use uuid::Uuid;

/// An immutable delivery payload and any receiving responsibility it carries.
/// Native consumers retain this owner while using samples or response fields.
#[derive(Clone, Debug)]
pub struct DeliveryPayload(PayloadOwner);

#[derive(Clone, Debug)]
enum PayloadOwner {
    Original(Arc<NorthwardData>),
    Received(Shared<BackingOwner<NorthwardData, Shared<DataLease>>>),
}

impl DeliveryPayload {
    pub(crate) fn received(value: Shared<BackingOwner<NorthwardData, Shared<DataLease>>>) -> Self {
        Self(PayloadOwner::Received(value))
    }
}

impl From<Arc<NorthwardData>> for DeliveryPayload {
    fn from(value: Arc<NorthwardData>) -> Self {
        Self(PayloadOwner::Original(value))
    }
}

impl AsRef<NorthwardData> for DeliveryPayload {
    fn as_ref(&self) -> &NorthwardData {
        match &self.0 {
            PayloadOwner::Original(data) => data,
            PayloadOwner::Received(data) => data,
        }
    }
}

/// One immutable delivery attempt, owned by the host until confirmed.
#[derive(Debug, Clone)]
pub struct DeliveryRequest {
    /// Host-generated identity correlating the attempt with pending revisions.
    pub delivery_id: Uuid,
    /// Immutable data selected for this attempt.
    pub data: DeliveryPayload,
    /// Absolute deadline including admission and transport confirmation.
    pub deadline: Instant,
    /// Host-reserved upper bound for all encoded messages in this attempt.
    pub max_payload_bytes: usize,
}

impl DeliveryRequest {
    /// Check the canonical encoded size without allocating an encoded copy.
    pub fn validate_json_budget(&self) -> NorthwardResult<usize> {
        let mut counter = BudgetCounter {
            written: 0,
            limit: self.max_payload_bytes,
        };
        serde_json::to_writer(&mut counter, self.data.as_ref()).map_err(|error| {
            NorthwardError::SerializationError {
                reason: format!(
                    "delivery exceeds its reserved JSON budget or cannot encode: {error}"
                ),
            }
        })?;
        Ok(counter.written)
    }
}

struct BudgetCounter {
    written: usize,
    limit: usize,
}

impl Write for BudgetCounter {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        let remaining = self.limit.saturating_sub(self.written);
        if bytes.len() > remaining {
            return Err(IoError::other("delivery byte budget exhausted"));
        }
        self.written += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

/// The actual boundary reached by a delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryConfirmation {
    /// Every QoS 0 message was flushed to the transport; no broker acknowledgement exists.
    TransportFlushed,
    /// The remote broker acknowledged every message in the attempt.
    BrokerAcknowledged,
    /// The local server applied the complete update to its address space.
    AppliedLocally,
    /// The sink configuration intentionally excludes this data class.
    NotApplicable,
}

/// Terminal evidence for a delivery attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryReceipt {
    /// Identity of the confirmed attempt.
    pub delivery_id: Uuid,
    /// Evidence boundary; never an intermediate queue admission.
    pub confirmation: DeliveryConfirmation,
}

/// A delivery did not reach a confirmed boundary; it may already have been sent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeliveryError {
    /// Keep the native admission cause without allocating its original transient text.
    #[error("transient delivery failure: Memory admission refused: {kind}")]
    ReceivingCapacity { kind: StdErrorKind },
    /// The transport association ended before confirmation.
    #[error("delivery session disconnected")]
    Disconnected,
    /// The absolute confirmation deadline elapsed.
    #[error("delivery confirmation timed out")]
    TimedOut,
    /// A retryable native transport or applier failure.
    #[error("transient delivery failure: {0}")]
    Transient(String),
    /// A different payload revision can repair this rejection without a configuration change.
    #[error("delivery payload rejected: {0}")]
    PayloadRejected(String),
    /// Configuration, credentials or policy must be explicitly repaired before retrying.
    #[error("delivery configuration rejected: {0}")]
    ConfigurationRejected(String),
    /// The owner ended without producing a terminal receipt.
    #[error("delivery completion cancelled")]
    Cancelled,
}

impl DeliveryError {
    /// A content or configuration rejection is terminal for the matching repair scope.
    pub fn is_rejected(&self) -> bool {
        matches!(
            self,
            Self::PayloadRejected(_) | Self::ConfigurationRejected(_)
        )
    }
}

/// Accepted admission with a separately awaited terminal result.
#[derive(Debug)]
pub struct DeliveryTicket {
    /// Host-generated attempt identity.
    pub delivery_id: Uuid,
    completion: Receiver<Result<DeliveryReceipt, DeliveryError>>,
}

impl DeliveryTicket {
    /// Reserve the single completion slot before admitting work.
    pub fn pair(delivery_id: Uuid) -> (Self, DeliveryCompletion) {
        let (sender, completion) = oneshot::channel();
        (
            Self {
                delivery_id,
                completion,
            },
            DeliveryCompletion {
                delivery_id,
                sender,
            },
        )
    }

    /// Await terminal evidence independently of the submission mailbox.
    pub async fn wait(self) -> Result<DeliveryReceipt, DeliveryError> {
        self.completion
            .await
            .map_err(|_| DeliveryError::Cancelled)?
    }
}

/// Single-use completion owner held by the native delivery/applier task.
#[derive(Debug)]
pub struct DeliveryCompletion {
    delivery_id: Uuid,
    sender: Sender<Result<DeliveryReceipt, DeliveryError>>,
}

impl DeliveryCompletion {
    /// Finish exactly once; a dropped receiver does not change the transport result.
    pub fn complete(self, result: Result<DeliveryConfirmation, DeliveryError>) {
        let receipt = result.map(|confirmation| DeliveryReceipt {
            delivery_id: self.delivery_id,
            confirmation,
        });
        let _ = self.sender.send(receipt);
    }
}

#[cfg(test)]
mod tests {
    use super::{DeliveryConfirmation, DeliveryError, DeliveryPayload, DeliveryTicket};
    use crate::{
        admission::{ByteBudget, DataLease},
        allocation::{BackingOwner, Shared},
        northward::{model::DeviceConnectedData, NorthwardData},
    };

    use std::io::{ErrorKind as StdErrorKind, Result as StdResult};
    use uuid::Uuid;

    #[tokio::test]
    async fn admission_is_not_confirmation_and_owner_loss_is_failure() {
        let id = Uuid::new_v4();
        let (ticket, completion) = DeliveryTicket::pair(id);
        completion.complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        let result = ticket.wait().await;
        assert!(matches!(result, Ok(receipt) if receipt.delivery_id == id));
        let (ticket, completion) = DeliveryTicket::pair(Uuid::new_v4());
        drop(completion);
        assert_eq!(ticket.wait().await, Err(DeliveryError::Cancelled));
    }

    #[test]
    fn received_delivery_credit_retires_with_the_last_payload_owner() -> StdResult<()> {
        let original = ByteBudget::try_new(8192)?;
        let initial = original.used_bytes();
        let credit = original.reserve(1024).ok_or(StdErrorKind::OutOfMemory)?;
        let receiving = Shared::try_new(&original, || DataLease::from(credit))?;
        let owned = Shared::try_new(&original, || {
            BackingOwner::new(
                NorthwardData::DeviceConnected(DeviceConnectedData {
                    device_id: 41,
                    device_name: "leased-device".into(),
                    device_type: "fixture".into(),
                }),
                receiving,
            )
        })?;
        let payload = DeliveryPayload::received(owned);
        let alias = payload.clone();
        let published = original.used_bytes();
        assert!(published >= initial + 1024);
        drop(payload);
        assert_eq!(original.used_bytes(), published);
        assert_eq!(alias.as_ref().device_id(), 41);
        drop(alias);
        assert_eq!(original.used_bytes(), initial);
        Ok(())
    }
}
