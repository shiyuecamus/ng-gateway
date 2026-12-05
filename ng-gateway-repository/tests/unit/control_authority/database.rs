//! Isolated boot SQLite for private metadata fingerprinting only.
use ng_gateway_runtime::{
    admission::{native::NativeJoinScope, ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT;
use ng_gateway_test_support::sqlite::InstalledSqlite;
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

pub(super) type TestResult<T = ()> = Result<T, Box<dyn StdError>>;
pub(super) const CHECKSUM: &str =
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub(super) const DRIVER_TYPE: &str = "modbus";
pub(super) const VERSION: &str = "1.0.0";
pub(super) const SDK: &str = "test-sdk";

pub(super) struct Fixture {
    pub(super) db: DatabaseConnection,
    pub(super) original: ByteBudget,
    rows: ByteBudget,
    native: NativeJoinScope,
    _installed: InstalledSqlite,
}
impl Fixture {
    pub(super) async fn new() -> TestResult<Self> {
        let native_budget = ByteBudget::try_new(16 * 1024 * 1024)?;
        let native = NativeJoinScope::new(&Handle::current(), &native_budget, 2)?;
        // Real boot branding seeds include the current UI logo and favicon BLOBs.
        let rows = ByteBudget::try_new(16 * 1024 * 1024)?;
        let installed = InstalledSqlite::new().await?;
        let options = SqliteConnectOptions::new()
            .filename(installed.path())
            .admitted_on(&native)
            .row_data_budget(&rows)
            .max_value_bytes(8 * 1024 * 1024)
            .max_result_rows(1024)
            .max_result_bytes(8 * 1024 * 1024)
            .foreign_keys(true)
            .disable_statement_logging();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        let db = SqlxSqliteConnector::from_sqlx_sqlite_pool(pool);
        let encoding: String = sqlx::query_scalar("PRAGMA encoding")
            .fetch_one(db.get_sqlite_connection_pool())
            .await?;
        assert_eq!(encoding, "UTF-8");
        sqlx::query("INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'private metadata fixture',?,0,?,?,?,2,1,1,'/fixture/driver',?,'{}')").bind(DRIVER_TYPE).bind(VERSION).bind(SDK_BOOT_CONTRACT).bind(SDK).bind(CHECKSUM).execute(db.get_sqlite_connection_pool()).await?;
        sqlx::query("INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'private metadata channel','{}','{}')").execute(db.get_sqlite_connection_pool()).await?;
        sqlx::query("INSERT INTO device(id,channel_id,device_name,device_type,status,driver_config) VALUES(7,1,'private metadata device','fixture',0,'{}')").execute(db.get_sqlite_connection_pool()).await?;
        Ok(Self {
            db,
            original: ByteBudget::try_new(64 * 1024 * 1024)?,
            rows,
            native,
            _installed: installed,
        })
    }
    pub(super) fn receiving(&self) -> TestResult<Shared<DataLease>> {
        Ok(Shared::try_new(&self.original, || {
            DataLease::from(ByteLease::new(self.original.clone()))
        })?)
    }
    /// Only TEMP projections change. No boot CHECK, physical record, route, or authority is altered.
    pub(super) async fn project(&self, boot: &str, channel: &str, device: &str) -> TestResult {
        self.project_sql(
            &quote(channel),
            &quote(device),
            "driver_id",
            &[("boot_contract", &quote(boot))],
        )
        .await
    }

    /// SQL expressions affect only TEMP metadata projections used by the private reader.
    pub(super) async fn project_sql(
        &self,
        channel: &str,
        device: &str,
        driver_id: &str,
        artifact: &[(&str, &str)],
    ) -> TestResult {
        for name in ["driver", "channel", "device"] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP VIEW IF EXISTS temp.{name}"
            )))
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        }
        let fields = [
            "checksum",
            "driver_type",
            "version",
            "boot_contract",
            "sdk_version",
            "os_type",
            "os_arch",
            "size",
        ]
        .map(|column| {
            let expression = artifact
                .iter()
                .find_map(|(name, expression)| (*name == column).then_some(*expression))
                .unwrap_or(column);
            format!("{expression} AS {column}")
        })
        .join(",");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW driver AS SELECT id,{fields} FROM main.driver"
        )))
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW channel AS SELECT id,{driver_id} AS driver_id,{channel} AS driver_config FROM main.channel"
        )))
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW device AS SELECT id,channel_id,{device} AS driver_config FROM main.device"
        )))
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        Ok(())
    }
    pub(super) async fn close(self) -> TestResult {
        let Self {
            _installed,
            db,
            original,
            rows,
            native,
        } = self;
        let database = db.close().await;
        let joined = native.shutdown().await;
        database?;
        joined?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Exact fixture input bytes excluding boot_contract, without an SQL oracle that repeats the fix.
pub(super) fn without_boot(channel: &str, device: &str) -> TestResult<u64> {
    let count = [channel, device, CHECKSUM, DRIVER_TYPE, VERSION, SDK]
        .iter()
        .try_fold(0usize, |sum, value| {
            sum.checked_add(value.len())
                .ok_or("fixture byte sum overflow")
        })?;
    Ok(u64::try_from(count)?)
}
