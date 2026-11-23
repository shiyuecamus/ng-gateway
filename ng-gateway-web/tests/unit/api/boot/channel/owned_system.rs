//! Shared fixture for a child test module of `api::boot::channel`.
//!
//! Uses the existing Actix runtime hook, full boot SQLite schema and native join
//! ownership. It does not construct a Gateway or bypass global authentication.
//! Tests of the receiving helper do not qualify production route authorization.

use crate::ingress::owner::{Origin, Owner};
use ng_gateway_models::{
    domain::{channel::ChannelPageParams, common::SortOrder},
    web::input::RequestInput,
};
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

pub(super) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

tokio::task_local! {
    static TEST_EXECUTION: RuntimeContext;
}

/// Use with `#[actix_web::rt::test(system = "fixture::OwnedSystem")]`.
pub(super) struct OwnedSystem {
    runtime: actix_web::rt::SystemRunner,
    execution: RuntimeContext,
}

impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original =
            ByteBudget::try_new(64 * 1024 * 1024).expect("channel fixture process domain");
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original,
        )
        .expect("channel fixture runtime owner")
        .into();
        Self {
            runtime: actix_web::rt::System::with_tokio_rt(move || runtime),
            execution,
        }
    }

    pub(super) fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.runtime
            .block_on(TEST_EXECUTION.scope(self.execution.clone(), future))
    }
}

pub(super) fn web_owner() -> io::Result<Shared<Owner>> {
    TEST_EXECUTION.with(|execution| {
        let process =
            Authority::new(execution.allocation_budget().clone()).map_err(io::Error::other)?;
        Owner::new(execution.clone(), process.into(), 8, 2)
    })
}

/// A real arrival creates the original receiving receipt before any page copy.
pub(super) fn receiving(owner: &Shared<Owner>) -> io::Result<RequestInput<()>> {
    let arrival = Owner::arrive(owner, Instant::now())?;
    let business = Origin::business(&arrival)?;
    let original = business.allocation_budget().clone();
    RequestInput::new(business, || Ok(((), ByteLease::new(original))))
}

/// Full boot initialization and a single actual native SQLite worker.
pub(super) struct Fixture {
    pub(super) db: DatabaseConnection,
    pub(super) rows: ByteBudget,
    native: NativeJoinScope,
}

impl Fixture {
    pub(super) async fn new() -> TestResult<Self> {
        let native = TEST_EXECUTION.with(|execution| {
            NativeJoinScope::new(execution.handle(), execution.allocation_budget(), 2)
        })?;
        // These bounds admit the complete schema and the cross-500-row fixture;
        // tests apply independent receiving pressure through the real Web owner.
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
        sqlx::query(
            "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) \
             VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
        )
        .bind(SDK_BOOT_CONTRACT)
        .bind(SDK_VERSION)
        .bind("a".repeat(64))
        .execute(db.get_sqlite_connection_pool())
        .await?;
        Ok(Self { db, rows, native })
    }

    /// Raw JSON text is deliberate: duplicate keys and malformed persisted input
    /// must reach the actual reader rather than being normalized by the fixture.
    pub(super) async fn seed_channel(
        &self,
        id: i32,
        name: &str,
        connection_policy: &str,
        driver_config: &str,
        period: Option<i64>,
        status: i32,
    ) -> TestResult {
        let result = sqlx::query(
            "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config,period,status) \
             VALUES(?,1,?,?,?,?,?)",
        )
        .bind(id)
        .bind(name)
        .bind(connection_policy)
        .bind(driver_config)
        .bind(period)
        .bind(status)
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        if result.rows_affected() != 1 {
            return Err(io::Error::other("channel fixture did not insert one row").into());
        }
        ChannelConfigurationRepository::insert_initial(&self.db, id).await?;
        Ok(())
    }

    pub(super) async fn close(self) -> TestResult {
        let Self { db, rows, native } = self;
        // Always collect native retirement, including a database-close error.
        let database_result = db.close().await;
        let native_result = native.shutdown().await;
        database_result?;
        native_result?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}

pub(super) fn params(
    page: u32,
    page_size: u32,
    name: Option<&str>,
    status: Option<i32>,
    sort_by: Option<&str>,
    sort_order: Option<SortOrder>,
) -> ChannelPageParams {
    serde_json::from_value(serde_json::json!({
        "name": name,
        "status": status,
        "page": page,
        "pageSize": page_size,
        "sortBy": sort_by,
        "sortOrder": sort_order,
        "startTime": null,
        "endTime": null,
    }))
    .expect("channel page fixture parameters match the public query schema")
}
