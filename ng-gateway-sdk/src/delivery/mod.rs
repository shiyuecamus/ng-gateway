//! Bounded admission and asynchronous northward delivery confirmation.

pub mod output;
pub mod readback;

use self::output::Recorder;
use crate::{
    admission::DataLease,
    allocation::{BackingOwner, Shared},
    cancellation::Authority,
    delivery_view::{DeliverySelection, DeliveryView},
    ffi::northward_binary::ValidatedBinaryFrame,
    northward::NorthwardData,
};
use ng_gateway_models::generation::{RepairGeneration, RouteGeneration, SessionGeneration};
use oneshot::{Receiver, Sender};

use std::{io::ErrorKind as StdErrorKind, sync::Arc, time::Instant};
use tokio::sync::oneshot;
use uuid::Uuid;

/// An immutable delivery payload and any receiving responsibility it carries.
/// Native consumers retain this owner while borrowing [`DeliveryView`] slices.
#[derive(Clone, Debug)]
pub struct DeliveryPayload(PayloadOwner, Option<Recorder>);

#[derive(Clone, Debug)]
enum PayloadOwner {
    /// In-process host/test payload borrowing directly from `Arc<NorthwardData>`.
    Original(Arc<NorthwardData>),
    Selection(Arc<dyn DeliverySelection>),
    /// Cross-FFI zero-materialization validated binary frame (`Telemetry`/`Attributes`/`Device*`).
    CanonicalFrame(
        Shared<BackingOwner<ValidatedBinaryFrame, Shared<DataLease>>>,
        Authority,
    ),
    /// Cross-FFI owned control/alarm payload (`WritePointResponse`/`RpcResponse`/`Alarm`).
    ReceivedOwned(
        Shared<BackingOwner<NorthwardData, Shared<DataLease>>>,
        Authority,
    ),
}

impl DeliveryPayload {
    pub(crate) fn received_frame(
        value: Shared<BackingOwner<ValidatedBinaryFrame, Shared<DataLease>>>,
        cancellation: Authority,
    ) -> Self {
        Self(PayloadOwner::CanonicalFrame(value, cancellation), None)
    }

    pub(crate) fn received_owned(
        value: Shared<BackingOwner<NorthwardData, Shared<DataLease>>>,
        cancellation: Authority,
    ) -> Self {
        Self(PayloadOwner::ReceivedOwned(value, cancellation), None)
    }

    /// Check the original native operation only up to the plugin handoff.
    /// After that point the ticket alone determines the outcome.
    pub(crate) fn admission_cancelled(&self) -> bool {
        match &self.0 {
            PayloadOwner::CanonicalFrame(_, cancel) | PayloadOwner::ReceivedOwned(_, cancel) => {
                cancel.is_cancelled()
            }
            PayloadOwner::Original(_) | PayloadOwner::Selection(_) => false,
        }
    }

    /// Attach the private per-attempt observer, independent of the selected business view.
    pub fn with_observer(mut self, recorder: Recorder) -> Self {
        self.1 = Some(recorder);
        self
    }
    /// This observer is absent outside a verification window.
    pub fn observer(&self) -> Option<&Recorder> {
        self.1.as_ref()
    }

    /// Borrow a zero-allocation [`DeliveryView`] regardless of whether this payload
    /// originated in-process or crossed the ABI v5 native boundary.
    pub fn view(&self) -> DeliveryView<'_> {
        match &self.0 {
            PayloadOwner::Selection(selection) => selection.view(),
            PayloadOwner::Original(data) => DeliveryView::from_data(data),
            PayloadOwner::CanonicalFrame(frame, _) => frame.view(),
            PayloadOwner::ReceivedOwned(data, _) => DeliveryView::from_data(data),
        }
    }
}

impl From<Arc<dyn DeliverySelection>> for DeliveryPayload {
    fn from(selection: Arc<dyn DeliverySelection>) -> Self {
        Self(PayloadOwner::Selection(selection), None)
    }
}

impl From<Arc<NorthwardData>> for DeliveryPayload {
    fn from(value: Arc<NorthwardData>) -> Self {
        Self(PayloadOwner::Original(value), None)
    }
}

/// Complete host fencing identity attached to every northward delivery attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DeliveryFencing {
    /// Unique host-assigned incarnation of the northward app actor instance.
    pub app_instance_id: u64,
    /// Active sink transport session generation.
    pub sink_session_generation: SessionGeneration,
    /// Active compiled route generation authorizing this delivery.
    pub route_generation: RouteGeneration,
    /// Active per-sink repair generation.
    pub repair_generation: RepairGeneration,
}

impl DeliveryFencing {
    /// Construct an initial valid fencing identity (`1` across all generations).
    pub const fn initial(app_instance_id: u64) -> Self {
        Self {
            app_instance_id,
            sink_session_generation: SessionGeneration::initial(),
            route_generation: RouteGeneration::initial(),
            repair_generation: RepairGeneration::initial(),
        }
    }
}

