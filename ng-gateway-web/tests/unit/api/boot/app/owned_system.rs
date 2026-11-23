//! Boot SQLite and original Web ownership without a running Gateway/provider.
use crate::ingress::{
    owner::{Origin, Owner},
    RequestArrival,
};
use ng_gateway_models::web::input::RequestInput;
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
pub(super) const VALID_QUEUE_JSON: &str = r#"{"latestCapacity":10000,"latestMaxBytes":33554432,"deliveryMaxInFlight":16,"deliveryMaxPayloadBytes":262144,"deliveryTimeoutMs":30000,"deliveryRetryMs":1000}"#;
tokio::task_local! {static TEST_EXECUTION:RuntimeContext;}
pub(super) struct OwnedSystem {
    runtime: actix_web::rt::SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original = ByteBudget::try_new(64 * 1024 * 1024).expect("app fixture original domain");
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original,
        )
        .expect("app fixture owned runtime")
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
        Owner::new(execution.clone(), process.into(), 16, 2)
    })
}
pub(super) fn arrival(owner: &Shared<Owner>) -> io::Result<RequestArrival> {
    let received_at = Instant::now();
    let origin = Owner::arrive(owner, received_at)?;
    let business = Origin::business(&origin)?;
    Ok(RequestArrival {
        received_at,
        origin,
        business,
    })
}
pub(super) fn receiving(owner: &Shared<Owner>) -> io::Result<RequestInput<()>> {
    let business = arrival(owner)?.business;
    let budget = business.allocation_budget().clone();
    RequestInput::new(business, || Ok(((), ByteLease::new(budget))))
}
pub(super) struct Seed<'a> {
    pub(super) id: i32,
    pub(super) plugin_id: i32,
    pub(super) name: &'a str,
    pub(super) description: Option<&'a str>,
    pub(super) config: &'a str,
    pub(super) retry: &'a str,
    pub(super) queue: &'a str,
    pub(super) status: i16,
    pub(super) created: &'a str,
    pub(super) updated: &'a str,
    pub(super) desired: i64,
    pub(super) applied: Option<i64>,
    pub(super) state: &'a str,
    pub(super) error: Option<&'a str>,
    pub(super) configuration_updated: &'a str,
}
impl<'a> Seed<'a> {
    pub(super) fn new(id: i32, name: &'a str) -> Self {
        Self {
            id,
            plugin_id: 1,
            name,
            description: Some("fixture description 界"),
            config: "{}",
            retry: "{}",
            queue: VALID_QUEUE_JSON,
            status: 1,
            created: "2026-10-31 01:02:03",
            updated: "2026-10-31 02:03:04",
            desired: 1,
            applied: Some(1),
            state: "disabled",
            error: None,
            configuration_updated: "2026-10-31 02:03:04",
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
        for (id, kind) in [(1_i32, "thingsboard"), (2, "opcua-server")] {
            sqlx::query("INSERT INTO plugin(id,name,plugin_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(?,?,?,0,'1.0.0',?,?,2,1,1,?,?,'{}')").bind(id).bind(format!("fixture-plugin-{id}")).bind(kind).bind(SDK_BOOT_CONTRACT).bind(SDK_VERSION).bind(format!("/fixture/plugin-{id}")).bind("a".repeat(64)).execute(db.get_sqlite_connection_pool()).await?;
        }
        Ok(Self { db, rows, native })
    }
    pub(super) async fn seed(&self, row: Seed<'_>) -> TestResult {
        let result=sqlx::query("INSERT INTO main.app(id,plugin_id,name,description,config,retry_policy,queue_policy,status,created_at,updated_at,desired_revision,applied_revision,configuration_state,activation_error,configuration_updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)").bind(row.id).bind(row.plugin_id).bind(row.name).bind(row.description).bind(row.config).bind(row.retry).bind(row.queue).bind(row.status).bind(row.created).bind(row.updated).bind(row.desired).bind(row.applied).bind(row.state).bind(row.error).bind(row.configuration_updated).execute(self.db.get_sqlite_connection_pool()).await?;
        assert_eq!(result.rows_affected(), 1);
        Ok(())
    }
    /// Trusted projections shadow only this fixture connection; main constraints are intact.
    pub(super) async fn project(&self, overrides: &[(&str, &str)]) -> TestResult {
        let fields = [
            "id",
            "plugin_id",
            "name",
            "description",
            "config",
            "retry_policy",
            "queue_policy",
            "status",
            "created_at",
            "updated_at",
            "desired_revision",
            "applied_revision",
            "configuration_state",
            "activation_error",
            "configuration_updated_at",
        ]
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
        sqlx::query("DROP VIEW IF EXISTS temp.app")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW app AS SELECT {fields} FROM main.app"
        )))
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        Ok(())
    }
    /// Quote only for SQL; raw policy JSON bytes are never parsed or normalized here.
    pub(super) async fn policies(&self, retry: &str, queue: &str) -> TestResult {
        let retry = format!("'{}'", retry.replace('\'', "''"));
        let queue = format!("'{}'", queue.replace('\'', "''"));
        self.project(&[("retry_policy", &retry), ("queue_policy", &queue)])
            .await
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
