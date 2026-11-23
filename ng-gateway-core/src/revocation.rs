//! Host-runtime admission and retained completion for irreversible CRL generation knowledge.

use chrono::Utc;
use futures::FutureExt;
use ng_gateway_models::domain::revocation::RevocationLimits;
use ng_gateway_repository::revocation::{Error as RepositoryError, RevocationRepository};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    revocation::{Authority, Context, CrlGeneration},
};
use sea_orm::{DatabaseConnection, TransactionTrait};
use std::{
    collections::{BTreeMap, BTreeSet},
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, RwLock,
    },
    time::Instant,
};
use tokio::{
    sync::{oneshot, Mutex, Semaphore},
    task::JoinSet,
};

/// One host object is injected into all native drivers and survives their replacement.
pub(crate) struct Revocations {
    /// Every submitted task retains this shared state until actual completion.
    state: Arc<State>,
}

/// Cache publication is the linearization point for successful host admission.
struct Floor {
    /// Historical expired generations remain comparable and are never evicted.
    generations: BTreeMap<[u8; 32], CrlGeneration>,
    /// Readers cannot acknowledge old evidence while a database commit is publishing.
    updating: bool,
    /// Unknown commit/storage state fences all cached acknowledgments until restart reload.
    fault: bool,
}

/// Private owner contains the sole serializer, bounded queue, cache and completion set.
struct State {
    /// Shared application database; native runtimes never create their own pool.
    db: DatabaseConnection,
    /// All database work is driven on the host runtime.
    runtime: tokio::runtime::Handle,
    /// Startup-validated logical count and memory bounds.
    limits: RevocationLimits,
    /// Cache contains only committed complete issuer/scope records.
    floor: RwLock<Floor>,
    /// One writer owns validation, commit and cache publication.
    writer: Mutex<()>,
    /// Accepted callers, including abandoned responses, share one count budget.
    pending: Arc<Semaphore>,
    /// Complete retained batches remain charged until task completion.
    bytes: Arc<Semaphore>,
    /// Completed and running tasks remain owned until joined.
    tasks: Mutex<JoinSet<()>>,
    /// Shutdown seals new submissions before waiting for actual task completion.
    stopping: AtomicBool,
}

impl Revocations {
    /// Load existing floors before constructing any native driver or granting cached admission.
    pub(crate) async fn new(
        db: DatabaseConnection,
        limits: RevocationLimits,
        runtime: tokio::runtime::Handle,
    ) -> DriverResult<Arc<Self>> {
        limits
            .validate()
            .map_err(|cause| DriverError::ConfigurationError(cause.into()))?;
        let generations = RevocationRepository::list(&db, limits.max_scopes)
            .await
            .map_err(|cause| DriverError::ConfigurationError(cause.to_string()))?;
        Ok(Arc::new(Self {
            state: Arc::new(State {
                db,
                runtime,
                pending: Arc::new(Semaphore::new(limits.max_pending)),
                bytes: Arc::new(Semaphore::new(limits.max_pending_bytes)),
                limits,
                floor: RwLock::new(Floor {
                    generations: generations
                        .into_iter()
                        .map(|item| (item.scope, item))
                        .collect(),
                    updating: false,
                    fault: false,
                }),
                writer: Mutex::new(()),
                tasks: Mutex::new(JoinSet::new()),
                stopping: AtomicBool::new(false),
            }),
        }))
    }

