//! Typed native failures shared by Kafka lifecycle and delivery boundaries.

use ng_gateway_sdk::{
    delivery::DeliveryError, error::NorthwardError, supervision::state::FailureKind,
};
use rdkafka::error::{KafkaError, RDKafkaErrorCode};

/// Preserve static security/configuration refusal separately from reconnectable I/O.
#[derive(Clone, Debug)]
pub(super) enum NativeFailure {
    Tls(String),
    Authentication(String),
    Configuration(String),
    Transient(String),
}

impl NativeFailure {
    /// Attach the operation whose native result failed.
    pub(super) fn new(operation: &str, error: KafkaError) -> Self {
        let reason = format!("Kafka {operation} failed: {error}");
        Self::from_parts(&error, reason)
    }

    /// Retain the original reason supplied by the C error event.
    pub(super) fn reported(error: KafkaError, reason: &str) -> Self {
        Self::from_parts(&error, format!("Kafka native client: {reason} ({error})"))
    }

    fn from_parts(error: &KafkaError, reason: String) -> Self {
        match error.rdkafka_error_code() {
            Some(RDKafkaErrorCode::SSL) => Self::Tls(reason),
            Some(
                RDKafkaErrorCode::Authentication
                | RDKafkaErrorCode::SaslAuthenticationFailed
                | RDKafkaErrorCode::UnsupportedSASLMechanism,
            ) => Self::Authentication(reason),
            Some(
                RDKafkaErrorCode::TopicAuthorizationFailed
                | RDKafkaErrorCode::GroupAuthorizationFailed
                | RDKafkaErrorCode::ClusterAuthorizationFailed
                | RDKafkaErrorCode::TransactionalIdAuthorizationFailed
                | RDKafkaErrorCode::UnsupportedCompressionType,
            ) => Self::Configuration(reason),
            _ if matches!(error, KafkaError::ClientConfig(..)) => Self::Configuration(reason),
            _ => Self::Transient(reason),
        }
    }

    /// A static refusal requires explicit operator configuration/permission repair.
    pub(super) fn is_terminal(&self) -> bool {
        !matches!(self, Self::Transient(_))
    }
}

impl From<NativeFailure> for NorthwardError {
    fn from(value: NativeFailure) -> Self {
        match value {
            NativeFailure::Tls(reason) => Self::TlsError {
                platform: "Kafka".into(),
                reason,
            },
            NativeFailure::Authentication(reason) => Self::AuthenticationFailed {
                platform: "Kafka".into(),
                reason,
            },
            NativeFailure::Configuration(message) => Self::ConfigurationError { message },
            NativeFailure::Transient(reason) => Self::RuntimeError { reason },
        }
    }
}

impl From<NativeFailure> for DeliveryError {
    fn from(value: NativeFailure) -> Self {
        match value {
            NativeFailure::Tls(reason)
            | NativeFailure::Authentication(reason)
            | NativeFailure::Configuration(reason) => Self::ConfigurationRejected(reason),
            NativeFailure::Transient(reason) => Self::Transient(reason),
        }
    }
}

/// Classify the actual operation failure without inventing shutdown uncertainty.
pub(super) fn classify(error: &NorthwardError) -> FailureKind {
    match error {
        NorthwardError::ShutdownIncomplete { .. } => FailureKind::ShutdownIncomplete,
        NorthwardError::TlsError { .. }
        | NorthwardError::AuthenticationFailed { .. }
        | NorthwardError::ConfigurationError { .. } => FailureKind::Fatal,
        _ => FailureKind::Retryable,
    }
}
