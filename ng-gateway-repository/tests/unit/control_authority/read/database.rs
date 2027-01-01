//! Real full-boot SQLite with inert authority metadata and read-only route projections.

use crate::control_operation;
use ng_gateway_models::control::binding::PhysicalAuthorityId;
use ng_gateway_runtime::admission::{native::NativeJoinScope, ByteBudget};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteConnectOptions, SqlitePoolOptions},
        ConnectOptions,
    },
    ConnectionTrait, DatabaseConnection, QueryResult, SqlxSqliteConnector,
};
use std::{error::Error as StdError, io::Error as IoError};
use tokio::runtime::Handle;
use uuid::Uuid;

/// Fallible test setup preserves original diagnostic detail.
pub(in crate::control_authority) type TestResult<T = ()> =
    Result<T, Box<dyn StdError + Send + Sync>>;

const AUTHORITY_COLUMNS: &[&str] = &[
    "authority_id",
    "label",
    "state",
    "revision",
    "created_at",
    "updated_at",
];
const ROUTE_COLUMNS: &[&str] = &[
    "authority_id",
    "device_id",
    "channel_id",
    "revision",
    "authority_revision",
    "state",
    "route_snapshot",
    "configuration_fingerprint",
    "verified_by",
    "verified_at",
    "verification_evidence",
    "updated_at",
];

/// One real connection separates native worker, row-data and caller receiving budgets.
pub(in crate::control_authority) struct Fixture {
    pub(in crate::control_authority) db: DatabaseConnection,
    pub(in crate::control_authority) rows: ByteBudget,
    native: NativeJoinScope,
    _installed: InstalledSqlite,
}

impl Fixture {
    /// Boot all real constraints without invoking registration, route mutation or a provider.
    pub(in crate::control_authority) async fn new() -> TestResult<Self> {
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
        sqlx::query("INSERT INTO control_authority(authority_id,label,state,revision,created_at,updated_at) VALUES(?,'read authority','unverified',1,?,?)")
            .bind(Uuid::from_u128(1).to_string()).bind("2026-10-30T01:02:03.123456789+00:00").bind("2026-10-30T01:02:03.123456789+00:00")
            .execute(db.get_sqlite_connection_pool()).await?;
        let fixture = Self {
            db,
            rows,
            native,
            _installed: installed,
        };
        fixture.route(&[], &[]).await?;
        Ok(fixture)
    }

    /// The test identity is valid and non-nil; no identity-generation API is called.
    pub(in crate::control_authority) fn id() -> TestResult<PhysicalAuthorityId> {
        Ok(Uuid::from_u128(1).try_into()?)
    }

    /// Override trusted authority read expressions without mutating the main authority.
    pub(in crate::control_authority) async fn authority(
        &self,
        overrides: &[(&str, &str)],
        omitted: &[&str],
    ) -> TestResult {
        let fields = columns(AUTHORITY_COLUMNS, overrides, omitted)?;
        sqlx::query("DROP VIEW IF EXISTS temp.control_authority")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW control_authority AS SELECT {fields} FROM main.control_authority"
        )))
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        Ok(())
    }

    /// A native TEMP VIEW supplies inert route rows; this is not route creation qualification.
    pub(in crate::control_authority) async fn route(
        &self,
        overrides: &[(&str, &str)],
        omitted: &[&str],
    ) -> TestResult {
        let fields = columns(ROUTE_COLUMNS, overrides, omitted)?;
        sqlx::query("DROP VIEW IF EXISTS temp.control_authority_route_binding")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE TEMP VIEW control_authority_route_binding AS WITH inert AS (SELECT authority_id,2 AS device_id,1 AS channel_id,1 AS revision,NULL AS authority_revision,'unverified' AS state,'{{}}' AS route_snapshot,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' AS configuration_fingerprint,NULL AS verified_by,NULL AS verified_at,NULL AS verification_evidence,updated_at FROM main.control_authority) SELECT {fields} FROM inert")))
            .execute(self.db.get_sqlite_connection_pool()).await?;
        Ok(())
    }

    /// Event rows are inert selected metadata; no engineering audit writer is called.
    pub(in crate::control_authority) async fn events(
        &self,
        overrides: &[(&str, &str)],
    ) -> TestResult {
        let fields = [
            ("id", "1"),
            ("authority_id", "authority_id"),
            ("device_id", "NULL"),
            ("kind", "'fixture'"),
            ("principal", "'engineer'"),
            ("reason", "'reason'"),
            ("snapshot", "'{}'"),
            ("evidence", "NULL"),
            ("recorded_at", "updated_at"),
        ];
        let selected = fields
            .iter()
            .map(|(name, default)| {
                let value = overrides
                    .iter()
                    .find(|(key, _)| key == name)
                    .map_or(*default, |(_, value)| *value);
                format!("{value} AS {name}")
            })
            .collect::<Vec<_>>()
            .join(",");
        sqlx::query("DROP VIEW IF EXISTS temp.control_authority_event")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE TEMP VIEW control_authority_event AS SELECT {selected} FROM main.control_authority"))).execute(self.db.get_sqlite_connection_pool()).await?;
        Ok(())
    }

    /// Read a projection row directly when malformed key text cannot match a valid lookup ID.
    pub(in crate::control_authority) async fn row(
        &self,
        authority: bool,
    ) -> TestResult<QueryResult> {
        let sql = if authority {
            "SELECT * FROM control_authority LIMIT 1"
        } else {
            "SELECT * FROM control_authority_route_binding LIMIT 1"
        };
        self.db
            .query_one_raw(control_operation::statement(sql, vec![]))
            .await?
            .ok_or_else(|| IoError::other("inert projection unexpectedly lacks its row").into())
    }

    /// Close the actual pool, then join its native worker and check row credit retirement.
    pub(in crate::control_authority) async fn close(self) -> TestResult {
        let Self {
            _installed,
            db,
            rows,
            native,
        } = self;
        let closed = db.close().await;
        let joined = native.shutdown().await;
        closed?;
        joined?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}

/// Test expressions remain explicit; omitted columns exercise native Option semantics.
fn columns(names: &[&str], overrides: &[(&str, &str)], omitted: &[&str]) -> TestResult<String> {
    if overrides.iter().any(|(name, _)| !names.contains(name))
        || omitted.iter().any(|name| !names.contains(name))
    {
        return Err(IoError::other("unknown authority/route fixture column").into());
    }
    Ok(names
        .iter()
        .filter(|name| !omitted.contains(name))
        .map(|name| {
            let expression = overrides
                .iter()
                .find(|(key, _)| key == name)
                .map_or(*name, |(_, value)| *value);
            format!("{expression} AS \"{name}\"")
        })
        .collect::<Vec<_>>()
        .join(","))
}
