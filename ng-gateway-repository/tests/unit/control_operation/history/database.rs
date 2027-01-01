//! Full private boot schema and inert read projections; no registration or event-write API.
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
use std::{
    error::Error as StdError,
    io::{Error as IoError, ErrorKind as StdErrorKind},
};
use tokio::runtime::Handle;
use uuid::Uuid;

pub(super) type TestResult<T = ()> = Result<T, Box<dyn StdError + Send + Sync>>;

const OPERATION_COLUMNS: &[&str] = &[
    "operation_id",
    "principal",
    "scope",
    "idempotency_key",
    "client_request",
    "fingerprint",
    "completion_fingerprint",
    "cancellation_json",
    "target_snapshot",
    "channel_id",
    "device_id",
    "authority_id",
    "authority_binding_revision",
    "binding_json",
    "max_footprints",
    "max_binding_bytes",
    "configuration_revision",
    "requires_termination",
    "requires_release",
    "deadline",
    "state",
    "phase",
    "phase_mask",
    "event_count",
    "max_events",
    "max_event_bytes",
    "max_json_depth",
    "max_json_nodes",
    "max_request_bytes",
    "retained_bytes",
    "remaining_bytes",
    "created_at",
    "created_at_key",
    "updated_at",
];
const EVENT_COLUMNS: &[&str] = &[
    "operation_id",
    "sequence",
    "completion_fingerprint",
    "cancellation_json",
    "previous_state",
    "state",
    "phase",
    "phase_mask",
    "actor",
    "reason",
    "evidence",
    "recorded_at",
    "encoded_bytes",
];

