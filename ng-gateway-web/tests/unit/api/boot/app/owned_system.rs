//! Boot SQLite and original Web ownership without a running Gateway/provider.
use crate::ingress::{
    owner::{Origin, Owner},
    RequestArrival,
};
use actix_web::rt::{System, SystemRunner};
use ng_gateway_domain::{
    ports::{
        app::AppReferenceReader,
        app_read::{AppRead, AppReadError, AppReader, AppRows},
        plugin_read::PluginReader,
    },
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
pub(super) const VALID_QUEUE_JSON: &str = r#"{"latestCapacity":10000,"latestMaxBytes":33554432,"deliveryMaxInFlight":16,"deliveryMaxPayloadBytes":262144,"deliveryTimeoutMs":30000,"deliveryRetryMs":1000}"#;
tokio::task_local! {static TEST_EXECUTION:RuntimeContext;}
pub(super) struct OwnedSystem {
    runtime: SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original = ByteBudget::try_new(64 * 1024 * 1024).expect("app fixture original domain");
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original)
                .expect("app fixture owned runtime")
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
        Owner::new(execution.clone(), process.into(), 16, 2)
    })
}
pub(super) fn arrival(owner: &Shared<Owner>) -> StdResult<RequestArrival> {
    let received_at = Instant::now();
    let origin = Owner::arrive(owner, received_at)?;
    let business = Origin::business(&origin)?;
    Ok(RequestArrival {
        received_at,
        origin,
        business,
    })
}
pub(super) fn receiving(owner: &Shared<Owner>) -> StdResult<RequestInput<()>> {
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
        let path = directory.path().join("applications.db");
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
        let (repository, db) =
            InstalledSqlite::open_with_reader_pool(&config, native_budget, [0x41; 32].into())
                .await?;
        let seed_db = InstalledSqlite::fixture_connection(&config).await?;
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
        for (id, kind) in [(1_i32, "thingsboard"), (2, "opcua-server")] {
            sqlx::query("INSERT INTO plugin(id,name,plugin_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(?,?,?,0,'1.0.0',?,?,2,1,1,?,?,'{}')").bind(id).bind(format!("fixture-plugin-{id}")).bind(kind).bind(SDK_BOOT_CONTRACT).bind(SDK_VERSION).bind(format!("/fixture/plugin-{id}")).bind("a".repeat(64)).execute(seed_db.get_sqlite_connection_pool()).await?;
        }
        Ok(Self {
            seed_db,
            db,
            rows,
            repository,
            _directory: directory,
        })
    }
    pub(super) fn reader(&self) -> Arc<dyn AppReader> {
        self.repository.app_reader()
    }

    /// Read the plugin catalogue through the same installed fixture.
    pub(super) fn plugin_reader(&self) -> Arc<dyn PluginReader> {
        self.repository.plugin_reader()
    }

    /// Read plugin usage from the same fixture installation as the snapshot.
    pub(super) fn references(&self) -> Arc<dyn AppReferenceReader> {
        self.repository.app_reference_reader()
    }

    /// Run assertions or decode while the installed reader still owns the native rows.
    pub(super) async fn read_rows<T>(
        &self,
        selection: AppRead,
        input: &RequestInput<()>,
        mut inspect: impl FnMut(&dyn AppRows) -> T,
    ) -> Result<Option<T>, AppReadError> {
        let mut result = None;
        let found = self
            .reader()
            .read(selection, input, &mut |rows| {
                assert!(
                    result.is_none(),
                    "the installed reader visited the snapshot twice"
                );
                result = Some(inspect(rows));
            })
            .await?;
        assert_eq!(found, result.is_some());
        Ok(result)
    }
    pub(super) async fn seed(&self, row: Seed<'_>) -> TestResult {
        let result=sqlx::query("INSERT INTO main.app(id,plugin_id,name,description,config,retry_policy,queue_policy,status,created_at,updated_at,desired_revision,applied_revision,configuration_state,activation_error,configuration_updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)").bind(row.id).bind(row.plugin_id).bind(row.name).bind(row.description).bind(row.config).bind(row.retry).bind(row.queue).bind(row.status).bind(row.created).bind(row.updated).bind(row.desired).bind(row.applied).bind(row.state).bind(row.error).bind(row.configuration_updated).execute(self.seed_db.get_sqlite_connection_pool()).await?;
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
        self.seed_db.clone().close().await?;
        let Self {
            db,
            rows,
            repository,
            _directory,
            ..
        } = self;
        drop(db);
        repository.close().await?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
