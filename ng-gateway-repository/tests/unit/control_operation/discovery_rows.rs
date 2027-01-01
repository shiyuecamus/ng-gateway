//! Full boot schema with direct read-only audit metadata fixtures; no control API runs.
use ng_gateway_runtime::admission::{native::NativeJoinScope, ByteBudget};
use ng_gateway_test_support::sqlite::{registered_target, InstalledSqlite};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteConnectOptions, SqlitePoolOptions},
        ConnectOptions,
    },
    DatabaseConnection, SqlxSqliteConnector,
};
use std::error::Error as StdError;
use tokio::runtime::Handle;
use uuid::Uuid;

pub(super) type TestResult<T = ()> = Result<T, Box<dyn StdError + Send + Sync>>;

/// A private native SQLite worker preserves the real boot constraints and triggers.
pub(super) struct Fixture {
    pub(super) db: DatabaseConnection,
    pub(super) rows: ByteBudget,
    native: NativeJoinScope,
    _installed: InstalledSqlite,
}
impl Fixture {
    pub(super) async fn new() -> TestResult<Self> {
        let native_budget = ByteBudget::try_new(64 * 1024 * 1024)?;
        let native = NativeJoinScope::new(&Handle::current(), &native_budget, 2)?;
        let rows = ByteBudget::try_new(16 * 1024 * 1024)?;
        let installed = InstalledSqlite::new().await?;
        let options = SqliteConnectOptions::new()
            .filename(installed.path())
            .admitted_on(&native)
            .row_data_budget(&rows)
            .max_value_bytes(8 * 1024 * 1024)
            .max_result_rows(2048)
            .max_result_bytes(8 * 1024 * 1024)
            .foreign_keys(true)
            .disable_statement_logging();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        let db = SqlxSqliteConnector::from_sqlx_sqlite_pool(pool);
        sqlx::query("INSERT INTO control_authority(authority_id,label,state,revision,created_at,updated_at) VALUES(?,'read fixture','unverified',1,?,?)")
            .bind(Uuid::from_u128(1).to_string())
            .bind("2026-10-30T00:00:00+00:00")
            .bind("2026-10-30T00:00:00+00:00")
            .execute(db.get_sqlite_connection_pool()).await?;
        Ok(Self {
            db,
            rows,
            native,
            _installed: installed,
        })
    }

    /// Seed inert retained metadata only. Real discovery/accounting insert triggers run.
    pub(super) async fn seed(&self, id: u32, principal: &str, created_at: &str) -> TestResult {
        let authority = Uuid::from_u128(1).to_string();
        let binding = format!("{{\"authorityId\":\"{authority}\",\"footprints\":[{{\"kind\":\"wholeAuthority\"}}],\"requiresTermination\":false,\"requiresRelease\":false}}");
        let result = sqlx::query("INSERT INTO control_operation(operation_id,principal,scope,idempotency_key,client_request,fingerprint,target_snapshot,credential_generation,channel_id,device_id,authority_id,authority_binding_revision,binding_json,max_footprints,max_binding_bytes,configuration_revision,requires_termination,requires_release,deadline,state,phase,phase_mask,event_count,max_events,max_event_bytes,max_json_depth,max_json_nodes,max_request_bytes,retained_bytes,remaining_bytes,created_at,updated_at) VALUES(?,?,'control',?,'{}',?,?,?,1,2,?,1,?,4,4096,1,0,0,?,'registered',NULL,0,0,32,4096,64,4096,4096,64,0,?,?)")
            .bind(Uuid::from_u128(u128::from(id)).to_string())
            .bind(principal).bind(format!("fixture-{id}")).bind("a".repeat(64))
            .bind(serde_json::to_string(&registered_target(principal,"field"))?)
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
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW control_operation AS SELECT {fields} FROM main.control_operation"
        )))
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        Ok(())
    }

    /// Project the discovery metadata while preserving every main table and insert trigger.
    pub(super) async fn project_discovery(&self, overrides: &[(&str, &str)]) -> TestResult {
        let columns = [
            "record_sequence",
            "operation_id",
            "principal",
            "state",
            "channel_id",
            "device_id",
            "authority_id",
            "created_at_key",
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
        sqlx::query("DROP VIEW IF EXISTS temp.control_operation_discovery")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE TEMP VIEW control_operation_discovery AS SELECT {fields} FROM main.control_operation_discovery")))
            .execute(self.db.get_sqlite_connection_pool()).await?;
        Ok(())
    }

    pub(super) async fn close(self) -> TestResult {
        let Self {
            _installed,
            db,
            rows,
            native,
        } = self;
        let database = db.close().await;
        let joined = native.shutdown().await;
        database?;
        joined?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
