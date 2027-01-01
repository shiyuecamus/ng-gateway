//! Full boot schema with direct read-only audit metadata fixtures; no control API runs.
use super::TestResult;
use ng_gateway_domain::{ports::control_history::ControlHistoryReader, settings::Sqlite};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_test_support::sqlite::{self, InstalledSqlite};
use sea_orm::{sqlx, DatabaseConnection};
use std::sync::Arc;
use tempfile::TempDir;
use uuid::Uuid;

/// A private installed pool preserves the real boot constraints and triggers.
pub(super) struct Fixture {
    db: DatabaseConnection,
    reader: DatabaseConnection,
    pub(super) history: Arc<dyn ControlHistoryReader>,
    rows: ByteBudget,
    repository: SqliteRepository,
    _directory: TempDir,
}
impl Fixture {
    pub(super) async fn new() -> TestResult<Self> {
        let native_budget = ByteBudget::try_new(64 * 1024 * 1024)?;
        let rows = ByteBudget::try_new(16 * 1024 * 1024)?;
        let directory = TempDir::new()?;
        let file = directory.path().join("control-history.db");
        let config = Sqlite {
            path: file
                .to_str()
                .ok_or("temporary SQLite path must be UTF-8")?
                .into(),
            max_read_connections: 1,
            max_value_bytes: 8 * 1024 * 1024,
            max_result_rows: 2048,
            max_result_bytes: 8 * 1024 * 1024,
            result_storage_bytes: rows.limit(),
            ..Sqlite::default()
        };
        let (repository, reader) =
            InstalledSqlite::open_with_reader_pool(&config, native_budget, [0x41; 32].into())
                .await?;
        let db = InstalledSqlite::fixture_connection(&config).await?;
        let history = repository.control_history_reader();
        let pool = reader.get_sqlite_connection_pool();
        let initial = pool.acquire().await?;
        // Retain the installed pool and observe the next member's actual row receipt.
        let options = pool
            .connect_options()
            .as_ref()
            .clone()
            .row_data_budget(&rows);
        pool.set_connect_options(options);
        initial.close().await?;
        let baseline = rows.used_bytes();
        let row = sqlx::query("SELECT 1").fetch_one(pool).await?;
        assert!(rows.used_bytes() > baseline);
        drop(row);
        assert_eq!(rows.used_bytes(), baseline);
        sqlx::query("INSERT INTO control_authority(authority_id,label,state,revision,created_at,updated_at) VALUES(?,'read fixture','unverified',1,?,?)")
            .bind(Uuid::from_u128(1).to_string())
            .bind("2026-10-30T00:00:00+00:00")
            .bind("2026-10-30T00:00:00+00:00")
            .execute(db.get_sqlite_connection_pool()).await?;
        Ok(Self {
            db,
            reader,
            history,
            rows,
            repository,
            _directory: directory,
        })
    }

    /// Seed inert retained metadata only. Real discovery/accounting insert triggers run.
    pub(super) async fn seed(&self, id: u32, principal: &str, created_at: &str) -> TestResult {
        let authority = Uuid::from_u128(1).to_string();
        let binding = format!("{{\"authorityId\":\"{authority}\",\"footprints\":[{{\"kind\":\"wholeAuthority\"}}],\"requiresTermination\":false,\"requiresRelease\":false}}");
        let result = sqlx::query("INSERT INTO control_operation(operation_id,principal,scope,idempotency_key,client_request,fingerprint,target_snapshot,credential_generation,channel_id,device_id,authority_id,authority_binding_revision,binding_json,max_footprints,max_binding_bytes,configuration_revision,requires_termination,requires_release,deadline,state,phase,phase_mask,event_count,max_events,max_event_bytes,max_json_depth,max_json_nodes,max_request_bytes,retained_bytes,remaining_bytes,created_at,updated_at) VALUES(?,?,'control',?,'{}',?,?,?,1,2,?,1,?,4,4096,1,0,0,?,'registered',NULL,0,0,32,4096,64,4096,4096,64,0,?,?)")
            .bind(Uuid::from_u128(u128::from(id)).to_string())
            .bind(principal).bind(format!("fixture-{id}")).bind("a".repeat(64))
            .bind(serde_json::to_string(&sqlite::registered_target(principal,"field"))?)
            .bind(principal.starts_with("user:").then_some(1_i64))
            .bind(authority).bind(binding).bind("2026-11-01T00:00:00+00:00")
            .bind(created_at).bind(created_at).execute(self.db.get_sqlite_connection_pool()).await?;
        assert_eq!(result.rows_affected(), 1);
        Ok(())
    }

    /// Trusted semantic projections preserve main data and never remove its constraints.
    pub(super) async fn project(&self, overrides: &[(&str, &str)]) -> TestResult {
        let columns = [
            "operation_id",
            "principal",
            "scope",
            "channel_id",
            "device_id",
            "authority_id",
            "state",
            "created_at",
            "updated_at",
        ];
        let fields = columns
            .iter()
            .map(|column| {
                let expression = overrides
                    .iter()
                    .find(|(name, _)| name == column)
                    .map_or(*column, |(_, value)| *value);
                format!("{expression} AS \"{column}\"")
            })
            .collect::<Vec<_>>()
            .join(",");
        sqlx::query("DROP VIEW IF EXISTS temp.control_operation")
            .execute(self.reader.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW control_operation AS SELECT {fields} FROM main.control_operation"
        )))
        .execute(self.reader.get_sqlite_connection_pool())
        .await?;
        Ok(())
    }

    pub(super) async fn close(self) -> TestResult {
        let Self {
            _directory,
            rows,
            repository,
            ..
        } = self;
        repository.close().await?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