/// One immutable delivery attempt, owned by the host until confirmed.
#[derive(Debug, Clone)]
pub struct DeliveryRequest {
    /// Host-generated identity correlating the attempt with pending revisions.
    pub delivery_id: Uuid,
    /// Host-enforced instance, session, route, and repair fencing generations.
    pub fencing: DeliveryFencing,
    /// Immutable data selected for this attempt.
    pub data: DeliveryPayload,
    /// Absolute deadline including admission and transport confirmation.
    pub deadline: Instant,
    /// Host-reserved upper bound for all encoded messages in this attempt.
    pub max_payload_bytes: usize,
}

/// The actual boundary reached by a delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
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
    /// No transport submission or local application occurred. A smaller point batch may fit.
    #[error("unsubmitted delivery exceeds its encoded byte limit")]
    UnsentPayloadTooLarge,
    /// A different payload revision can repair this rejection without a configuration change.
    #[error("delivery payload rejected: {0}")]
    PayloadRejected(String),
    /// Configuration, credentials or policy must be explicitly repaired before retrying.
    #[error("delivery configuration rejected: {0}")]
    ConfigurationRejected(String),
    /// The request did not reach the transport before cancellation.
    #[error("delivery cancelled before submission")]
    Cancelled,
    /// Accepted by a transport whose final effect cannot be proven.
    #[error("delivery outcome unknown")]
    OutcomeUnknown,
}

impl DeliveryError {
    /// Unknown deliveries cannot be retried as known failures.
    pub fn blocks_retry(&self) -> bool {
        self.is_rejected() || matches!(self, Self::OutcomeUnknown)
    }

    /// A content or configuration rejection is terminal for the matching repair scope.
    pub fn is_rejected(&self) -> bool {
        matches!(
            self,
            Self::UnsentPayloadTooLarge | Self::PayloadRejected(_) | Self::ConfigurationRejected(_)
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
    pub fn pair(delivery_id: Uuid, observer: Option<Recorder>) -> (Self, DeliveryCompletion) {
        let (sender, completion) = oneshot::channel();
        (
            Self {
                delivery_id,
                completion,
            },
            DeliveryCompletion {
                observer,
                delivery_id,
                sender,
            },
        )
    }

    /// Await terminal evidence independently of the submission mailbox.
    pub async fn wait(self) -> Result<DeliveryReceipt, DeliveryError> {
        self.completion
            .await
            .map_err(|_| DeliveryError::OutcomeUnknown)?
    }
}

/// Single-use completion owner held by the native delivery/applier task.
#[derive(Debug)]
pub struct DeliveryCompletion {
    /// Private application output observer retained through the authoritative confirmation.
    pub observer: Option<Recorder>,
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
        cancellation::Authority,
        delivery_view::DeliveryView,
        ffi::northward_binary::{encode_into, ValidatedBinaryFrame},
        northward::{model::DeviceConnectedData, NorthwardData},
    };

    use std::io::{ErrorKind as StdErrorKind, Result as StdResult};
    use uuid::Uuid;

    #[tokio::test]
    async fn admission_is_not_confirmation_and_owner_loss_is_failure() {
        let id = Uuid::new_v4();
        let (ticket, completion) = DeliveryTicket::pair(id, None);
        completion.complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        let result = ticket.wait().await;
        assert!(matches!(result, Ok(receipt) if receipt.delivery_id == id));
        let (ticket, completion) = DeliveryTicket::pair(Uuid::new_v4(), None);
        drop(completion);
        assert_eq!(ticket.wait().await, Err(DeliveryError::OutcomeUnknown));
    }

    #[test]
    fn received_delivery_credit_retires_with_the_last_payload_owner() -> StdResult<()> {
        let original = ByteBudget::try_new(8192)?;
        let initial = original.used_bytes();
        let credit = original.reserve(1024).ok_or(StdErrorKind::OutOfMemory)?;
        let receiving = Shared::try_new(&original, || DataLease::from(credit))?;
        let data = NorthwardData::DeviceConnected(DeviceConnectedData {
            device_id: 41,
            device_name: "leased-device".into(),
            device_type: "fixture".into(),
        });
        let mut wire = Vec::new();
        encode_into(DeliveryView::from_data(&data), 4096, &mut wire)
            .map_err(|_| StdErrorKind::InvalidData)?;
        let frame = ValidatedBinaryFrame::parse(wire.into_boxed_slice())
            .map_err(|_| StdErrorKind::InvalidData)?;
        let owned = Shared::try_new(&original, || BackingOwner::new(frame, receiving))?;
        let cancel = Authority::new(original.clone()).map_err(|_| StdErrorKind::OutOfMemory)?;
        let payload = DeliveryPayload::received_frame(owned, cancel.clone());
        let alias = payload.clone();
        assert!(!payload.admission_cancelled());
        cancel.cancel();
        assert!(alias.admission_cancelled());
        drop(cancel);
        let published = original.used_bytes();
        assert!(published >= initial + 1024);
        drop(payload);
        assert_eq!(original.used_bytes(), published);
        assert_eq!(alias.view().device_id(), 41);
        drop(alias);
        assert_eq!(original.used_bytes(), initial);
        Ok(())
    }
}
