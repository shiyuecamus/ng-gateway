//! Carry the existing host cancellation and deadline into native physical I/O.
use futures::future::BoxFuture;
use ng_gateway_sdk::{
    cancellation::Cancellation,
    error::{DriverError, DriverResult},
};

use rust_ethernet_ip::client::{
    operation::{IoAuthority, Operation},
    write::WritePlan,
};
use std::{
    alloc::Layout,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    sync::Arc,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

struct Authority {
    request: Cancellation,
    session: CancellationToken,
}

async fn wait(authority: Option<&Authority>) {
    if let Some(authority) = authority {
        tokio::select! {
            biased;
            _ = authority.request.cancelled() => {},
            _ = authority.session.cancelled() => {},
        }
    }
}

impl IoAuthority for Authority {
    fn check(&self) -> StdResult<()> {
        if self.request.is_cancelled() || self.session.is_cancelled() {
            return Err(StdErrorKind::Interrupted.into());
        }
        Ok(())
    }
    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(wait(Some(self)))
    }
}

/// One existing slot admits its authority and one active native waiter.
/// The native exchange is serialized by the same client stream/slot ownership.
pub(crate) fn capacity_bytes() -> DriverResult<usize> {
    Layout::new::<Authority>()
        .size()
        .checked_add(2 * mem::size_of::<usize>())
        .and_then(|bytes| bytes.checked_add(Operation::storage_bytes()))
        .and_then(|bytes| bytes.checked_add(WritePlan::failure_storage_bytes()))
        .and_then(|bytes| bytes.checked_add(Layout::for_value(&wait(None)).size()))
        .ok_or_else(|| {
            DriverError::ConfigurationError("CIP native authority capacity overflow".into())
        })
}

pub(crate) struct Input {
    pub(crate) deadline: Instant,
    pub(crate) response_bytes: usize,
    pub(crate) request: Cancellation,
    pub(crate) session: CancellationToken,
}

impl TryFrom<Input> for Operation {
    type Error = DriverError;
    fn try_from(input: Input) -> DriverResult<Self> {
        let authority: Arc<dyn IoAuthority> = Arc::new(Authority {
            request: input.request,
            session: input.session,
        });
        Operation::new(input.deadline, input.response_bytes, authority)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))
    }
}
