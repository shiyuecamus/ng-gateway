//! Connector-retained ownership of native producers and actual session tasks.

use crate::{
    config::{PulsarAuthConfig, PulsarConnectionConfig, PulsarProducerConfig},
    error::NativeFailure,
    executor::PulsarExecutor,
    producer::ProducerCache,
    subscription::DownlinkSubscription,
    tls::TlsCaMaterial,
};
use ng_gateway_runtime::{
    admission::{task::TaskSet, ByteBudget, ByteLease},
    allocation::Shared,
};
use ng_gateway_sdk::error::{NorthwardError, NorthwardResult};
use pulsar::{executor::Executor, Authentication, ConnectionRetryOptions, Pulsar, RequestLimits};
use std::{path::Path, sync::Mutex};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

/// One necessary owner survives Session exit, failed close and abandoned drain observers.
pub(crate) struct PulsarAttempt {
    /// Original SDK authority for retained subscription data; never a replacement root.
    pub(crate) allocation_budget: ByteBudget,
    /// Original-domain owner of all native async and blocking work.
    pub(crate) work: PulsarExecutor,
    /// Actual publisher and optional consumer handles remain here across Session drop.
    pub(crate) tasks: AsyncMutex<TaskSet<NorthwardResult<()>>>,
    /// Native producer state, original association and complete close failure stay together.
    pub(crate) producer: AsyncMutex<Option<ProducerCache<PulsarExecutor>>>,
    /// Original prepared subscription survives Session drop and abandoned stop observers.
    pub(crate) downlink: AsyncMutex<Option<DownlinkSubscription>>,
    /// A child of the SDK attempt cancellation, also revocable by connector shutdown.
    pub(crate) cancel: CancellationToken,
    /// Keep the first actual publisher/consumer failure after its handle is consumed.
    failure: Mutex<Option<String>>,
    /// Keep CA input admission through cancellation and all original native joins.
    ca_material: Mutex<Option<ByteLease>>,
}

impl PulsarAttempt {
    /// Admit the whole owner before network work; failed construction still joins its scope.
    pub(crate) async fn new(
        budget: &ByteBudget,
        config: &PulsarConnectionConfig,
        cancel: CancellationToken,
    ) -> NorthwardResult<Shared<Self>> {
        // Exactly one publisher and one optional consumer, not an independent worker pool.
        let tasks = TaskSet::new(budget, 2).map_err(|error| NorthwardError::RuntimeError {
            reason: format!("Pulsar session task admission failed: {error}"),
        })?;
        let work = PulsarExecutor::new(budget, config.max_async_tasks, config.max_blocking_tasks)
            .map_err(|error| NorthwardError::RuntimeError {
            reason: format!("Pulsar native work admission failed: {error}"),
        })?;
        match Shared::try_new(budget, || Self {
            allocation_budget: budget.clone(),
            work: work.clone(),
            tasks: AsyncMutex::new(tasks),
            producer: AsyncMutex::new(None),
            downlink: AsyncMutex::new(None),
            cancel,
            failure: Mutex::new(None),
            ca_material: Mutex::new(None),
        }) {
            Ok(attempt) => Ok(attempt),
            Err(error) => {
                work.shutdown()
                    .await
                    .map_err(|join| NorthwardError::ShutdownIncomplete {
                        reason: format!(
                            "Pulsar attempt admission failed: {error}; native join failed: {join}"
                        ),
                    })?;
                Err(NorthwardError::RuntimeError {
                    reason: format!("Pulsar attempt admission failed: {error}"),
                })
            }
        }
    }

