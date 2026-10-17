//! Adapter failures. Native protocol errors retain their original typed source.

use std::io;

/// S7 adapter result with native protocol error preservation.
pub type Result<T> = std::result::Result<T, Error>;

/// Runtime failures never enter the pure protocol kernel.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Exact underlying transport failure.
    #[error("S7 transport: {0}")]
    Io(#[from] io::Error),
    /// Native rejection or malformed protocol facts.
    #[error(transparent)]
    Protocol(#[from] ng_proto_s7::error::Error),
    /// The native owner proved no transport send was attempted.
    #[error("S7 request not dispatched: {0}")]
    NotDispatched(ng_proto_s7::error::Error),
    /// Original request deadline or cancellation elapsed.
    #[error("S7 request deadline elapsed")]
    ErrRequestTimeout,
    /// Exact association is no longer available.
    #[error("S7 association closed")]
    ErrUseClosedConnection,
    /// No ready association has been published.
    #[error("S7 association is not active")]
    ErrNotActive,
    /// Invalid complete application shape.
    #[error("invalid S7 application frame")]
    ErrInvalidFrame,
    /// No complete typed result was obtained.
    #[error("unexpected S7 application result")]
    ErrUnexpectedPdu,
    /// Empty or incomplete caller command.
    #[error("invalid S7 request input")]
    ErrInvalidParam,
    /// All planned batches failed to obtain a response.
    #[error("all S7 read batches failed")]
    AllBatchesFailed,
    /// This exact implementation profile does not admit the operation.
    #[error("unsupported S7 operation: {feature}")]
    UnsupportedFeature { feature: &'static str },
}
