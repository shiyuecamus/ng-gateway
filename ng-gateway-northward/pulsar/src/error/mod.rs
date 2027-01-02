//! Native failure classification across connection, discovery, build and delivery boundaries.

use ng_gateway_sdk::{delivery::DeliveryError, error::NorthwardError};
use pulsar::{
    error::{
        AuthenticationError, ConnectionError, ConsumerError, ProducerError, ServiceDiscoveryError,
    },
    proto::ServerError,
    Error,
};
use rustls::Error as RustlsError;

/// Preserve the typed native cause until its actual SDK boundary chooses the repair scope.
pub(crate) struct NativeFailure(Error);

impl From<Error> for NativeFailure {
    fn from(error: Error) -> Self {
        Self(error)
    }
}

impl NativeFailure {
    /// Batched native failures share one original error rather than changing its semantics.
    fn original(&self) -> &Error {
        let mut error = &self.0;
        while let Error::Producer(ProducerError::Batch(original)) = error {
            error = original;
        }
        error
    }

    /// Borrow the transport cause through each operation's typed wrapper.
    fn connection(&self) -> Option<&ConnectionError> {
        match self.original() {
            Error::Connection(error)
            | Error::ServiceDiscovery(ServiceDiscoveryError::Connection(error))
            | Error::Producer(ProducerError::Connection(error))
            | Error::Consumer(ConsumerError::Connection(error)) => Some(error),
            _ => None,
        }
    }

    /// Broker security refusal is not a transient network failure.
    fn security_rejected(&self) -> bool {
        let remote = match self.original() {
            Error::ServiceDiscovery(ServiceDiscoveryError::Query(code, _)) => *code,
            _ => match self.connection() {
                Some(ConnectionError::PulsarError(code, _)) => *code,
                _ => None,
            },
        };
        matches!(
            remote,
            Some(ServerError::AuthenticationError | ServerError::AuthorizationError)
        ) || matches!(
            self.original(),
            Error::Authentication(AuthenticationError::Custom(_))
        ) || matches!(
            self.connection(),
            Some(ConnectionError::Authentication(
                AuthenticationError::Custom(_)
            ))
        )
    }

    /// Preserve rustls peer-validation failures even when Tokio wraps them as I/O errors.
    fn certificate_rejected(&self) -> bool {
        matches!(
            self.connection(),
            Some(ConnectionError::Tls(_) | ConnectionError::DnsName(_))
        ) || matches!(self.connection(), Some(ConnectionError::Io(error)) if error.get_ref().is_some_and(|inner| inner.is::<RustlsError>()))
    }
}

impl From<NativeFailure> for NorthwardError {
    fn from(failure: NativeFailure) -> Self {
        if failure.security_rejected() {
            return Self::AuthenticationFailed {
                platform: "Pulsar".into(),
                reason: "broker rejected authentication or authorization".into(),
            };
        }
        if failure.certificate_rejected() {
            return Self::TlsError {
                platform: "Pulsar".into(),
                reason: format!("Pulsar TLS peer validation failed: {}", failure.0),
            };
        }
        Self::RuntimeError {
            reason: format!("Pulsar native operation failed: {}", failure.0),
        }
    }
}

impl From<NativeFailure> for DeliveryError {
    fn from(failure: NativeFailure) -> Self {
        if failure.security_rejected() {
            return Self::ConfigurationRejected(
                "Pulsar broker rejected authentication or authorization; repair the configured credentials or permissions".into(),
            );
        }
        if failure.certificate_rejected() {
            return Self::ConfigurationRejected(format!(
                "Pulsar TLS peer validation failed: {}",
                failure.0
            ));
        }
        // Pulsar reports local compression failures as ProducerError::Io.
        // Transport I/O always arrives through ConnectionError::Io.
        if matches!(failure.connection(), Some(ConnectionError::Encoding(_)))
            || matches!(failure.original(), Error::Producer(ProducerError::Io(_)))
        {
            return Self::PayloadRejected(failure.0.to_string());
        }
        Self::Transient(failure.0.to_string())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/error.rs"]
mod tests;
