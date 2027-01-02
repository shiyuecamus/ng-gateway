//! Shared client construction and supervision of the publisher and optional consumer.

use crate::{
    config::{PulsarAuthConfig, PulsarConnectionConfig},
    error::NativeFailure,
    tls::read_ca,
};
use ng_gateway_sdk::error::{NorthwardError, NorthwardResult};
use pulsar::{Authentication, OperationRetryOptions, Pulsar, TokioExecutor};
use std::path::Path;
use tokio::{
    sync::{Mutex, Semaphore},
    task::{self, JoinSet},
};
use tokio_util::sync::CancellationToken;

/// Keep session workers joinable when a supervisor drops its current wait.
pub(crate) struct PulsarAttempt {
    /// The SDK attempt and connector shutdown can both stop the workers.
    pub(crate) cancel: CancellationToken,
    /// One publisher and at most one consumer. Workers own their native clients.
    pub(crate) tasks: Mutex<JoinSet<NorthwardResult<()>>>,
}

impl PulsarAttempt {
    /// Create the shared worker registry before publishing a new session.
    pub(crate) fn new(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            tasks: Mutex::new(JoinSet::new()),
        }
    }

    /// Join both workers before returning the first shutdown failure to the supervisor.
    pub(crate) async fn shutdown(&self) -> NorthwardResult<()> {
        self.cancel.cancel();
        let mut tasks = self.tasks.lock().await;
        let mut failure = None;
        while let Some(result) = tasks.join_next().await {
            let reason = match result {
                Ok(Ok(())) => continue,
                Ok(Err(error)) => error.to_string(),
                Err(error) => format!("Pulsar worker failed: {error}"),
            };
            failure.get_or_insert(NorthwardError::ShutdownIncomplete { reason });
        }
        failure.map_or(Ok(()), Err)
    }
}

/// Connect with the caller's credentials and frame limit for both delivery and readback.
pub(crate) async fn connect(
    config: &PulsarConnectionConfig,
    root: &Path,
    cancel: &CancellationToken,
) -> NorthwardResult<Pulsar<TokioExecutor>> {
    let mut builder = Pulsar::builder(config.service_url.as_str(), TokioExecutor)
        .with_operation_retry_options(OperationRetryOptions {
            max_retries: Some(3),
            ..Default::default()
        })
        .with_max_frame_bytes(config.max_frame_bytes);
    if let Some(path) = &config.ca_cert_path {
        // A cancelled caller cannot stop blocking I/O. Keep the slot in the bounded reader.
        static CA_READERS: Semaphore = Semaphore::const_new(2);
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(NorthwardError::NotConnected),
            slot = CA_READERS.acquire() => slot.map_err(|_| NorthwardError::NotConnected)?,
        };
        let path = root.join(path);
        let (max_bytes, max_certificates) = (config.max_ca_bytes, config.max_ca_certificates);
        let cancelled = cancel.clone();
        let pem = task::spawn_blocking(move || {
            let _permit = permit;
            read_ca(path, max_bytes, max_certificates, &cancelled)
        })
        .await
        .map_err(|error| NorthwardError::RuntimeError {
            reason: format!("Pulsar CA reader failed: {error}"),
        })??;
        builder = builder.with_certificate_chain(pem);
    }
    if let PulsarAuthConfig::Token { token } = &config.auth {
        builder = builder.with_auth(Authentication {
            name: "token".into(),
            data: token.as_bytes().to_vec(),
        });
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(NorthwardError::NotConnected),
        result = builder.build() => result.map_err(NativeFailure::from).map_err(NorthwardError::from),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/attempt.rs"]
mod tests;
