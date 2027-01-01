//! Independent trace on the installation's only SQLite writer.
use sea_orm::{
    sqlx::sqlite::SqliteOperation, ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement,
};
use std::{
    error::Error,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
        Arc,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Event {
    Insert,
    Receipt,
    Commit,
    Rollback,
}

pub(super) struct Transaction<'a> {
    writer: &'a DatabaseConnection,
    events: Receiver<Event>,
    failed: Arc<AtomicBool>,
}

impl<'a> Transaction<'a> {
    /// Events are emitted by SQLite itself. Never touch the invoking
    /// connection or panic in a callback on the native worker.
    pub(super) async fn observe(
        writer: &'a DatabaseConnection,
        mut on_write: impl FnMut(Event) -> bool + Send + 'static,
    ) -> Result<Self, Box<dyn Error>> {
        let (events, receiver) = mpsc::sync_channel(8);
        let failed = Arc::new(AtomicBool::new(false));
        let failure = Arc::clone(&failed);
        let record = move |event| {
            if events.try_send(event).is_err() {
                failure.store(true, Ordering::Release);
            }
        };
        let mut connection = writer.get_sqlite_connection_pool().acquire().await?;
        let mut handle = connection.lock_handle().await?;
        let update = record.clone();
        let invalid = Arc::clone(&failed);
        handle.set_update_hook(move |row| {
            let event = match (row.database, row.table, row.operation, row.rowid) {
                ("main", "engineering_asset", SqliteOperation::Insert, _) => Event::Insert,
                ("main", "gateway_writer_witness", SqliteOperation::Update, 1) => Event::Receipt,
                _ => return,
            };
            update(event);
            if !on_write(event) {
                invalid.store(true, Ordering::Release);
            }
        });
        let commit = record.clone();
        handle.set_commit_hook(move || {
            commit(Event::Commit);
            true
        });
        handle.set_rollback_hook(move || record(Event::Rollback));
        Ok(Self {
            writer,
            events: receiver,
            failed,
        })
    }

    pub(super) async fn finish(self) -> Result<Vec<Event>, Box<dyn Error>> {
        let mut connection = self.writer.get_sqlite_connection_pool().acquire().await?;
        let mut handle = connection.lock_handle().await?;
        handle.remove_update_hook();
        handle.remove_commit_hook();
        handle.remove_rollback_hook();
        if self.failed.load(Ordering::Acquire) {
            return Err("capture transaction observation lost an event or a rendezvous".into());
        }
        Ok(self.events.try_iter().collect())
    }
}

/// Read the committed bytes on a separate connection after native retirement.
pub(super) async fn receipt(db: &DatabaseConnection) -> Result<String, Box<dyn Error>> {
    Ok(db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT hex(receipt) AS value FROM gateway_writer_witness WHERE singleton=1",
        ))
        .await?
        .ok_or("missing receipt")?
        .try_get("", "value")?)
}