    /// Establish the client and install its necessary cache before publishing a Session.
    pub(crate) async fn connect(
        &self,
        config: &PulsarConnectionConfig,
        producer: &PulsarProducerConfig,
        root: &Path,
    ) -> NorthwardResult<Pulsar<PulsarExecutor>> {
        let mut owner = self.producer.lock().await;
        if self.cancel.is_cancelled() {
            return Err(NorthwardError::NotConnected);
        }
        if owner.is_some() {
            return Err(NorthwardError::ConfigurationError {
                message: "Pulsar attempt already owns a client".into(),
            });
        }
        let mut builder = Pulsar::builder(config.service_url.as_str(), self.work.clone());
        if let Some(path) = &config.ca_cert_path {
            let path = root.join(path);
            let (max_bytes, max_certificates) = (config.max_ca_bytes, config.max_ca_certificates);
            let original = self.allocation_budget.clone();
            let cancel = self.cancel.clone();
            let TlsCaMaterial { pem, receiving } = self
                .work
                .spawn_blocking(move || {
                    TlsCaMaterial::read(&path, max_bytes, max_certificates, &original, &cancel)
                })
                .await
                .ok_or_else(|| NorthwardError::RuntimeError {
                    reason: "Pulsar additional CA preparation owner failed".into(),
                })??;
            *self
                .ca_material
                .lock()
                .map_err(|_| NorthwardError::ShutdownIncomplete {
                    reason: "Pulsar additional CA owner poisoned".into(),
                })? = Some(receiving);
            builder = builder.with_certificate_chain(pem);
        }
        if let PulsarAuthConfig::Token { token } = &config.auth {
            builder = builder.with_auth(Authentication {
                name: "token".into(),
                data: token.clone().into_bytes(),
            });
        }
        let build = builder
            .with_max_frame_bytes(config.max_frame_bytes)
            .with_request_limits(RequestLimits::try_from(config)?)
            .with_connection_retry_options(ConnectionRetryOptions::default())
            .build();
        let client = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(NorthwardError::NotConnected),
            result = build => result.map_err(NativeFailure::from).map_err(NorthwardError::from)?,
        };
        *owner = Some(ProducerCache::new(client.clone(), producer.clone())?);
        Ok(client)
    }

    /// Preserve the first real task failure without consuming its necessary producer owner.
    pub(crate) fn record_failure(&self, reason: String) -> NorthwardResult<()> {
        let mut failure = self
            .failure
            .lock()
            .map_err(|_| NorthwardError::ShutdownIncomplete {
                reason: "Pulsar attempt failure owner poisoned".into(),
            })?;
        if failure.is_none() {
            *failure = Some(reason);
        }
        Ok(())
    }

    /// Cancel and join session tasks, retain unconfirmed producers, then join native work.
    /// No replacement or repeated shutdown may erase an already observed close failure.
    pub(crate) async fn shutdown(&self) -> NorthwardResult<()> {
        self.cancel.cancel();
        {
            let mut tasks = self.tasks.lock().await;
            while let Some(result) = tasks.join_next().await {
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => self.record_failure(error.to_string())?,
                    Err(error) => {
                        self.record_failure(format!("Pulsar session task owner failed: {error}"))?
                    }
                }
            }
            tasks
                .close()
                .map_err(|error| NorthwardError::ShutdownIncomplete {
                    reason: format!("Pulsar session task registry did not close: {error}"),
                })?;
        }
        let downlink_result = {
            let mut downlink = self.downlink.lock().await;
            match downlink.as_mut() {
                Some(subscription) => subscription.shutdown().await,
                None => Ok(()),
            }
        };
        let producer_result = {
            let mut producer = self.producer.lock().await;
            match producer.as_mut() {
                Some(cache) => match &cache.close_failure {
                    Some(failure) => Err(NorthwardError::from(failure)),
                    None => cache.close().await,
                },
                None => Ok(()),
            }
        };
        // Native join retires work, never substitutes for original broker closure proof.
        let native_result = self.work.shutdown().await;
        let mut reason = self
            .failure
            .lock()
            .map_err(|_| NorthwardError::ShutdownIncomplete {
                reason: "Pulsar attempt failure owner poisoned".into(),
            })?
            .clone();
        if let Err(error) = downlink_result {
            reason = Some(match reason {
                Some(previous) => format!("{previous}; retained downlink: {error}"),
                None => error.to_string(),
            });
        }
        if let Err(error) = producer_result {
            reason = Some(match reason {
                Some(previous) => format!("{previous}; retained producer: {error}"),
                None => error.to_string(),
            });
        }
        if let Err(error) = native_result {
            reason = Some(match reason {
                Some(previous) => format!("{previous}; native join failed: {error}"),
                None => format!("Pulsar native join failed: {error}"),
            });
        }
        match reason {
            Some(reason) => Err(NorthwardError::ShutdownIncomplete { reason }),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/attempt.rs"]
mod tests;
