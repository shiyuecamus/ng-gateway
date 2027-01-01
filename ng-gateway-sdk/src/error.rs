use crate::{
    admission::DataLease,
    allocation::{BackingOwner, Shared},
};
use bytes::Bytes;
use mpsc::error::SendError;
use serde_json::Error as JsonError;
use std::{
    fmt::{self, Display, Formatter, Result as FmtResult},
    io::ErrorKind as StdErrorKind,
    ops::Deref,
    str,
    time::Duration,
};
use thiserror::Error;
use tokio::sync::mpsc;

use ng_gateway_error::capability::CapabilityError;
use ng_gateway_models::{commissioning::Problem, control::write::WriteValueError};

pub type DriverResult<T> = Result<T, DriverError>;
pub type NorthwardResult<T> = Result<T, NorthwardError>;

/// UTF-8 diagnostics whose original text and receiving owner retire together.
#[derive(Debug)]
pub struct ReceivedDiagnostic(Bytes);

struct TextOwner<T>(T);

impl<T: Deref<Target = String>> AsRef<[u8]> for TextOwner<T> {
    fn as_ref(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl AsRef<[u8]> for ReceivedDiagnostic {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl Display for ReceivedDiagnostic {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter.write_str(str::from_utf8(self.as_ref()).map_err(|_| fmt::Error)?)
    }
}

/// Driver specific errors
#[derive(Error, Debug, Default)]
pub enum DriverError {
    /// Original control data admission refused before a progress operation could continue.
    #[error("control data admission refused")]
    DataAdmission,
    #[error("Driver capability {capability_id} is not supported")]
    CapabilityNotSupported { capability_id: String },
    /// A bounded runtime resource could not admit this operation or its result.
    #[error("Resource exhausted: {resource}")]
    ResourceExhausted { resource: String },
    /// The previous session has not proved that all work has stopped.
    #[error("Shutdown incomplete: {reason}")]
    ShutdownIncomplete { reason: String },
    #[error("Service unavailable")]
    #[default]
    ServiceUnavailable,
    #[error("Validation error: {0}")]
    ValidationError(String),
    /// Bounded operator-safe classification for one temporary protocol operation.
    #[error("Commissioning failed ({0})")]
    Commissioning(Problem),
    /// A control value could not be encoded for the device.
    #[error(transparent)]
    WriteValue(#[from] WriteValueError),
    /// The originating application has lost authority for the device.
    #[error("Application is no longer authorized for this device")]
    ControlAuthorityRevoked,
    #[error("Execution error: {0}")]
    ExecutionError(String),
    /// A host progress diagnostic retains its original-domain text through every native consumer.
    #[error("Execution error: {0}")]
    ReceivedExecutionError(ReceivedDiagnostic),
    #[error("Configuration error: {0}")]
    ConfigurationError(String),
    #[error("Initialization error: {0}")]
    InitializationError(String),
    #[error("Invalid state error: {0}")]
    InvalidStateError(String),
    #[error("Codec error: {0}")]
    CodecError(String),
    #[error("Read/Write timeout")]
    Timeout(Duration),
    #[error("Planner error: {0}")]
    PlannerError(String),
    #[error("Session error: {0}")]
    SessionError(String),
    #[error("Subscription error: {0}")]
    SubscriptionError(String),
    #[error("Northward error: {0}")]
    NorthwardError(String),
    #[error("LoadError error: {0}")]
    LoadError(String),
    #[error("Invalid entity: {0}")]
    InvalidEntity(String),
    /// The driver actor is unreachable (mailbox closed / runtime stopped).
    ///
    /// Control-plane callers should treat this as a non-fatal condition:
    /// the in-memory mutation is valid and will take effect once the driver
    /// is restarted.
    #[error("Driver unreachable: {0}")]
    Unreachable(String),
}

impl DriverError {
    /// Move an admitted diagnostic and its original owner into the progress error.
    pub fn received_execution(owner: impl Deref<Target = String> + Send + 'static) -> Self {
        Self::ReceivedExecutionError(ReceivedDiagnostic(Bytes::from_owner(TextOwner(owner))))
    }

    /// Returns `true` when the error indicates that the driver actor is not
    /// running (mailbox closed, runtime gone). Callers on control-plane paths
    /// can use this to skip revert logic and treat the mutation as committed.
    pub fn is_unreachable(&self) -> bool {
        matches!(self, DriverError::Unreachable(_))
    }
}

/// Northward communication specific errors
#[derive(Error, Debug)]
pub enum NorthwardError {
    /// The original native operation was cancelled while still queued.
    #[error("delivery cancelled before plugin admission")]
    DeliveryCancelled,
    /// The plugin started work but no authoritative admission result survived.
    #[error("delivery admission outcome unknown")]
    DeliveryOutcomeUnknown,
    /// The complete encoded delivery exceeded its limit before any external effect or queue submission.
    #[error("unsubmitted delivery exceeds its encoded byte limit")]
    UnsentPayloadTooLarge,
    /// Preserve typed original-domain admission refusal without allocating an error string.
    #[error("Memory admission refused: {kind}")]
    MemoryAdmission { kind: StdErrorKind },
    /// Native work may still be active; replacement must remain blocked.
    #[error("Shutdown incomplete: {reason}")]
    ShutdownIncomplete { reason: String },
    /// Authentication failed
    #[error("Authentication failed for platform '{platform}': {reason}")]
    AuthenticationFailed { platform: String, reason: String },

    /// Message publishing failed
    #[error("Failed to publish message to platform '{platform}': {reason}")]
    PublishFailed { platform: String, reason: String },

    /// Message subscription failed
    #[error("Failed to subscribe to topic '{topic}' on platform '{platform}': {reason}")]
    SubscriptionFailed {
        platform: String,
        topic: String,
        reason: String,
    },

    /// Serialization error
    #[error("Serialization failed: {reason}")]
    SerializationError { reason: String },

    /// Deserialization error
    #[error("Deserialization failed: {reason}")]
    DeserializationError { reason: String },

    /// Configuration error
    #[error("Configuration error: {message}")]
    ConfigurationError { message: String },

    /// Data send error
    #[error("Data send error: {message}")]
    DataSendError { message: String },

    /// Timeout error
    #[error("Operation timed out after {timeout_ms}ms: {operation}")]
    Timeout { timeout_ms: u64, operation: String },

    /// Circuit breaker open
    #[error("Circuit breaker is open for platform '{platform}'")]
    CircuitBreakerOpen { platform: String },

    /// Platform not found
    #[error("Platform '{platform}' not found or not configured")]
    PlatformNotFound { platform: String },

    /// Invalid message format
    #[error("Invalid message format: {reason}")]
    InvalidMessageFormat { reason: String },

    /// TLS/SSL error
    #[error("TLS error for platform '{platform}': {reason}")]
    TlsError { platform: String, reason: String },

    /// MQTT protocol error
    #[error("MQTT protocol error: {reason}")]
    MqttError { reason: String },

    /// Resource exhausted (e.g., connection pool full)
    #[error("Resource exhausted: {resource}")]
    ResourceExhausted { resource: String },

    /// Operation not supported
    #[error("Operation not supported: {operation} for platform '{platform}'")]
    OperationNotSupported { operation: String, platform: String },

    /// Plugin capability is not supported by this northward plugin.
    #[error("Capability not supported: {capability_id}")]
    CapabilityNotSupported { capability_id: String },

    /// Device provision failed
    #[error("Device provision failed for platform '{platform}': {reason}")]
    ProvisionFailed { platform: String, reason: String },

    /// Device credentials not found
    #[error("Device credentials not found for platform '{platform}'")]
    CredentialsNotFound { platform: String },

    /// Device provision timeout
    #[error("Device provision timeout after {timeout_ms}ms for platform '{platform}'")]
    ProvisionTimeout { platform: String, timeout_ms: u64 },

    /// Not connected to platform
    #[error("Not connected to platform - operation requires active connection")]
    NotConnected,

    /// Invalid provision configuration
    #[error("Invalid provision configuration for platform '{platform}': {reason}")]
    InvalidProvisionConfig { platform: String, reason: String },

    /// Internal queue is full; backpressure signaled to upstream
    #[error("Northward manager queue is full (capacity reached)")]
    QueueFull,

    /// Dynamic loading error
    #[error("Load error: {0}")]
    LoadError(String),

    /// Entity not found in gateway runtime (non-hot-path).
    #[error("Not found: {entity}")]
    NotFound { entity: String },

    /// Gateway-side execution error (non-hot-path), used by write-back protocols.
    #[error("Gateway error: {reason}")]
    GatewayError { reason: String },

    /// A native reply diagnostic keeps its original receipt through real delivery consumers.
    #[error("Gateway error: {0}")]
    ReceivedGatewayError(BackingOwner<String, Shared<DataLease>>),

    /// Parameter/value validation failed (non-hot-path), used by write-back protocols.
    #[error("Validation failed: {reason}")]
    ValidationFailed { reason: String },

    /// Runtime execution error within the plugin environment (e.g. task cancellation)
    #[error("Runtime error: {reason}")]
    RuntimeError { reason: String },

    /// Host-owned storage error (DB, durable KV, etc.).
    ///
    /// # Notes
    /// This is primarily used for control-plane persistence such as northward app extensions.
    #[error("Storage error: {reason}")]
    StorageError { reason: String },
}

impl NorthwardError {
    /// Report an allocation or admission refusal without allocating a diagnostic.
    pub const fn out_of_memory() -> Self {
        Self::MemoryAdmission {
            kind: StdErrorKind::OutOfMemory,
        }
    }
}

impl From<JsonError> for NorthwardError {
    fn from(err: JsonError) -> Self {
        NorthwardError::SerializationError {
            reason: err.to_string(),
        }
    }
}

impl<T> From<SendError<T>> for NorthwardError {
    fn from(err: SendError<T>) -> Self {
        NorthwardError::DataSendError {
            message: format!("Channel send failed: {err}"),
        }
    }
}

impl From<CapabilityError> for DriverError {
    fn from(error: CapabilityError) -> Self {
        match error {
            CapabilityError::ConfigurationError(reason) => Self::ConfigurationError(reason),
            CapabilityError::ExecutionError(reason) => Self::ExecutionError(reason),
            CapabilityError::ServiceUnavailable => Self::ServiceUnavailable,
            CapabilityError::Timeout(duration) => Self::Timeout(duration),
            CapabilityError::ResourceExhausted { resource } => Self::ResourceExhausted {
                resource: resource.into(),
            },
        }
    }
}

impl From<CapabilityError> for NorthwardError {
    fn from(error: CapabilityError) -> Self {
        match error {
            CapabilityError::ConfigurationError(message) => Self::ConfigurationError { message },
            CapabilityError::ExecutionError(reason) => Self::RuntimeError { reason },
            CapabilityError::ServiceUnavailable => Self::NotConnected,
            CapabilityError::Timeout(duration) => Self::Timeout {
                timeout_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
                operation: "capability observation".into(),
            },
            CapabilityError::ResourceExhausted { resource } => Self::ResourceExhausted {
                resource: resource.into(),
            },
        }
    }
}
