//! Original request capability and owned completion of native CIP exchanges.

use crate::{
    error::{EtherNetIpError, Result},
    scalar::text::ScalarProfile,
    EipClient, PlcValue,
};
use std::{
    future::Future,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime},
};
use tokio_util::sync::CancellationToken;

/// The explicit native messaging route, selected before any exchange is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessagingMode {
    /// Route an inner service through Connection Manager Unconnected Send.
    UnconnectedSend,
    /// Send a direct Message Router service without a route path.
    DirectCip,
}

/// One deadline and revocation capability for the entire original logical operation.
#[derive(Debug)]
pub struct RequestOptions {
    pub(crate) deadline: Instant,
    cancellation: CancellationToken,
    session_cancellation: CancellationToken,
    pub(crate) mode: MessagingMode,
    pub(crate) max_response_bytes: usize,
    pub(crate) scalar_profile: ScalarProfile,
    /// Count and byte capacities inherited by the entire native operation.
    pub(crate) metadata_limits: crate::logix::MetadataLimits,
    /// Cumulative request and response body octets consumed by metadata.
    pub(crate) metadata_bytes: usize,
    /// Cumulative Symbol and Template member records examined.
    pub(crate) metadata_entries: usize,
    /// Exchanges already issued under the original deadline and cancellation.
    pub(crate) metadata_exchanges: usize,
    mutable_control: bool,
    writer_entered: AtomicBool,
}
impl RequestOptions {
    /// Admit future metadata work before entering an irreversible control writer.
    pub(crate) fn admit_metadata_work(&self, exchanges: usize, bytes: usize) -> Result<()> {
        self.check()?;
        if self
            .metadata_exchanges
            .checked_add(exchanges)
            .filter(|count| *count <= self.metadata_limits.max_exchanges)
            .is_none()
        {
            return Err(EtherNetIpError::Protocol(format!(
                "Native metadata exchange capacity {} cannot cover the complete operation",
                self.metadata_limits.max_exchanges
            )));
        }
        if self
            .metadata_bytes
            .checked_add(bytes)
            .filter(|total| *total <= self.metadata_limits.max_bytes)
            .is_none()
        {
            return Err(EtherNetIpError::Protocol(format!(
                "Native metadata byte capacity {} cannot cover the complete operation",
                self.metadata_limits.max_bytes
            )));
        }
        Ok(())
    }

    /// Admit explicit original request and session lifetimes before native I/O.
    pub fn new(
        deadline: Instant,
        cancellation: CancellationToken,
        session_cancellation: CancellationToken,
        mode: MessagingMode,
        max_response_bytes: usize,
        scalar_profile: ScalarProfile,
        metadata_limits: crate::logix::MetadataLimits,
    ) -> Result<Self> {
        metadata_limits.validate()?;
        if !(4..=usize::from(u16::MAX)).contains(&max_response_bytes) {
            return Err(EtherNetIpError::Protocol(
                "Invalid native response byte capacity".into(),
            ));
        }
        let options = Self {
            deadline,
            cancellation,
            session_cancellation,
            mode,
            max_response_bytes,
            scalar_profile,
            metadata_limits,
            metadata_bytes: 0,
            metadata_entries: 0,
            metadata_exchanges: 0,
            mutable_control: false,
            writer_entered: AtomicBool::new(false),
        };
        Ok(options)
    }
    pub(crate) fn arm_control(&mut self) {
        self.mutable_control = true;
        self.writer_entered.store(false, Ordering::Release);
    }
    pub(crate) fn mark_write_poll(&self) {
        if self.mutable_control {
            self.writer_entered.store(true, Ordering::Release);
        }
    }
    pub(crate) fn control_started(&self) -> bool {
        self.writer_entered.load(Ordering::Acquire)
    }
    /// Reject expired or revoked capabilities without renewing any stage budget.
    pub fn check(&self) -> Result<()> {
        if self.cancellation.is_cancelled() || self.session_cancellation.is_cancelled() {
            return Err(EtherNetIpError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(EtherNetIpError::Timeout(Duration::ZERO));
        }
        Ok(())
    }
    pub(crate) fn check_io(&self) -> std::io::Result<()> {
        self.check().map_err(|error| match error {
            EtherNetIpError::Cancelled => std::io::ErrorKind::Interrupted.into(),
            _ => std::io::ErrorKind::TimedOut.into(),
        })
    }
    pub(crate) async fn run<T>(&self, operation: impl Future<Output = Result<T>>) -> Result<T> {
        self.check()?;
        let result = tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => Err(EtherNetIpError::Cancelled),
            _ = self.session_cancellation.cancelled() => Err(EtherNetIpError::Cancelled),
            _ = tokio::time::sleep_until(self.deadline.into()) => Err(EtherNetIpError::Timeout(Duration::ZERO)),
            result = operation => result,
        };
        if result.is_ok() {
            self.check()?;
        }
        result
    }
}