    /// Retain real completions across dropped shutdown waiters; no task is aborted.
    pub(crate) async fn shutdown(&self) -> DriverResult<()> {
        self.state.stopping.store(true, Ordering::Release);
        let mut tasks = self.state.tasks.lock().await;
        while let Some(result) = tasks.join_next().await {
            result.map_err(|cause| DriverError::ShutdownIncomplete {
                reason: format!("revocation owner failed: {cause}"),
            })?;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Authority for Revocations {
    fn check(&self, generations: &[CrlGeneration]) -> DriverResult<()> {
        if self.state.stopping.load(Ordering::Acquire) {
            return Err(DriverError::ServiceUnavailable);
        }
        if generations.is_empty() || generations.len() > self.state.limits.max_generations {
            return Err(DriverError::ValidationError(
                "complete CRL batch exceeds admission".into(),
            ));
        }
        let floor = self
            .state
            .floor
            .read()
            .map_err(|_| DriverError::ServiceUnavailable)?;
        if floor.fault || floor.updating {
            return Err(DriverError::ServiceUnavailable);
        }
        let mut scopes = BTreeSet::new();
        let mut new_scopes = 0usize;
        for candidate in generations {
            candidate.validate(Utc::now().timestamp())?;
            if !scopes.insert(candidate.scope) {
                return Err(DriverError::ValidationError(
                    "duplicate CRL scope in complete batch".into(),
                ));
            }
            match floor.generations.get(&candidate.scope) {
                Some(previous)
                    if candidate.number < previous.number
                        || candidate.this_update < previous.this_update
                        || (candidate.number == previous.number && candidate != previous) =>
                {
                    return Err(DriverError::ValidationError(
                        "CRL generation rollback or conflict".into(),
                    ));
                }
                None => new_scopes += 1,
                _ => {}
            }
        }
        if floor
            .generations
            .len()
            .checked_add(new_scopes)
            .is_none_or(|size| size > self.state.limits.max_scopes)
        {
            return Err(exhausted());
        }
        Ok(())
    }

    async fn admit(&self, generations: Vec<CrlGeneration>, context: Context) -> DriverResult<()> {
        authority(&context)?;
        if self.state.stopping.load(Ordering::Acquire) {
            return Err(DriverError::ServiceUnavailable);
        }
        if generations.is_empty() || generations.len() > self.state.limits.max_generations {
            return Err(DriverError::ValidationError(
                "complete CRL batch exceeds admission".into(),
            ));
        }
        let mut scopes = BTreeSet::new();
        for generation in &generations {
            generation.validate(Utc::now().timestamp())?;
            if !scopes.insert(generation.scope) {
                return Err(DriverError::ValidationError(
                    "duplicate CRL scope in complete batch".into(),
                ));
            }
        }
        {
            let floor = self
                .state
                .floor
                .read()
                .map_err(|_| DriverError::ServiceUnavailable)?;
            if floor.fault {
                return Err(DriverError::ServiceUnavailable);
            }
            if !floor.updating
                && generations
                    .iter()
                    .all(|item| floor.generations.get(&item.scope) == Some(item))
            {
                return Ok(());
            }
        }
        let count = Arc::clone(&self.state.pending)
            .try_acquire_owned()
            .map_err(|_| exhausted())?;
        let charge = generations
            .capacity()
            .checked_mul(std::mem::size_of::<CrlGeneration>())
            .and_then(|size| size.checked_add(256))
            .ok_or_else(exhausted)?;
        let bytes = Arc::clone(&self.state.bytes)
            .try_acquire_many_owned(u32::try_from(charge).map_err(|_| exhausted())?)
            .map_err(|_| exhausted())?;
        let (reply, response) = oneshot::channel();
        {
            let mut tasks = self.state.tasks.lock().await;
            if self.state.stopping.load(Ordering::Acquire) {
                return Err(DriverError::ServiceUnavailable);
            }
            while let Some(result) = tasks.try_join_next() {
                if let Err(cause) = result {
                    return Err(DriverError::ShutdownIncomplete {
                        reason: format!("revocation owner failed: {cause}"),
                    });
                }
            }
            let state = Arc::clone(&self.state);
            let worker_context = context.clone();
            tasks.spawn_on(
                async move {
                    let result = match AssertUnwindSafe(state.admit(generations, &worker_context))
                        .catch_unwind()
                        .await
                    {
                        Ok(result) => result,
                        Err(_) => {
                            if let Ok(mut floor) = state.floor.write() {
                                floor.fault = true;
                                floor.updating = false;
                            }
                            Err(DriverError::ConfigurationError(
                                "revocation owner panicked; security admission is fenced".into(),
                            ))
                        }
                    };
                    let _ = reply.send(result);
                    drop(bytes);
                    drop(count);
                },
                &self.state.runtime,
            );
        }
        // Native callbacks can be polled by another dylib's Tokio runtime. Create the
        // host timer under its own reactor without retaining an enter guard across await.
        let deadline = {
            let _entered = self.state.runtime.enter();
            tokio::time::sleep_until(context.deadline.into())
        };
        tokio::pin!(deadline);
        tokio::select! {
            biased;
            _=context.cancel.cancelled()=>Err(DriverError::ServiceUnavailable),
            _=&mut deadline=>Err(DriverError::Timeout(std::time::Duration::ZERO)),
            result=response=>result.map_err(|_| DriverError::ServiceUnavailable)?,
        }
    }
}

impl State {
    /// Once SQL begins, caller loss cannot orphan a transaction or its cache publication.
    async fn admit(&self, generations: Vec<CrlGeneration>, context: &Context) -> DriverResult<()> {
        let _writer = tokio::select! {
            biased;
            _=context.cancel.cancelled()=>return Err(DriverError::ServiceUnavailable),
            _=tokio::time::sleep_until(context.deadline.into())=>return Err(DriverError::Timeout(std::time::Duration::ZERO)),
            lock=self.writer.lock()=>lock,
        };
        authority(context)?;
        if self.stopping.load(Ordering::Acquire) {
            return Err(DriverError::ServiceUnavailable);
        }
        {
            let mut floor = self
                .floor
                .write()
                .map_err(|_| DriverError::ServiceUnavailable)?;
            if floor.fault {
                return Err(DriverError::ServiceUnavailable);
            }
            floor.updating = true;
        }
        let result = async {
            let transaction = self.db.begin().await.map_err(RepositoryError::from)?;
            if let Err(cause) = RevocationRepository::admit(
                &transaction,
                &generations,
                self.limits.max_scopes,
                Utc::now().timestamp(),
            )
            .await
            {
                transaction
                    .rollback()
                    .await
                    .map_err(RepositoryError::from)?;
                return Err(cause);
            }
            transaction.commit().await.map_err(RepositoryError::from)
        }
        .await;
        let mut floor = self
            .floor
            .write()
            .map_err(|_| DriverError::ServiceUnavailable)?;
        floor.updating = false;
        match result {
            Ok(()) => {
                for item in generations {
                    floor.generations.insert(item.scope, item);
                }
                Ok(())
            }
            Err(cause) => {
                if matches!(
                    cause,
                    RepositoryError::Storage(_) | RepositoryError::Corrupt
                ) {
                    floor.fault = true;
                }
                Err(DriverError::ConfigurationError(cause.to_string()))
            }
        }
    }
}

/// Observation authority is checked independently of durable knowledge and revocation time.
fn authority(context: &Context) -> DriverResult<()> {
    if context.cancel.is_cancelled() {
        return Err(DriverError::ServiceUnavailable);
    }
    if Instant::now() >= context.deadline {
        return Err(DriverError::Timeout(std::time::Duration::ZERO));
    }
    Ok(())
}

/// A count/bytes rejection never starts another task or evicts an existing floor.
fn exhausted() -> DriverError {
    DriverError::ResourceExhausted {
        resource: "host revocation admission".into(),
    }
}

#[cfg(test)]
#[path = "../tests/unit/revocation/mod.rs"]
mod tests;
