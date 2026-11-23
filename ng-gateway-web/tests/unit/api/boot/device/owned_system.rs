//! Real boot SQLite and original Web/native ownership; no Gateway or protocol peer.

use crate::ingress::{
    owner::{Origin, Owner},
    RequestArrival,
};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_repository::channel_configuration::ChannelConfigurationRepository;
use ng_gateway_runtime::{
    admission::{native::NativeJoinScope, ByteBudget, ByteLease},
    allocation::Shared,
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
};
use ng_gateway_sdk::sdk::{SDK_BOOT_CONTRACT, SDK_VERSION};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteConnectOptions, SqlitePoolOptions},
        ConnectOptions,
    },
    DatabaseConnection, SqlxSqliteConnector,
};
use std::{io, time::Instant};

pub(crate) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

tokio::task_local! { static TEST_EXECUTION: RuntimeContext; }

pub(crate) struct OwnedSystem {
    runtime: actix_web::rt::SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(crate) fn new() -> Self {
        let original =
            ByteBudget::try_new(64 * 1024 * 1024).expect("device fixture original domain");
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original,
        )
        .expect("device fixture owned runtime")
        .into();
        Self {
            runtime: actix_web::rt::System::with_tokio_rt(move || runtime),
            execution,
        }
    }
    pub(crate) fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.runtime
            .block_on(TEST_EXECUTION.scope(self.execution.clone(), future))
    }
}

pub(crate) fn web_owner() -> io::Result<Shared<Owner>> {
    TEST_EXECUTION.with(|execution| {
        let process =
            Authority::new(execution.allocation_budget().clone()).map_err(io::Error::other)?;
        Owner::new(execution.clone(), process.into(), 8, 2)
    })
}

pub(crate) fn arrival(owner: &Shared<Owner>) -> io::Result<RequestArrival> {
    let received_at = Instant::now();
    let origin = Owner::arrive(owner, received_at)?;
    let business = Origin::business(&origin)?;
    Ok(RequestArrival {
        received_at,
        origin,
        business,
    })
}

pub(crate) fn receiving(owner: &Shared<Owner>) -> io::Result<RequestInput<()>> {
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
    pub(crate) rows: ByteBudget,
    native: NativeJoinScope,
}
impl Fixture {
    pub(crate) async fn new() -> TestResult<Self> {
        let native = TEST_EXECUTION.with(|execution| {
            NativeJoinScope::new(execution.handle(), execution.allocation_budget(), 2)
        })?;
        let rows = ByteBudget::try_new(16 * 1024 * 1024)?;
        let options = "sqlite::memory:"
            .parse::<SqliteConnectOptions>()?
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
        ng_gateway_storage::boot::initialize(&db).await?;
        sqlx::query("INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')")
            .bind(SDK_BOOT_CONTRACT).bind(SDK_VERSION).bind("a".repeat(64))
            .execute(db.get_sqlite_connection_pool()).await?;
        for id in [1_i32, 2] {
            sqlx::query("INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(?,1,?,'{}','{}')")
                .bind(id).bind(format!("fixture-channel-{id}"))
                .execute(db.get_sqlite_connection_pool()).await?;
            ChannelConfigurationRepository::insert_initial(&db, id).await?;
        }
        Ok(Self { db, rows, native })
    }

    pub(crate) async fn seed(&self, row: Seed<'_>) -> TestResult {
        let result = sqlx::query("INSERT INTO main.device(id,channel_id,device_name,device_type,status,driver_config) VALUES(?,?,?,?,?,?)")
            .bind(row.id).bind(row.channel_id).bind(row.name).bind(row.kind)
            .bind(row.status).bind(row.config)
            .execute(self.db.get_sqlite_connection_pool()).await?;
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

    pub(crate) async fn close(self) -> TestResult {
        let Self { db, rows, native } = self;
        let database_result = db.close().await;
        let native_result = native.shutdown().await;
        database_result?;
        native_result?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
