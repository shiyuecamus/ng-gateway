//! Handler ownership from event receipt to queue-generation retirement.

use super::{
    capacity::{EventCapacity, EventQueuePause},
    NorthwardEventEnvelope, NorthwardEventsBus,
};
use ng_gateway_common::{
    metrics::{
        channel::{bounded, InstrumentedReceiver},
        NGMetricsHub,
    },
    settings::resource_quotas::{configuration, SOURCE_OBSERVATION_RESERVATION_BYTES},
};
#[cfg(test)]
use ng_gateway_domain::web::input::RequestInput;
use ng_gateway_domain::{
    domain::resource_quota::{
        northward_queue::{NorthwardEventQueueLimit, NorthwardEventQueueQuotaPatch},
        QuotaPolicyWitness,
    },
    error::{NGError, NGResult},
    ports::runtime_quotas::QuotaApplyContext,
    settings::Settings,
};
use ng_gateway_runtime::admission::blocking::BlockingWork;
use std::{future::Future, sync::Arc};
use tokio::{
    sync::oneshot,
    task::JoinSet,
    time::{timeout_at, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::{error, Instrument};

impl NorthwardEventsBus {
    /// Keep the existing sender usable if quiescence or the original request expires.
    pub(crate) async fn replace_queue(
        &self,
        metrics: Arc<NGMetricsHub>,
        limit: NorthwardEventQueueLimit,
        expected: QuotaPolicyWitness,
        authority: QueueCutover,
        deadline: Instant,
    ) -> NGResult<u64> {
        limit.validate()?;
        authority.check()?;
        if Instant::now() >= deadline {
            return Err(drain_unconfirmed());
        }
        let pause = EventCapacity::pause_queue(&self.capacity, expected)?;
        timeout_at(deadline, pause.drain())
            .await
            .map_err(|_| drain_unconfirmed())?;
        authority.check()?;
        timeout_at(deadline, authority.confirm_source(limit))
            .await
            .map_err(|_| drain_unconfirmed())??;
        authority.check()?;
        if Instant::now() >= deadline {
            return Err(drain_unconfirmed());
        }
        let (ack, readback) = oneshot::channel();
        self.queue_updates
            .try_send(QueueReplacement {
                metrics,
                limit,
                authority,
                deadline,
                pause,
                ack,
            })
            .map_err(|_| NGError::ServiceUnavailable)?;
        timeout_at(deadline, readback)
            .await
            .map_err(|_| drain_unconfirmed())?
            .map_err(|_| NGError::ServiceUnavailable)?
    }

    pub(crate) async fn process<Work>(
        &self,
        mut receiver: InstrumentedReceiver<NorthwardEventEnvelope>,
        token: CancellationToken,
        handle: impl Fn(NorthwardEventEnvelope) -> Work,
    ) where
        Work: Future<Output = ()> + Send + 'static,
    {
        let Some(mut queue_commands) = self.queue_commands.lock().take() else {
            error!("A northward event processor already owns queue replacements");
            return;
        };
        let mut handlers = JoinSet::new();
        let mut receiving = true;
        while receiving || !handlers.is_empty() {
            tokio::select! {
                biased;
                _ = token.cancelled() => break,
                result = handlers.join_next(), if !handlers.is_empty() => {
                    if let Some(Err(error)) = result {
                        error!(%error, "Northward command handler terminated unexpectedly");
                    }
                }
                command = queue_commands.recv(), if receiving && handlers.is_empty() => {
                    let Some(command) = command else { break; };
                    command.apply(self, &mut receiver);
                }
                event = receiver.recv(), if receiving => {
                    let Some(envelope) = event else {
                        // A sender swap only retires the queue. Its already dispatched
                        // handlers are still authoritative and must be joined normally.
                        receiving = false;
                        continue;
                    };
                    let permit = tokio::select! {
                        biased;
                        _ = token.cancelled() => break,
                        permit = self.acquire_execution() => permit,
                    };
                    let work = handle(envelope);
                    handlers.spawn(async move {
                        let _execution = permit;
                        work.await;
                    }.in_current_span());
                }
            }
        }
        drop(receiver);
        // At process shutdown cancel and join the retained handlers as before.
        handlers.shutdown().await;
    }
}

/// The queue only installs a policy after the selected source and authorization still agree.
pub(crate) enum QueueCutover {
    Operator {
        context: QuotaApplyContext,
        settings: Settings,
    },
    #[cfg(test)]
    Fixture(RequestInput<()>),
}

impl QueueCutover {
    fn check(&self) -> NGResult<()> {
        match self {
            Self::Operator { context, .. } => context.check(),
            #[cfg(test)]
            Self::Fixture(request) => request.check().map_err(NGError::from),
        }
    }

    async fn confirm_source(&self, limit: NorthwardEventQueueLimit) -> NGResult<()> {
        let (context, settings) = match self {
            Self::Operator { context, settings } => (context, settings),
            #[cfg(test)]
            Self::Fixture(_) => return Ok(()),
        };
        let origin = context.request.origin();
        let storage = origin.allocation_budget();
        let output = origin.output_owner()?;
        let credit = storage
            .reserve(SOURCE_OBSERVATION_RESERVATION_BYTES)
            .ok_or(NGError::DataAdmission)?;
        let settings = settings.clone();
        let expected_hash = context.confirmed_source_hash.clone();
        // Use the original request's native slots. A local writer can ignore
        // the advisory lock while the prior queue is still draining.
        let (work, result) = BlockingWork::new(storage, move || {
            move || {
                let _credit = credit;
                Ok(
                    configuration::<NorthwardEventQueueQuotaPatch>(&settings).and_then(|source| {
                        if source.source_hash.as_deref() != Some(expected_hash.as_str())
                            || source
                                .fields
                                .first()
                                .is_none_or(|field| field.desired != limit.0.into())
                        {
                            return Err(NGError::ConfigurationConflict(
                                "Northward physical queue configuration changed during drain"
                                    .into(),
                            ));
                        }
                        Ok(())
                    }),
                )
            }
        })?;
        output.spawn_blocking(work)?.await?;
        result.await?
    }
}

/// One original request has exclusive ownership of a pending physical queue cutover.
pub(super) struct QueueReplacement {
    metrics: Arc<NGMetricsHub>,
    limit: NorthwardEventQueueLimit,
    authority: QueueCutover,
    deadline: Instant,
    pause: EventQueuePause,
    ack: oneshot::Sender<NGResult<u64>>,
}

impl QueueReplacement {
    fn apply(
        self,
        bus: &NorthwardEventsBus,
        previous: &mut InstrumentedReceiver<NorthwardEventEnvelope>,
    ) {
        let Self {
            metrics,
            limit,
            authority,
            deadline,
            pause,
            ack,
        } = self;
        let result = (|| {
            if ack.is_closed() || Instant::now() >= deadline {
                return Err(drain_unconfirmed());
            }
            authority.check()?;
            // The old mailbox has already drained and the actual handlers have
            // joined. No accepted payload is duplicated into the replacement.
            let (sender, receiver) = bounded(&metrics, "northward_events", limit.0)?;
            drop(std::mem::replace(previous, receiver));
            Ok(pause.publish(|| bus.swap_sender(sender)))
        })();
        // No new admission can observe the retired endpoint.
        drop(pause);
        let _ = ack.send(result);
    }
}

fn drain_unconfirmed() -> NGError {
    NGError::InvalidStateError("Northward physical queue drain was not confirmed".into())
}
