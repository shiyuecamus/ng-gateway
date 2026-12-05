//! Bounded diagnostics retain native causes and their original admission.

use actix_web::http::header::InvalidHeaderValue;
use hashbrown::TryReserveError as IndexReserveError;
use ng_gateway_compression::EncodingError;
use ng_gateway_runtime::admission::ByteLease;
use ng_gateway_ui_manifest::{UiManifestError, UiTreeId};
use std::{
    collections::TryReserveError,
    error::Error as StdError,
    fmt::{Debug, Display, Formatter, Result as FmtResult},
    io::Error as IoError,
    sync::Arc,
};
use thiserror::Error;
use tokio::task::JoinError;

#[derive(Debug, Error)]
pub(super) enum UiError {
    #[error("UI compression failed: {0}")]
    Compression(#[from] EncodingError),
    #[error("UI preparation was cancelled")]
    Cancelled,
    #[error("original UI preparation waiter was dropped")]
    WaiterDropped,
    #[error("original UI preparation deadline exceeded")]
    Deadline,
    #[error("UI preparation is closed")]
    Closed,
    #[error("UI {0} byte admission rejected")]
    Capacity(&'static str),
    #[error("UI {0} arithmetic overflow")]
    Overflow(&'static str),
    #[error("UI {operation} failed: {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: IoError,
    },
    #[error("UI manifest failed: {0}")]
    Manifest(#[from] UiManifestError),
    #[error("UI content differs from tree {tree}, record {record}")]
    Content { tree: UiTreeId, record: u64 },
    #[error("UI {0} violates the immutable resource contract")]
    Invalid(&'static str),
    #[error("UI bounded allocation failed: {0}")]
    Allocation(#[from] TryReserveError),
    #[error("UI index allocation failed: {0}")]
    IndexAllocation(#[from] IndexReserveError),
    #[error("UI HTTP header failed: {0}")]
    Header(#[from] InvalidHeaderValue),
    #[error("UI preparation worker panicked")]
    WorkerPanic,
    #[error("UI retirement supervisor failed: {0}")]
    Supervisor(#[from] JoinError),
    #[error("UI preparation failed: {primary}; worker retirement also failed: {retirement}")]
    Retirement {
        #[source]
        primary: Arc<UiFailure>,
        retirement: Arc<UiFailure>,
    },
}

pub(super) struct FailureCredit {
    pub(super) _lease: ByteLease,
}

/// A retained failure keeps both the original typed cause and diagnostic credit.
pub(crate) struct UiFailure {
    pub(super) cause: UiError,
    _credit: Arc<FailureCredit>,
}

impl UiFailure {
    pub(super) fn new(cause: UiError, credit: &Arc<FailureCredit>) -> Arc<Self> {
        Arc::new(Self {
            cause,
            _credit: Arc::clone(credit),
        })
    }
}
impl Debug for UiFailure {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("UiFailure")
            .field("cause", &self.cause)
            .finish_non_exhaustive()
    }
}
impl Display for UiFailure {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        Display::fmt(&self.cause, f)
    }
}
impl StdError for UiFailure {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.cause)
    }
}
