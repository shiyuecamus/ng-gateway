//! Carry the existing host cancellation and deadline into native physical I/O.
use futures::future::BoxFuture;
use ng_gateway_sdk::{
    cancellation::Cancellation,
    error::{DriverError, DriverResult},
};
use rust_ethernet_ip::client::operation::{IoAuthority, Operation};
use std::{
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    sync::Arc,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

struct Authority {
    request: Cancellation,
    session: CancellationToken,
}

impl IoAuthority for Authority {
    fn check(&self) -> StdResult<()> {
        if self.request.is_cancelled() || self.session.is_cancelled() {
            return Err(StdErrorKind::Interrupted.into());
        }
        Ok(())
    }
    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            tokio::select! {
                biased;
                _ = self.request.cancelled() => {},
                _ = self.session.cancelled() => {},
            }
        })
    }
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
