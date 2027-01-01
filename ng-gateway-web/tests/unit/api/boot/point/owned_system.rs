//! Real boot SQLite, native row leases, and the actual original Web owner.
use crate::ingress::owner::{Origin, Owner};
use actix_web::rt::{System, SystemRunner};
use ng_gateway_domain::{
    ports::topology::TopologyReader, settings::RuntimeSettings, web::input::RequestInput,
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

pub(super) type TestResult<T = ()> = Result<T, Box<dyn StdError>>;
tokio::task_local! { static TEST_EXECUTION: RuntimeContext; }
pub(super) struct OwnedSystem {
    runtime: SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original =
            ByteBudget::try_new(64 * 1024 * 1024).expect("point fixture original domain");
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original)
                .expect("point fixture owned runtime")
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
    pub(super) device_id: i32,
    pub(super) name: &'a str,
    pub(super) key: &'a str,
    pub(super) kind: i16,
    pub(super) data_type: i16,
    pub(super) access: i16,
    pub(super) unit: Option<&'a str>,
    pub(super) min: Option<f64>,
    pub(super) max: Option<f64>,
    pub(super) transform_type: Option<i16>,
    pub(super) scale: Option<f64>,
    pub(super) offset: Option<f64>,
    pub(super) negate: bool,
    pub(super) config: &'a str,
}
impl<'a> Seed<'a> {
    pub(super) fn new(id: i32, name: &'a str) -> Self {
        Self {
            id,
            device_id: 1,
            name,
            key: name,
            kind: 1,
            data_type: 5,
            access: 0,
            unit: None,
            min: None,
            max: None,
            transform_type: None,
            scale: None,
            offset: None,
            negate: false,
            config: "{}",
        }
    }
}
pub(super) struct Fixture {
    pub(super) db: DatabaseConnection,
    pub(super) seed_db: DatabaseConnection,
    pub(super) rows: ByteBudget,
    repository: SqliteRepository,
    _installed: InstalledSqlite,
}
impl Fixture {
    pub(super) async fn new() -> TestResult<Self> {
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
            repository,
            _installed: installed,
        })
    }
    pub(super) async fn seed(&self, row: Seed<'_>) -> TestResult {
        let result=sqlx::query("INSERT INTO main.point(id,device_id,name,key,type,data_type,access_mode,unit,min_value,max_value,transform_data_type,transform_scale,transform_offset,transform_negate,driver_config) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
            .bind(row.id).bind(row.device_id).bind(row.name).bind(row.key).bind(row.kind).bind(row.data_type).bind(row.access).bind(row.unit).bind(row.min.map(|v|format!("f:{:016x}",v.to_bits()))).bind(row.max.map(|v|format!("f:{:016x}",v.to_bits()))).bind(row.transform_type).bind(row.scale).bind(row.offset).bind(row.negate).bind(row.config)
            .execute(self.seed_db.get_sqlite_connection_pool()).await?;
        assert_eq!(result.rows_affected(), 1);
        Ok(())
    }
    /// Trusted SELECT projections leave every main table and boot constraint intact.
    pub(super) async fn project(&self, overrides: &[(&str, &str)]) -> TestResult {
        const COLUMNS: [&str; 15] = [
            "id",
            "device_id",
            "name",
            "key",
            "type",
            "data_type",
            "access_mode",
            "unit",
            "min_value",
            "max_value",
            "transform_data_type",
            "transform_scale",
            "transform_offset",
            "transform_negate",
            "driver_config",
        ];
        let fields = COLUMNS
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
        sqlx::query("DROP VIEW IF EXISTS temp.point")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW point AS SELECT {fields} FROM main.point"
        )))
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        Ok(())
    }
    pub(super) fn reader(&self) -> Arc<dyn TopologyReader> {
        self.repository.topology_reader()
    }

    pub(super) async fn close(self) -> TestResult {
        self.repository.close().await?;
        assert_eq!(self.rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
