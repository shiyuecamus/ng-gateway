use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::settings::{NGDbConfig, Sqlite};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
        ConnectOptions,
    },
    DatabaseConnection, SqlxSqliteConnector,
};
use std::time::Duration;
#[cfg(unix)]
use std::{os::unix::fs::PermissionsExt, path::PathBuf};
use tracing::{info, instrument, log::LevelFilter};

/// Open SQLite with durability verified on every physical pool connection.
#[instrument(name = "init_sqlite_db", skip_all)]
pub async fn init_db(config: &Sqlite) -> NGResult<DatabaseConnection> {
    info!(path = %config.db_path(), auto_create = config.auto_create,
        "Opening SQLite with DELETE journal and EXTRA synchronization");
    #[cfg(unix)]
    {
        let path = PathBuf::from(config.db_dir()).join(config.db_path());
        if config.auto_create {
            match tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .await
            {
                Ok(file) => drop(file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(NGError::InitializationError(format!(
                        "Cannot create private database file: {error}"
                    )))
                }
            }
        }
        tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .await
            .map_err(|error| {
                NGError::InitializationError(format!(
                    "Cannot protect the database credential store: {error}"
                ))
            })?;
    }
    connect_database(&config.to_url(), config).await
}

async fn connect_database(url: &str, config: &Sqlite) -> NGResult<DatabaseConnection> {
    let options = url
        .parse::<SqliteConnectOptions>()
        .map_err(|error| NGError::InitializationError(format!("Invalid SQLite options: {error}")))?
        .journal_mode(SqliteJournalMode::Delete)
        .synchronous(SqliteSynchronous::Extra)
        .foreign_keys(true)
        .busy_timeout(Duration::from_millis(config.timeout));
    let options = if cfg!(debug_assertions) {
        options.log_statements(LevelFilter::Info)
    } else {
        options.disable_statement_logging()
    };
    let pool = SqlitePoolOptions::new()
        .max_connections(config.max_connections)
        .acquire_timeout(Duration::from_millis(config.timeout))
        .idle_timeout(Duration::from_millis(config.idle_timeout))
        .max_lifetime(Duration::from_millis(config.max_lifetime))
        .after_connect(|connection, _| Box::pin(async move {
            // This callback also runs when the pool replaces an expired connection.
            // A one-off PRAGMA through DatabaseConnection would only affect one member.
            let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
                .fetch_one(&mut *connection).await?;
            let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
                .fetch_one(&mut *connection).await?;
            let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
                .fetch_one(&mut *connection).await?;
            if !journal.eq_ignore_ascii_case("delete") || synchronous != 3 || foreign_keys != 1 {
                return Err(sqlx::Error::Protocol(format!(
                    "SQLite connection mismatch: journal_mode={journal}, synchronous={synchronous}, foreign_keys={foreign_keys}; required DELETE/EXTRA/ON"
                )));
            }
            Ok(())
        }))
        .connect_with(options).await
        .map_err(|error| NGError::InitializationError(format!("SQLite durable connection failed: {error}")))?;
    Ok(SqlxSqliteConnector::from_sqlx_sqlite_pool(pool))
}

#[cfg(test)]
mod tests {
    use super::connect_database;
    use ng_gateway_models::settings::Sqlite;
    use sea_orm::sqlx;
    use tempfile::TempDir;

    #[tokio::test]
    async fn every_pool_connection_has_durable_settings() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = TempDir::new()?;
        let url = format!(
            "sqlite:{}?mode=rwc",
            directory.path().join("durability.db").display()
        );
        let config = Sqlite {
            max_connections: 4,
            ..Sqlite::default()
        };
        let database = connect_database(&url, &config).await?;
        let pool = database.get_sqlite_connection_pool();
        let mut held = Vec::new();
        for _ in 0..config.max_connections {
            held.push(pool.acquire().await?);
        }
        for connection in &mut held {
            let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
                .fetch_one(&mut **connection)
                .await?;
            let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
                .fetch_one(&mut **connection)
                .await?;
            let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
                .fetch_one(&mut **connection)
                .await?;
            assert_eq!(mode, "delete");
            assert_eq!(synchronous, 3);
            assert_eq!(foreign_keys, 1);
        }
        drop(held);
        database.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn committed_operation_survives_close_and_reopen(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let directory = TempDir::new()?;
        let url = format!(
            "sqlite:{}?mode=rwc",
            directory.path().join("operation.db").display()
        );
        let config = Sqlite::default();
        let database = connect_database(&url, &config).await?;
        let pool = database.get_sqlite_connection_pool();
        sqlx::query("CREATE TABLE operation_test (id INTEGER PRIMARY KEY, state TEXT NOT NULL)")
            .execute(pool)
            .await?;
        let mut transaction = pool.begin().await?;
        sqlx::query("INSERT INTO operation_test (id, state) VALUES (1, 'dispatching')")
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        database.close().await?;
        let reopened = connect_database(&url, &config).await?;
        let state: String = sqlx::query_scalar("SELECT state FROM operation_test WHERE id = 1")
            .fetch_one(reopened.get_sqlite_connection_pool())
            .await?;
        assert_eq!(state, "dispatching");
        reopened.close().await?;
        Ok(())
    }
}
