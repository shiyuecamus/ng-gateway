//! Bounded scheduling for typed SQLite mutations and their actual execution owners.

pub(crate) mod fingerprint;
pub(crate) mod input;
#[cfg(test)]
#[path = "../../tests/unit/control_queries.rs"]
pub(crate) mod observation;
mod queue;
mod witness;

use async_trait::async_trait;
use futures_util::FutureExt;
use ng_gateway_domain::{error::storage::WriterError, settings::SqliteWriterSettings};
use ng_gateway_runtime::admission::{future::AdmittedFuture, ByteBudget, ByteLease};
use queue::Dispatch;
use sea_orm::DatabaseConnection;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem::size_of,
    panic::AssertUnwindSafe,
    sync::{Arc, OnceLock, Weak},
    time::Instant,
};
use tokio::{
    runtime::Handle,
    sync::{
        oneshot::{self, Receiver},
        Mutex,
    },
    task::JoinHandle,
    time::Instant as TimeInstant,
};
use uuid::Uuid;

/// A mutation is an owned use case. Only repository implementations can execute it.
#[async_trait]
pub(crate) trait WriteCommand: Send + 'static {
    type Output: Send + 'static;
    type Error: From<WriterError> + Send + 'static;

    /// Perform the complete use case on the writer's private connection pool.
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<Self::Output, Self::Error>;
}

/// Durable completions may use the reservation unavailable to other classes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WriteClass {
    Completion,
    Control,
    Application,
    Maintenance,
}

/// Account for retained variable inputs and the command's bounded execution work.
#[derive(Clone, Copy)]
pub(crate) struct WriteAdmission {
    pub(crate) class: WriteClass,
    pub(crate) bytes: usize,
    pub(crate) work: usize,
    /// Applicable only until the command starts executing SQL.
    pub(crate) deadline: Option<Instant>,
}

type Job = AdmittedFuture<'static, Result<(), WriterError>>;

/// Only the single scheduling owner polls mutation futures. The physical writer
/// pool is never returned to a repository port or to a submitting caller.
pub(crate) struct SqliteWriter {
    active: Option<ActiveWriter>,
}

/// A process-owned write capability. Independent read clients never hold this state.
struct ActiveWriter {
    database: DatabaseConnection,
    reader: DatabaseConnection,
    dispatch: Arc<Dispatch>,
    original: ByteBudget,
    worker: Mutex<Option<JoinHandle<Result<(), WriterError>>>>,
    terminal: OnceLock<Result<(), WriterError>>,
}

