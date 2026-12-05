//! Real boot SQLite and original Web/native ownership; no Gateway or protocol peer.

use crate::ingress::{
    owner::{Origin, Owner},
    RequestArrival,
};
use actix_web::rt::{System, SystemRunner};
use ng_gateway_domain::{
    ports::{driver_template::DriverTemplateReader, topology::TopologyReader},
    settings::RuntimeSettings,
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
    io::{Error as IoError, Result as StdResult},
    sync::Arc,
    time::Instant,
};
use tokio::runtime::{Builder, Runtime};

pub(crate) type TestResult<T = ()> = Result<T, Box<dyn StdError>>;

tokio::task_local! { static TEST_EXECUTION: RuntimeContext; }

pub(crate) struct OwnedSystem {
    runtime: SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(crate) fn new() -> Self {
        let original =
            ByteBudget::try_new(64 * 1024 * 1024).expect("device fixture original domain");
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original)
                .expect("device fixture owned runtime")
                .into();
        Self {
            runtime: System::with_tokio_rt(move || runtime),
            execution,
        }
    }
    pub(crate) fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime
            .block_on(TEST_EXECUTION.scope(self.execution.clone(), future))
    }
}

pub(crate) fn web_owner() -> StdResult<Shared<Owner>> {
    TEST_EXECUTION.with(|execution| {
        let process =
            Authority::new(execution.allocation_budget().clone()).map_err(IoError::other)?;
        Owner::new(execution.clone(), process.into(), 8, 2)
    })
}

pub(crate) fn arrival(owner: &Shared<Owner>) -> StdResult<RequestArrival> {
    let received_at = Instant::now();
    let origin = Owner::arrive(owner, received_at)?;
    let business = Origin::business(&origin)?;
    Ok(RequestArrival {
        received_at,
        origin,
        business,
    })
}

pub(crate) fn receiving(owner: &Shared<Owner>) -> StdResult<RequestInput<()>> {
    let arrival = arrival(owner)?;
    let original = arrival.business.allocation_budget().clone();
    RequestInput::new(arrival.business, || Ok(((), ByteLease::new(original))))
}

pub(crate) struct Seed<'a> {
    pub(crate) id: i32,
    pub(crate) channel_id: i32,
    pub(crate) name: &'a str,
    pub(crate) kind: &'a str,
    pub(crate) status: i16,
    pub(crate) config: &'a str,
}
impl<'a> Seed<'a> {
    pub(crate) fn new(id: i32, name: &'a str) -> Self {
        Self {
            id,
            channel_id: 1,
            name,
            kind: "fixture",
            status: 0,
            config: "{}",
        }
    }
}

pub(crate) struct Fixture {
    pub(crate) db: DatabaseConnection,
    pub(crate) seed_db: DatabaseConnection,
    pub(crate) rows: ByteBudget,
    repository: SqliteRepository,
    /// The temporary directory lives through the real reader and writer.
    _installed: InstalledSqlite,
}
impl Fixture {
    pub(crate) async fn new() -> TestResult<Self> {
        let rows = ByteBudget::try_new(16 * 1024 * 1024)?;
        let installed = InstalledSqlite::new().await?;
        let config = InstalledSqlite::config(installed.path())?;
        let seed_db = InstalledSqlite::fixture_connection(&config).await?;
        let budget = ByteBudget::try_new(RuntimeSettings::default().storage_bytes)?;
        let (repository, db) =
            InstalledSqlite::open_with_reader_pool(&config, budget, [0x41; 32].into()).await?;
        let pool = db.get_sqlite_connection_pool();
        let initial = pool.acquire().await?;
        // Keep the installed pool, including its only connection for TEMP projections.
        let options = pool
            .connect_options()
            .as_ref()
            .clone()
            .row_data_budget(&rows)
            .max_value_bytes(8 * 1024 * 1024)
            .max_result_rows(2048)
            .max_result_bytes(8 * 1024 * 1024);
        pool.set_connect_options(options);
        initial.close().await?;
        // Make the replacement connection ready before the test exhausts its retained-row budget.
        drop(pool.acquire().await?);
        sqlx::query("INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')")
            .bind(SDK_BOOT_CONTRACT).bind(SDK_VERSION).bind("a".repeat(64))
            .execute(seed_db.get_sqlite_connection_pool()).await?;
        for id in [1_i32, 2] {
            sqlx::query("INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(?,1,?,'{}','{}')")
                .bind(id).bind(format!("fixture-channel-{id}"))
                .execute(seed_db.get_sqlite_connection_pool()).await?;
            ConfigurationRow::seed(&seed_db, id).await?;
        }
        Ok(Self {
            db,
            seed_db,
            rows,
            repository,
            _installed: installed,
        })
    }

    pub(crate) async fn seed(&self, row: Seed<'_>) -> TestResult {
        let result = sqlx::query("INSERT INTO main.device(id,channel_id,device_name,device_type,status,driver_config) VALUES(?,?,?,?,?,?)")
            .bind(row.id).bind(row.channel_id).bind(row.name).bind(row.kind)
            .bind(row.status).bind(row.config)
            .execute(self.seed_db.get_sqlite_connection_pool()).await?;
        assert_eq!(result.rows_affected(), 1);
        Ok(())
    }

    /// Trusted test projections shadow the intact boot table on one connection.
    /// NULL/error/duplicate-name cases never change physical boot constraints or rows.
    pub(crate) async fn projection(&self, select: &str) -> TestResult {
        sqlx::query("DROP VIEW IF EXISTS temp.device")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW device AS {select}"
        )))
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        Ok(())
    }

    pub(crate) async fn project(&self, name: &str, status: &str, config: &str) -> TestResult {
        self.projection(&format!("SELECT id,channel_id,{name} AS device_name,device_type,{status} AS status,{config} AS driver_config FROM main.device")).await
    }

    pub(crate) fn reader(&self) -> Arc<dyn TopologyReader> {
        self.repository.topology_reader()
    }

    /// Serve workbook templates from the same installation as the device fixture.
    pub(crate) fn driver_template_reader(&self) -> Arc<dyn DriverTemplateReader> {
        self.repository.driver_template_reader()
    }

    pub(crate) async fn close(self) -> TestResult {
        self.repository.close().await?;
        assert_eq!(self.rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
