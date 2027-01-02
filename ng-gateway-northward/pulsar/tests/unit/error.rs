//! Preserve repair scope and typed causes across all used native operation wrappers.

use super::*;
use ::rustls::{CertificateError, Error as RustlsError};
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind},
    sync::Arc,
};

/// Discovery, creation, subscription and batched security rejection all require configuration repair.
#[test]
fn security_rejections_do_not_become_transient_or_payload_scoped() {
    let denied = || {
        ConnectionError::PulsarError(
            Some(ServerError::AuthorizationError),
            Some("do-not-echo-token".into()),
        )
    };
    let failures = [
        Error::Connection(denied()),
        Error::ServiceDiscovery(ServiceDiscoveryError::Query(
            Some(ServerError::AuthorizationError),
            Some("do-not-echo-token".into()),
        )),
        Error::ServiceDiscovery(ServiceDiscoveryError::Connection(denied())),
        Error::Producer(ProducerError::Connection(denied())),
        Error::Consumer(ConsumerError::Connection(denied())),
        Error::Producer(ProducerError::Batch(Arc::new(Error::Connection(denied())))),
        Error::Authentication(AuthenticationError::Custom("do-not-echo-token".into())),
    ];
    for failure in failures {
        let delivery = DeliveryError::from(NativeFailure::from(failure));
        assert!(matches!(delivery, DeliveryError::ConfigurationRejected(_)));
        assert!(!delivery.to_string().contains("do-not-echo-token"));
    }
    assert!(matches!(
        NorthwardError::from(NativeFailure::from(Error::Consumer(
            ConsumerError::Connection(denied())
        ))),
        NorthwardError::AuthenticationFailed { .. }
    ));
}

/// Frame content can be repaired by a new payload; interrupted I/O remains retryable.
#[test]
fn payload_repair_and_transient_transport_remain_distinct_from_configuration() {
    let encoded = Error::Producer(ProducerError::Connection(ConnectionError::Encoding(
        "frame ceiling".into(),
    )));
    assert!(matches!(
        DeliveryError::from(NativeFailure::from(encoded)),
        DeliveryError::PayloadRejected(_)
    ));
    let compressed = Error::Producer(ProducerError::Io(StdErrorKind::InvalidData.into()));
    let batched = Error::Producer(ProducerError::Batch(Arc::new(compressed)));
    assert!(matches!(
        DeliveryError::from(NativeFailure::from(batched)),
        DeliveryError::PayloadRejected(_)
    ));
    for error in [
        Error::Connection(ConnectionError::Io(StdErrorKind::ConnectionReset.into())),
        Error::Producer(ProducerError::Connection(ConnectionError::Io(
            StdErrorKind::ConnectionReset.into(),
        ))),
        Error::Authentication(AuthenticationError::Retriable(
            "provider is temporarily unavailable".into(),
        )),
    ] {
        assert!(matches!(
            DeliveryError::from(NativeFailure::from(error)),
            DeliveryError::Transient(_)
        ));
    }
    let certificate = || {
        Error::Connection(ConnectionError::Io(IoError::new(
            StdErrorKind::InvalidData,
            RustlsError::InvalidCertificate(CertificateError::UnknownIssuer),
        )))
    };
    assert!(matches!(
        DeliveryError::from(NativeFailure::from(certificate())),
        DeliveryError::ConfigurationRejected(_)
    ));
    assert!(matches!(
        NorthwardError::from(NativeFailure::from(certificate())),
        NorthwardError::TlsError { .. }
    ));
}
