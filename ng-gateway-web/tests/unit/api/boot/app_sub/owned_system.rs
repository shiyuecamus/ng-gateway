//! Real boot SQLite and isolated native bookkeeping; no Gateway/provider is started.
use crate::ingress::owner::{Origin, Owner};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_runtime::{
    admission::{native::NativeJoinScope, ByteBudget, ByteLease},
    allocation::Shared,
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
};
use ng_gateway_sdk::{
    northward::model::QueuePolicy,
    retry::RetryPolicy,
    sdk::{SDK_BOOT_CONTRACT, SDK_VERSION},
};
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
tokio::task_local! { static TEST_EXECUTION:RuntimeContext; }
pub(super) struct OwnedSystem {
    runtime: actix_web::rt::SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original =
            ByteBudget::try_new(64 * 1024 * 1024).expect("subscription fixture original domain");
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original,
        )
        .expect("subscription fixture runtime")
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
pub(super) fn receiving(owner: &Shared<Owner>) -> io::Result<RequestInput<()>> {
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
    pub(super) rows: ByteBudget,
    native: NativeJoinScope,
}
impl Fixture {
    pub(super) async fn new() -> TestResult<Self> {
        let native_budget = ByteBudget::try_new(64 * 1024 * 1024)?;
        let native = TEST_EXECUTION
            .with(|execution| NativeJoinScope::new(execution.handle(), &native_budget, 2))?;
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
        sqlx::query("INSERT INTO plugin(id,name,plugin_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1001,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/plugin',?,'{}')").bind(SDK_BOOT_CONTRACT).bind(SDK_VERSION).bind("a".repeat(64)).execute(db.get_sqlite_connection_pool()).await?;
        let retry = serde_json::to_string(&RetryPolicy::default())?;
        let queue = serde_json::to_string(&QueuePolicy::default())?;
        for id in [1001_i32, 1002] {
            sqlx::query("INSERT INTO app(id,plugin_id,name,config,retry_policy,queue_policy,status,desired_revision,applied_revision,configuration_state) VALUES(?,1001,?,'{}',?,?,1,1,1,'disabled')").bind(id).bind(format!("fixture-app-{id}")).bind(&retry).bind(&queue).execute(db.get_sqlite_connection_pool()).await?;
        }
        Ok(Self { db, rows, native })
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
        .execute(self.db.get_sqlite_connection_pool())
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
        let Self { db, rows, native } = self;
        let database = db.close().await;
        let joined = native.shutdown().await;
        database?;
        joined?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