/// One actual SQLite connection has independent native and row budgets.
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
        sqlx::query("INSERT INTO control_authority(authority_id,label,state,revision,created_at,updated_at) VALUES(?,'history read fixture','unverified',1,?,?)")
            .bind(Uuid::from_u128(1).to_string())
            .bind("2026-10-30T00:00:00+00:00").bind("2026-10-30T00:00:00+00:00")
            .execute(db.get_sqlite_connection_pool()).await?;
        Ok(Self {
            db,
            rows,
            native,
            _installed: installed,
        })
    }

    /// Retain only inert operation metadata under every real boot constraint/trigger.
    /// No claim, occupancy, session, dispatcher, protocol, or registration API is invoked.
    pub(super) async fn seed(
        &self,
        id: u32,
        principal: &str,
        scope: &str,
        key: &str,
        created_at: &str,
    ) -> TestResult {
        let authority = Uuid::from_u128(1).to_string();
        let binding = format!("{{\"authorityId\":\"{authority}\",\"footprints\":[{{\"kind\":\"wholeAuthority\"}}],\"requiresTermination\":false,\"requiresRelease\":false}}");
        let result = sqlx::query("INSERT INTO main.control_operation(operation_id,principal,scope,idempotency_key,client_request,fingerprint,target_snapshot,credential_generation,channel_id,device_id,authority_id,authority_binding_revision,binding_json,max_footprints,max_binding_bytes,configuration_revision,requires_termination,requires_release,deadline,state,phase,phase_mask,event_count,max_events,max_event_bytes,max_json_depth,max_json_nodes,max_request_bytes,retained_bytes,remaining_bytes,created_at,updated_at) VALUES(?,?,?,?,'{}',?,?,?,1,2,?,1,?,4,4096,1,0,0,?,'registered',NULL,0,0,32,4096,64,4096,4096,64,0,?,?)")
            .bind(Uuid::from_u128(u128::from(id)).to_string())
            .bind(principal).bind(scope).bind(key).bind("a".repeat(64))
            .bind(serde_json::to_string(&registered_target(principal,"field"))?)
            .bind(principal.starts_with("user:").then_some(1_i64))
            .bind(authority).bind(binding).bind("2030-01-01T00:00:00+00:00")
            .bind(created_at).bind(created_at).execute(self.db.get_sqlite_connection_pool()).await?;
        assert_eq!(result.rows_affected(), 1);
        Ok(())
    }

    /// Trusted SQL expressions replace selected read columns; all physical columns remain.
    pub(super) async fn project_operation(&self, overrides: &[(&str, &str)]) -> TestResult {
        let fields = projected_columns(OPERATION_COLUMNS, overrides)?;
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

    /// Project every original event column without modifying the main event table.
    pub(super) async fn project_events(&self, overrides: &[(&str, &str)]) -> TestResult {
        let fields = projected_columns(EVENT_COLUMNS, overrides)?;
        sqlx::query("DROP VIEW IF EXISTS temp.control_operation_event")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW control_operation_event AS SELECT {fields} FROM main.control_operation_event"
        ))).execute(self.db.get_sqlite_connection_pool()).await?;
        Ok(())
    }

    /// Create two inert SELECT rows per existing operation for read/decode/order comparison.
    /// These are semantic projections, not evidence of real registration or event insertion.
    /// Tests may pair this with an event_count=2 operation projection for a coherent read view.
    pub(super) async fn project_inert_events(&self, overrides: &[(&str, &str)]) -> TestResult {
        let fields = projected_columns(EVENT_COLUMNS, overrides)?;
        sqlx::query("DROP VIEW IF EXISTS temp.control_operation_event")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW control_operation_event AS WITH ordinals(sequence) AS (VALUES(2),(1)), history_rows AS (SELECT o.operation_id,ordinals.sequence,NULL AS completion_fingerprint,NULL AS cancellation_json,CASE WHEN ordinals.sequence=1 THEN NULL ELSE 'registered' END AS previous_state,'registered' AS state,NULL AS phase,0 AS phase_mask,o.principal AS actor,'inert historical metadata' AS reason,'{{}}' AS evidence,o.created_at AS recorded_at,1 AS encoded_bytes FROM main.control_operation o CROSS JOIN ordinals) SELECT {fields} FROM history_rows"
        ))).execute(self.db.get_sqlite_connection_pool()).await?;
        Ok(())
    }

    /// Omit actual operation columns on a fresh fixture before preparing either reader.
    pub(super) async fn omit_operation_columns(&self, omitted: &[&str]) -> TestResult {
        let fields = remaining_columns(OPERATION_COLUMNS, omitted)?;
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

    /// Omit actual event columns on a fresh inert two-row read projection.
    pub(super) async fn omit_event_columns(&self, omitted: &[&str]) -> TestResult {
        let fields = remaining_columns(EVENT_COLUMNS, omitted)?;
        sqlx::query("DROP VIEW IF EXISTS temp.control_operation_event")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW control_operation_event AS WITH ordinals(sequence) AS (VALUES(2),(1)), history_rows AS (SELECT o.operation_id,ordinals.sequence,NULL AS completion_fingerprint,NULL AS cancellation_json,CASE WHEN ordinals.sequence=1 THEN NULL ELSE 'registered' END AS previous_state,'registered' AS state,NULL AS phase,0 AS phase_mask,o.principal AS actor,'inert historical metadata' AS reason,'{{}}' AS evidence,o.created_at AS recorded_at,1 AS encoded_bytes FROM main.control_operation o CROSS JOIN ordinals) SELECT {fields} FROM history_rows"
        ))).execute(self.db.get_sqlite_connection_pool()).await?;
        Ok(())
    }

    /// Close the actual pool and then join its native worker before releasing row evidence.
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

/// Compose only trusted test projections, rejecting misspelled columns before SQL execution.
fn projected_columns(columns: &[&str], overrides: &[(&str, &str)]) -> TestResult<String> {
    if overrides.iter().any(|(name, _)| !columns.contains(name)) {
        return Err(IoError::new(
            StdErrorKind::InvalidInput,
            "unknown history projection column",
        )
        .into());
    }
    Ok(columns
        .iter()
        .map(|column| {
            let expression = overrides
                .iter()
                .find(|(name, _)| name == column)
                .map_or(*column, |(_, value)| *value);
            format!("{expression} AS \"{column}\"")
        })
        .collect::<Vec<_>>()
        .join(","))
}

/// Build only a checked, explicit subset of the known test projection columns.
fn remaining_columns(columns: &[&str], omitted: &[&str]) -> TestResult<String> {
    if omitted.iter().any(|column| !columns.contains(column)) {
        return Err(IoError::other("unknown omitted history projection column").into());
    }
    Ok(columns
        .iter()
        .filter(|column| !omitted.contains(column))
        .map(|column| format!("\"{column}\""))
        .collect::<Vec<_>>()
        .join(","))
}