impl SqliteWriter {
    pub(crate) fn accepting(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|owner| owner.dispatch.accepting())
    }

    /// Only the original SQL job dispatcher can answer this process-liveness check.
    pub(crate) async fn check_responsive(&self, until: TimeInstant) -> StdResult<()> {
        let active = self.active.as_ref().ok_or(StdErrorKind::NotConnected)?;
        if active.dispatch.failed() {
            return Err(StdErrorKind::NotConnected.into());
        }
        active.dispatch.pulse.check(until).await
    }
    pub(crate) fn recovery_batch(&self) -> usize {
        self.active
            .as_ref()
            .map_or(0, |owner| owner.dispatch.recovery_batch())
    }

    pub(crate) fn application_byte_limit(&self) -> usize {
        self.active
            .as_ref()
            .map_or(0, |owner| owner.dispatch.application_byte_limit())
    }
    /// Borrow the original domain while staging data for the installed writer.
    pub(crate) fn budget(&self) -> Result<&ByteBudget, WriterError> {
        self.active
            .as_ref()
            .map(|owner| &owner.original)
            .ok_or(WriterError::Unavailable)
    }

    /// Retain the actual owned command input through execution, independent of the HTTP waiter.
    pub(crate) fn retain_input(&self, bytes: usize) -> Result<ByteLease, WriterError> {
        self.budget()?.reserve(bytes).ok_or(WriterError::Capacity)
    }

    pub(crate) fn application_work_limit(&self) -> usize {
        self.active
            .as_ref()
            .map_or(0, |owner| owner.dispatch.application_work_limit())
    }
    pub(crate) fn read_only() -> Arc<Self> {
        Arc::new(Self { active: None })
    }

    pub(crate) fn start(
        database: DatabaseConnection,
        reader: DatabaseConnection,
        limits: SqliteWriterSettings,
        original: &ByteBudget,
    ) -> Result<Arc<Self>, WriterError> {
        limits.validate().map_err(|_| WriterError::TooLarge)?;
        let runtime = Handle::try_current().map_err(|_| WriterError::Unavailable)?;
        let dispatch = Arc::new(Dispatch::new(limits, original)?);
        let worker_dispatch = Arc::clone(&dispatch);
        let connection = database.clone();
        let future = AdmittedFuture::new(original, || async move {
            worker_dispatch.drive(connection).await
        })
        .ok_or(WriterError::Capacity)?;
        let worker = runtime.spawn(future);
        Ok(Arc::new(Self {
            active: Some(ActiveWriter {
                database,
                reader,
                dispatch,
                original: original.clone(),
                worker: Mutex::new(Some(worker)),
                terminal: OnceLock::new(),
            }),
        }))
    }

    /// Acquire queue permits before constructing an owned command. Variable payload
    /// allocations retain their original process data leases inside that command.
    pub(crate) async fn submit<C: WriteCommand>(
        &self,
        admission: WriteAdmission,
        make: impl FnOnce() -> Result<C, C::Error>,
    ) -> Result<C::Output, C::Error> {
        self.prepare(admission, make)?.enqueue().await
    }

    /// Reserve a future completion before any external side effect. The held
    /// slot is charged to ordinary work so it cannot consume the emergency
    /// reserve needed by already dispatched controls. It waits outside SQL.
    pub(crate) fn reserve_completion<C: WriteCommand>(
        &self,
        bytes: usize,
        work: usize,
        make: impl FnOnce() -> Result<C, C::Error>,
    ) -> Result<PreparedWrite<C::Output, C::Error>, C::Error> {
        let mut prepared = self.prepare(
            WriteAdmission {
                class: WriteClass::Control,
                bytes,
                work,
                deadline: None,
            },
            make,
        )?;
        prepared.class = WriteClass::Completion;
        Ok(prepared)
    }

    fn prepare<C: WriteCommand>(
        &self,
        admission: WriteAdmission,
        make: impl FnOnce() -> Result<C, C::Error>,
    ) -> Result<PreparedWrite<C::Output, C::Error>, C::Error> {
        let active = self.active.as_ref().ok_or(WriterError::Unavailable)?;
        let grant = active.dispatch.reserve(admission)?;
        let response_credit = active
            .original
            .reserve(size_of::<Result<C::Output, C::Error>>())
            .ok_or(WriterError::Capacity)?;
        let command = make()?;
        let operation_id = Uuid::new_v4();
        let (sender, receiver) = oneshot::channel();
        let database = active.database.clone();
        let commit = WriteCommit {
            receipt: operation_id,
            reader: active.reader.clone(),
            writer: database.clone(),
            dispatch: Arc::downgrade(&active.dispatch),
        };
        let dispatch = Arc::downgrade(&active.dispatch);
        let accepted = AdmittedFuture::new(&active.original, || async move {
            let owner = dispatch.upgrade();
            let failed = owner.as_ref().is_none_or(|owner| owner.failed());
            let (outcome, health) = if failed {
                (Err(WriterError::Unavailable.into()), Ok(()))
            } else if admission.deadline.is_some_and(|end| Instant::now() >= end) {
                (Err(WriterError::Expired.into()), Ok(()))
            } else {
                let execution = command.execute(&database, commit);
                match AssertUnwindSafe(execution).catch_unwind().await {
                    Ok(outcome) => (outcome, Ok(())),
                    Err(_) => (
                        Err(WriterError::CommitUnknown {
                            operation_id,
                            cause: Arc::new(IoError::other("SQLite writer command panicked")),
                        }
                        .into()),
                        Err(WriterError::Unavailable),
                    ),
                }
            };
            if let Some(owner) = owner.filter(|_| health.is_err()) {
                owner.fail();
            }
            // The command and its SQL connection have retired. Release queue work before
            // a caller on another worker can submit the next step using this receipt.
            drop(grant);
            let _unobserved = sender.send((outcome, response_credit));
            health
        })
        .ok_or(WriterError::Capacity)?;
        Ok(PreparedWrite {
            class: admission.class,
            dispatch: Arc::clone(&active.dispatch),
            job: accepted,
            operation_id,
            receiver,
        })
    }

    /// Fence submissions and retain the same join handle across waiter cancellation.
    pub(crate) async fn shutdown(&self) -> Result<(), WriterError> {
        let Some(active) = &self.active else {
            return Ok(());
        };
        active.dispatch.close();
        let mut worker = active.worker.lock().await;
        if let Some(result) = active.terminal.get() {
            return result.clone();
        }
        let handle = worker.as_mut().ok_or(WriterError::Unavailable)?;
        let result = handle.await.unwrap_or(Err(WriterError::Unavailable));
        let _ = active.terminal.set(result.clone());
        worker.take();
        result
    }
}

/// A bounded single-use command. Dropping an unsubmitted command releases
/// its grant. Once submitted the actual writer owns it through completion.
pub(crate) struct PreparedWrite<T, E> {
    class: WriteClass,
    dispatch: Arc<Dispatch>,
    job: Job,
    operation_id: Uuid,
    receiver: Receiver<(Result<T, E>, ByteLease)>,
}

impl<T, E: From<WriterError>> PreparedWrite<T, E> {
    /// Enqueue only when all input is available. Never suspend the writer
    /// waiting for a device, a deadline or an observation.
    pub(crate) async fn enqueue(self) -> Result<T, E> {
        self.dispatch.enqueue(self.class, self.job)?;
        let (result, _credit) =
            self.receiver
                .await
                .map_err(|cause| WriterError::CommitUnknown {
                    operation_id: self.operation_id,
                    cause: Arc::new(cause),
                })?;
        result
    }
}

/// A unique execution witness for a single accepted mutation transaction.
pub(crate) struct WriteCommit {
    receipt: Uuid,
    reader: DatabaseConnection,
    writer: DatabaseConnection,
    dispatch: Weak<Dispatch>,
}

impl Drop for SqliteWriter {
    fn drop(&mut self) {
        if let Some(active) = &self.active {
            active.dispatch.close();
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/writer.rs"]
mod tests;
