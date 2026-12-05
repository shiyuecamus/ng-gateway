//! Real installed repository and isolated request and SQLite row domains.
use crate::ingress::owner::{Origin, Owner};
use actix_web::rt::{System, SystemRunner};
use ng_gateway_domain::{ports::app_sub::AppSubReader, settings::Sqlite, web::input::RequestInput};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
};
use ng_gateway_sdk::{
    northward::model::QueuePolicy,
    retry::RetryPolicy,
    sdk::{SDK_BOOT_CONTRACT, SDK_VERSION},
};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{sqlx, DatabaseConnection};
use std::{
    error::Error as StdError,
    future::Future,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::Arc,
    time::Instant,
};
use tempfile::TempDir;
use tokio::runtime::{Builder, Runtime};
pub(super) type TestResult<T = ()> = Result<T, Box<dyn StdError>>;
tokio::task_local! { static TEST_EXECUTION:RuntimeContext; }
pub(super) struct OwnedSystem {
    runtime: SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original =
            ByteBudget::try_new(64 * 1024 * 1024).expect("subscription fixture original domain");
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original)
                .expect("subscription fixture runtime")
                .into();
        Self {
            runtime: System::with_tokio_rt(move || runtime),
            execution,
        }
    }
    pub(super) fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime
            .block_on(TEST_EXECUTION.scope(self.execution.clone(), future))
    }
}
pub(super) fn web_owner() -> StdResult<Shared<Owner>> {
    TEST_EXECUTION.with(|execution| {
        let process =
            Authority::new(execution.allocation_budget().clone()).map_err(IoError::other)?;
        Owner::new(execution.clone(), process.into(), 8, 2)
    })
}
pub(super) fn receiving(owner: &Shared<Owner>) -> StdResult<RequestInput<()>> {
    let origin = Owner::arrive(owner, Instant::now())?;
    let business = Origin::business(&origin)?;
    let original = business.allocation_budget().clone();
    RequestInput::new(business, || Ok(((), ByteLease::new(original))))
}
pub(super) struct Seed<'a> {
    pub(super) id: i32,
    pub(super) app_id: i32,
    pub(super) all: bool,
    pub(super) ids: Option<&'a str>,
    pub(super) priority: i16,
}
impl<'a> Seed<'a> {
    pub(super) fn new(id: i32, ids: Option<&'a str>) -> Self {
        Self {
            id,
            app_id: 1001,
            all: false,
            ids,
            priority: 0,
        }
    }
}
pub(super) struct Fixture {
    pub(super) db: DatabaseConnection,
    pub(super) seed_db: DatabaseConnection,
    pub(super) rows: ByteBudget,
    repository: SqliteRepository,
    _directory: TempDir,
}
impl Fixture {
    pub(super) async fn new() -> TestResult<Self> {
        let native_budget = ByteBudget::try_new(64 * 1024 * 1024)?;
        let rows = ByteBudget::try_new(16 * 1024 * 1024)?;
        let directory = TempDir::new()?;
        let path = directory.path().join("subscriptions.db");
        let config = Sqlite {
            path: path
                .to_str()
                .ok_or_else(|| IoError::from(StdErrorKind::InvalidInput))?
                .into(),
            max_read_connections: 1,
            max_value_bytes: 8 * 1024 * 1024,
            max_result_rows: 2048,
            max_result_bytes: 8 * 1024 * 1024,
            result_storage_bytes: rows.limit(),
            ..Sqlite::default()
        };
        InstalledSqlite::initialize_at(&config.database_file()).await?;
        let seed_db = InstalledSqlite::fixture_connection(&config).await?;
        let (repository, db) =
            InstalledSqlite::open_with_reader_pool(&config, native_budget, [0x41; 32].into())
                .await?;
        let pool = db.get_sqlite_connection_pool();
        let initial = pool.acquire().await?;
        // Measure the replacement physical connection in the test's original row domain.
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
        sqlx::query("INSERT INTO plugin(id,name,plugin_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1001,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/plugin',?,'{}')").bind(SDK_BOOT_CONTRACT).bind(SDK_VERSION).bind("a".repeat(64)).execute(seed_db.get_sqlite_connection_pool()).await?;
        let retry = serde_json::to_string(&RetryPolicy::default())?;
        let queue = serde_json::to_string(&QueuePolicy::default())?;
        for id in [1001_i32, 1002] {
            sqlx::query("INSERT INTO app(id,plugin_id,name,config,retry_policy,queue_policy,status,desired_revision,applied_revision,configuration_state) VALUES(?,1001,?,'{}',?,?,1,1,1,'disabled')").bind(id).bind(format!("fixture-app-{id}")).bind(&retry).bind(&queue).execute(seed_db.get_sqlite_connection_pool()).await?;
        }
        Ok(Self {
            db,
            seed_db,
            rows,
            repository,
            _directory: directory,
        })
    }
    pub(super) fn reader(&self) -> Arc<dyn AppSubReader> {
        self.repository.app_sub_reader()
    }
    pub(super) async fn seed(&self, row: Seed<'_>) -> TestResult {
        let inserted = sqlx::query(
            "INSERT INTO main.app_sub(id,app_id,all_devices,device_ids,priority) VALUES(?,?,?,?,?)",
        )
        .bind(row.id)
        .bind(row.app_id)
        .bind(row.all)
        .bind(row.ids)
        .bind(row.priority)
        .execute(self.seed_db.get_sqlite_connection_pool())
        .await?;
        assert_eq!(inserted.rows_affected(), 1);
        Ok(())
    }
    /// Trusted projections preserve physical boot tables and their constraints.
    pub(super) async fn project(&self, overrides: &[(&str, &str)]) -> TestResult {
        let fields = ["id", "app_id", "all_devices", "device_ids", "priority"]
            .iter()
            .map(|column| {
                let value = overrides
                    .iter()
                    .find(|(name, _)| name == column)
                    .map_or(*column, |(_, value)| *value);
                format!("{value} AS \"{column}\"")
            })
            .collect::<Vec<_>>()
            .join(",");
        sqlx::query("DROP VIEW IF EXISTS temp.app_sub")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW app_sub AS SELECT {fields} FROM main.app_sub"
        )))
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        Ok(())
    }
    /// JSON literals used by these fixtures contain no SQL apostrophe.
    pub(super) async fn json(&self, json: &str) -> TestResult {
        assert!(!json.contains('\''));
        self.project(&[("device_ids", &format!("'{json}'"))]).await
    }
    pub(super) async fn close(self) -> TestResult {
        let Self {
            repository,
            _directory,
            rows,
            ..
        } = self;
        repository.close().await?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
