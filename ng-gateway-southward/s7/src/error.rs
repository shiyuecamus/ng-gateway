//! Adapter failures. Native protocol errors retain their original typed source.

use ng_gateway_sdk::cancellation::CancellationError;
use ng_proto_s7::error::Error as ErrorError;
use std::{io::Error as IoError, result::Result as GenericResult};

/// S7 adapter result with native protocol error preservation.
pub type Result<T> = GenericResult<T, Error>;

/// Runtime failures never enter the pure protocol kernel.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Compiling the poll group exceeded its host-provided byte domain.
    #[error("S7 collection plan memory admission refused")]
    PlanAdmission,
    /// The original aggregate byte domain rejected a native cancellation owner.
    #[error(transparent)]
    Admission(#[from] CancellationError),
    /// Exact underlying transport failure.
    #[error("S7 transport: {0}")]
    Io(#[from] IoError),
    /// Native rejection or malformed protocol facts.
    #[error(transparent)]
    Protocol(#[from] ErrorError),
    /// The native owner proved no transport send was attempted.
    #[error("S7 request not dispatched: {0}")]
    NotDispatched(ErrorError),
    /// The original request deadline elapsed.
    #[error("S7 request deadline elapsed")]
    ErrRequestTimeout,
    /// The caller cancelled the original request before its deadline.
    #[error("S7 request cancelled")]
    ErrRequestCancelled,
    /// The native owner proved cancellation before attempting transport I/O.
    #[error("S7 request not dispatched: cancelled")]
    ErrRequestCancelledBeforeDispatch,
    /// The exact association or queue closed before committing this request.
    #[error("S7 request not dispatched: association unavailable")]
    ErrAssociationUnavailableBeforeDispatch,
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