impl Clone for RequestOptions {
    fn clone(&self) -> Self {
        Self {
            deadline: self.deadline,
            cancellation: self.cancellation.clone(),
            session_cancellation: self.session_cancellation.clone(),
            mode: self.mode,
            max_response_bytes: self.max_response_bytes,
            scalar_profile: self.scalar_profile,
            metadata_limits: self.metadata_limits,
            metadata_bytes: self.metadata_bytes,
            metadata_entries: self.metadata_entries,
            metadata_exchanges: self.metadata_exchanges,
            mutable_control: self.mutable_control,
            writer_entered: AtomicBool::new(self.control_started()),
        }
    }
}

/// Exact status of a structurally correlated native service reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStatus {
    /// Response service code, including its response bit.
    pub service: u8,
    /// Native CIP general status.
    pub general_status: u8,
    /// Native little-endian additional status words.
    pub additional_status: Vec<u16>,
}

impl ServiceStatus {
    /// The CIP response header carries the additional-status word count in one octet.
    pub const MAX_ADDITIONAL_STATUS_WORDS: usize = u8::MAX as usize;
}

/// A quiescent client is returned only after a complete correlated control response.
pub struct ControlCompletion {
    /// Sole native transport owner suitable for the next request.
    pub client: EipClient,
    /// Success or definitive remote rejection; neither proves field actuation.
    pub status: ServiceStatus,
}

/// One ordered result; successful values carry actual native reception time.
pub struct ScalarRead {
    /// Native value or exact per-item service refusal.
    pub value: std::result::Result<PlcValue, ScalarReadError>,
    /// Native storage type from a correlated reply or qualified model; absent when unobserved.
    pub source_type: Option<crate::scalar::ScalarType>,
    /// Actual body reception for values; local policy refusals use their decision time.
    pub received_at: SystemTime,
}

/// A complete correlated leaf can be refused by the peer or by local value policy.
/// Neither case makes the transport's framing uncertain.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ScalarReadError {
    /// No possible admitted value fits the original local receiver capacity.
    /// This refusal performs no data exchange and does not poison the transport.
    #[error("Native scalar needs at least {minimum_body_bytes} response body bytes, original capacity is {limit}")]
    ResponseCapacity {
        minimum_body_bytes: usize,
        limit: usize,
    },
    /// The explicit controller contract does not admit this operation/model.
    #[error("Controller profile {profile:?} does not admit {operation}")]
    UnsupportedProfile {
        profile: crate::controller::ControllerProfile,
        operation: &'static str,
    },
    /// The native datatype is outside the original declared storage contract.
    #[error(
        "Native scalar datatype {actual:?} is not admitted by storage mask0x{expected_mask:04x}"
    )]
    TypeMismatch {
        expected_mask: u16,
        actual: crate::scalar::ScalarType,
    },

    #[error("Native scalar service refused: {0}")]
    Service(ServiceStatus),
    #[error("Native string exceeds configured capacity {max_length}: {actual_length} bytes")]
    StringCapacity {
        max_length: usize,
        actual_length: usize,
    },
    #[error("Native string violates configured character encoding: {reason}")]
    TextEncoding { reason: String },
}

/// Owned completion of one bounded scalar read batch.
pub struct ReadCompletion {
    /// Sole quiescent native transport owner.
    pub client: EipClient,
    /// Complete ordered service results, including remote refusals.
    pub values: Vec<ScalarRead>,
}

impl std::fmt::Display for ServiceStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "CIP service 0x{:02x}, status 0x{:02x}, additional {:04x?}",
            self.service, self.general_status, self.additional_status
        )
    }
}
