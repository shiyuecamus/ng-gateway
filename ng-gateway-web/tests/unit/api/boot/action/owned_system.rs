//! Real boot SQLite and original Web/native domains; no control or provider runs.
use crate::{
    api::boot::action::ActionReads,
    ingress::owner::{Origin, Owner},
};
use actix_web::rt::{System, SystemRunner};
use ng_gateway_domain::{
    lifecycle::{installation::DatabaseOpen, ApplicationReadiness},
    ports::action::ActionReader,
    settings::Sqlite,
    web::input::RequestInput,
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
};
use ng_gateway_sdk::sdk::{SDK_BOOT_CONTRACT, SDK_VERSION};
use ng_gateway_test_support::{sqlite::InstalledSqlite, sqlite_rows::ConfigurationRow};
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
tokio::task_local! {static TEST_EXECUTION:RuntimeContext;}
pub(super) struct OwnedSystem {
    runtime: SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original =
            ByteBudget::try_new(64 * 1024 * 1024).expect("action fixture original domain");
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original)
                .expect("action fixture runtime")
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
    let budget = business.allocation_budget().clone();
    RequestInput::new(business, || Ok(((), ByteLease::new(budget))))
}
pub(super) struct Seed<'a> {
    pub(super) id: i32,
    pub(super) device_id: i32,
    pub(super) name: &'a str,
    pub(super) command: &'a str,
    pub(super) inputs: &'a str,
}
impl<'a> Seed<'a> {
    pub(super) fn new(id: i32, name: &'a str) -> Self {
        Self {
            id,
            device_id: 1,
            name,
            command: name,
            inputs: "[]",
        }
    }
}
struct Ready;

impl ApplicationReadiness for Ready {
    fn is_ready(&self) -> bool {
        true
    }
}

pub(super) struct Fixture {
    pub(super) db: DatabaseConnection,
    pub(super) seed_db: DatabaseConnection,
    pub(super) rows: ByteBudget,
    pub(super) reads: ActionReads,
    repository: SqliteRepository,
    config: Sqlite,
    _directory: TempDir,
}
impl Fixture {
    pub(super) async fn new() -> TestResult<Self> {
        let native_budget = ByteBudget::try_new(64 * 1024 * 1024)?;
        let readiness = Shared::try_new(&native_budget, || Ready)?
            .map(|ready| ready as &dyn ApplicationReadiness);
        let rows = ByteBudget::try_new(16 * 1024 * 1024)?;
        let directory = TempDir::new()?;
        let path = directory.path().join("actions.db");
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
        let reads = ActionReads::new(repository.action_reader(), readiness);
        let pool = db.get_sqlite_connection_pool();
        let initial = pool.acquire().await?;
        // The installed pool keeps its identity while the fixture measures its next row receipt.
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
        sqlx::query("INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')").bind(SDK_BOOT_CONTRACT).bind(SDK_VERSION).bind("a".repeat(64)).execute(seed_db.get_sqlite_connection_pool()).await?;
        sqlx::query("INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'fixture-channel','{}','{}')").execute(seed_db.get_sqlite_connection_pool()).await?;
        ConfigurationRow::seed(&seed_db, 1).await?;
        for id in [1_i32, 2] {
            sqlx::query("INSERT INTO device(id,channel_id,device_name,device_type,status,driver_config) VALUES(?,1,?,'fixture',0,'{}')").bind(id).bind(format!("fixture-device-{id}")).execute(seed_db.get_sqlite_connection_pool()).await?;
        }
        Ok(Self {
            db,
            seed_db,
            rows,
            reads,
            repository,
            config,
            _directory: directory,
        })
    }
    pub(super) async fn seed(&self, row: Seed<'_>) -> TestResult {
        let result = sqlx::query(
            "INSERT INTO main.action(id,device_id,name,command,inputs,target) VALUES(?,?,?,?,?,json_object('kind','parameters'))",
        )
        .bind(row.id)
        .bind(row.device_id)
        .bind(row.name)
        .bind(row.command)
        .bind(row.inputs)
        .execute(self.seed_db.get_sqlite_connection_pool())
        .await?;
        assert_eq!(result.rows_affected(), 1);
        Ok(())
    }
    /// Trusted projections only; physical tables and boot constraints remain intact.
    pub(super) async fn project(&self, overrides: &[(&str, &str)]) -> TestResult {
        let fields = ["id", "device_id", "name", "command", "inputs", "target"]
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
        sqlx::query("DROP VIEW IF EXISTS temp.action")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW action AS SELECT {fields} FROM main.action"
        )))
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        Ok(())
    }
    /// Escape SQL quoting without parsing or normalizing the original JSON bytes.
    pub(super) async fn json(&self, input: &str) -> TestResult {
        let expression = format!("'{}'", input.replace('\'', "''"));
        self.project(&[("inputs", &expression)]).await
    }
    pub(super) fn reader(&self) -> Arc<dyn ActionReader> {
        self.repository.action_reader()
    }

    pub(super) async fn reopen(&self) -> TestResult<SqliteRepository> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        Ok(SqliteRepository::open(&self.config, original.into(), DatabaseOpen::Client).await?)
    }

    pub(super) async fn close_pool(&self) -> TestResult {
        self.repository.close().await?;
        assert_eq!(self.rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }

    pub(super) async fn close(self) -> TestResult {
        self.close_pool().await
    }
}
