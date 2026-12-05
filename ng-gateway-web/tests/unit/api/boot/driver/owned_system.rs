//! Real boot SQLite and original Web/native ownership for DriverInfo receiving tests.

use crate::ingress::owner::{Origin, Owner};
use actix_web::rt::{System, SystemRunner};
use ng_gateway_domain::{
    ports::driver_read::{DriverRead, DriverReadError, DriverRows},
    web::input::RequestInput,
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::{
    admission::{native::NativeJoinScope, ByteBudget, ByteLease},
    allocation::Shared,
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
};
use ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT;
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{
    sqlx::{self, ConnectOptions},
    DatabaseConnection,
};
use std::{
    error::Error as StdError,
    future::Future,
    io::{Error as IoError, Result as StdResult},
    time::Instant,
};
use tokio::runtime::{Builder, Runtime};

pub(super) type TestResult<T = ()> = Result<T, Box<dyn StdError>>;

tokio::task_local! {
    static TEST_EXECUTION: RuntimeContext;
}

pub(super) struct OwnedSystem {
    runtime: SystemRunner,
    execution: RuntimeContext,
}

impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original =
            ByteBudget::try_new(64 * 1024 * 1024).expect("driver fixture original runtime domain");
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original)
                .expect("driver fixture owned runtime")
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
    let arrival = Owner::arrive(owner, Instant::now())?;
    let business = Origin::business(&arrival)?;
    let original = business.allocation_budget().clone();
    RequestInput::new(business, || Ok(((), ByteLease::new(original))))
}

pub(super) struct Seed<'a> {
    pub(super) id: i32,
    pub(super) name: &'a str,
    pub(super) driver_type: &'a str,
    pub(super) source: i16,
    pub(super) version: &'a str,
    pub(super) sdk_version: &'a str,
    pub(super) os_type: i16,
    pub(super) os_arch: i16,
    pub(super) metadata: &'a str,
}

impl<'a> Seed<'a> {
    pub(super) fn new(id: i32, name: &'a str) -> Self {
        Self {
            id,
            name,
            driver_type: "fixture",
            source: 0,
            version: "1.0.0",
            sdk_version: "0.0.1",
            os_type: 2,
            os_arch: 1,
            metadata: "{}",
        }
    }
}

pub(super) struct Fixture {
    pub(super) db: DatabaseConnection,
    pub(super) seed_db: DatabaseConnection,
    pub(super) rows: ByteBudget,
    native: NativeJoinScope,
    repository: SqliteRepository,
    _installed: InstalledSqlite,
}

impl Fixture {
    pub(super) async fn new() -> TestResult<Self> {
        let native = TEST_EXECUTION.with(|execution| {
            NativeJoinScope::new(execution.handle(), execution.allocation_budget(), 2)
        })?;
        let rows = ByteBudget::try_new(16 * 1024 * 1024)?;
        let installed = InstalledSqlite::new().await?;
        let (repository, db) = InstalledSqlite::open_at_with_reader_pool(installed.path()).await?;
        let seed_db =
            InstalledSqlite::fixture_connection(&InstalledSqlite::config(installed.path())?)
                .await?;
        let pool = db.get_sqlite_connection_pool();
        let options = pool
            .connect_options()
            .as_ref()
            .clone()
            .admitted_on(&native)
            .row_data_budget(&rows)
            .max_value_bytes(8 * 1024 * 1024)
            .max_result_rows(2048)
            .max_result_bytes(8 * 1024 * 1024)
            .foreign_keys(true)
            .disable_statement_logging();
        let initial = pool.acquire().await?;
        pool.set_connect_options(options);
        initial.close().await?;
        // Make the replacement connection ready before the test exhausts its retained-row budget.
        drop(pool.acquire().await?);
        Ok(Self {
            seed_db,
            db,
            rows,
            native,
            repository,
            _installed: installed,
        })
    }

    pub(super) async fn read_rows<T>(
        &self,
        reading: DriverRead,
        input: &RequestInput<()>,
        mut inspect: impl FnMut(&dyn DriverRows) -> T,
    ) -> Result<Option<T>, DriverReadError> {
        let mut observed = None;
        let present = self
            .repository
            .driver_reader()
            .read(reading, input, &mut |rows| {
                assert!(
                    observed.is_none(),
                    "the installed driver selected more than one snapshot"
                );
                observed = Some(inspect(rows));
            })
            .await?;
        assert_eq!(present, observed.is_some());
        Ok(observed)
    }

    pub(super) async fn seed(&self, row: Seed<'_>) -> TestResult {
        let result = sqlx::query(
            "INSERT INTO main.driver(id,name,description,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(row.id)
        .bind(row.name)
        .bind("fixture description 界")
        .bind(row.driver_type)
        .bind(row.source)
        .bind(row.version)
        .bind(SDK_BOOT_CONTRACT)
        .bind(row.sdk_version)
        .bind(row.os_type)
        .bind(row.os_arch)
        .bind(12345_i64)
        .bind(format!("/fixture/driver-{}", row.id))
        .bind("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        .bind(row.metadata)
        .bind("2026-10-31T01:02:03Z")
        .bind("2026-10-31T02:03:04Z")
        .execute(self.seed_db.get_sqlite_connection_pool())
        .await?;
        assert_eq!(result.rows_affected(), 1);
        Ok(())
    }

    /// Only trusted test SELECT expressions are interpolated. A TEMP view shadows
    /// main.driver on the sole connection. No boot constraints or physical rows
    /// are changed to introduce NULL, malformed JSON, or invalid timestamps.
    pub(super) async fn project(&self, name: &str, metadata: &str, created_at: &str) -> TestResult {
        self.clear_projection().await?;
        let query = format!(
            "CREATE TEMP VIEW driver AS SELECT id,{name} AS name,description,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,{metadata} AS metadata,{created_at} AS created_at,updated_at FROM main.driver"
        );
        sqlx::query(sqlx::AssertSqlSafe(query))
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        Ok(())
    }

    pub(super) async fn project_optional_nulls(&self) -> TestResult {
        self.clear_projection().await?;
        sqlx::query(
            "CREATE TEMP VIEW driver AS SELECT id,name,NULL AS description,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata,NULL AS created_at,NULL AS updated_at FROM main.driver",
        )
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        Ok(())
    }

    pub(super) async fn clear_projection(&self) -> TestResult {
        sqlx::query("DROP VIEW IF EXISTS temp.driver")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        Ok(())
    }

    pub(super) async fn close(self) -> TestResult {
        self.seed_db.clone().close().await?;
        let Self {
            _installed,
            db,
            rows,
            native,
            repository,
            ..
        } = self;
        drop(db);
        let database_result = repository.close().await;
        let native_result = native.shutdown().await;
        database_result?;
        native_result?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
