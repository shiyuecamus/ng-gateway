//! Process-unique physical SQLite writer identity for commit resolution.

use sea_orm::sqlx::{self, sqlite::SqliteConnection, Executor};
use sqlx::Error as SqlxError;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// Register an immutable TEMP view on a newly created, natively supervised physical writer.
/// SQLite drops TEMP schema objects when this exact connection is destroyed.
pub async fn install(connection: &mut SqliteConnection) -> Result<(), SqlxError> {
    let prior = NEXT
        .try_update(Ordering::AcqRel, Ordering::Acquire, |id| id.checked_add(1))
        .map_err(|_| SqlxError::Protocol("SQLite writer connection identity exhausted".into()))?;
    let sql = format!(
        "CREATE TEMP VIEW ng_gateway_writer_connection_{:016x} AS SELECT 1",
        prior + 1
    );
    connection.execute(sqlx::AssertSqlSafe(sql)).await?;
    Ok(())
}

/// Compare the sole physical witness without querying a possibly absent TEMP object by name.
pub const SELECT: &str = "SELECT CASE WHEN count(*)=1 THEN min(name) END FROM temp.sqlite_schema WHERE type='view' AND name GLOB 'ng_gateway_writer_connection_*'";
