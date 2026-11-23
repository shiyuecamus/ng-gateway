//! Real boot SQLite, native row leases, and the actual original Web owner.
use crate::ingress::owner::{Origin, Owner};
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

pub(super) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
tokio::task_local! { static TEST_EXECUTION: RuntimeContext; }
pub(super) struct OwnedSystem {
    runtime: actix_web::rt::SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original =
            ByteBudget::try_new(64 * 1024 * 1024).expect("point fixture original domain");
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original,
        )
        .expect("point fixture owned runtime")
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
        sqlx::query("INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')").bind(SDK_BOOT_CONTRACT).bind(SDK_VERSION).bind("a".repeat(64)).execute(db.get_sqlite_connection_pool()).await?;
        sqlx::query("INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'fixture-channel','{}','{}')").execute(db.get_sqlite_connection_pool()).await?;
        ChannelConfigurationRepository::insert_initial(&db, 1).await?;
        for id in [1_i32, 2] {
            sqlx::query("INSERT INTO device(id,channel_id,device_name,device_type,status,driver_config) VALUES(?,1,?,'fixture',0,'{}')").bind(id).bind(format!("fixture-device-{id}")).execute(db.get_sqlite_connection_pool()).await?;
        }
        Ok(Self { db, rows, native })
    }
    pub(super) async fn seed(&self, row: Seed<'_>) -> TestResult {
        let result=sqlx::query("INSERT INTO main.point(id,device_id,name,key,type,data_type,access_mode,unit,min_value,max_value,transform_data_type,transform_scale,transform_offset,transform_negate,driver_config) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
            .bind(row.id).bind(row.device_id).bind(row.name).bind(row.key).bind(row.kind).bind(row.data_type).bind(row.access).bind(row.unit).bind(row.min).bind(row.max).bind(row.transform_type).bind(row.scale).bind(row.offset).bind(row.negate).bind(row.config)
            .execute(self.db.get_sqlite_connection_pool()).await?;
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
