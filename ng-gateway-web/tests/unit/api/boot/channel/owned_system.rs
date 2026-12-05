//! Shared fixture for a child test module of `api::boot::channel`.
//!
//! Uses the existing Actix runtime hook, full boot SQLite schema and native join
//! ownership. It does not construct a Gateway or bypass global authentication.
//! Tests of the receiving helper do not qualify production route authorization.

use super::super::receiver;
use crate::{
    api::boot::channel::receiver::{ReadFailure, StoredChannels},
    ingress::{
        input_error,
        owner::{Origin, Owner},
    },
    response::{error::WebError, WebResult},
};
use actix_web::rt::{System, SystemRunner};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    domain::{
        channel::{ChannelInfo, ChannelPageQuery},
        common::{SortOrder, SortParams},
        engineering::{AssetSource, XmlEncoding},
    },
    error::{storage::StorageError, NGError, NGResult},
    ports::{
        channel_read::{ChannelRead, ChannelReadReceiver, ChannelRows},
        topology::TopologyReader,
    },
    settings::RuntimeSettings,
    web::input::{InputRetention, RequestInput},
};
use ng_gateway_models::query::PageWindow;
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{Buffer, Shared},
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
};
use ng_gateway_sdk::{
    engineering::AssetDigest,
    sdk::{SDK_BOOT_CONTRACT, SDK_VERSION},
};
use ng_gateway_test_support::{sqlite::InstalledSqlite, sqlite_rows::ConfigurationRow};
use sea_orm::{sqlx, ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use std::{
    error::Error as StdError,
    future::Future,
    io::{Error as IoError, Result as StdResult},
    sync::Arc,
    time::Instant,
};
use tokio::runtime::{Builder, Runtime};

pub(super) type TestResult<T = ()> = Result<T, Box<dyn StdError>>;

tokio::task_local! {
    static TEST_EXECUTION: RuntimeContext;
}

/// Use with `#[actix_web::rt::test(system = "fixture::OwnedSystem")]`.
pub(super) struct OwnedSystem {
    runtime: SystemRunner,
    execution: RuntimeContext,
}

impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original =
            ByteBudget::try_new(64 * 1024 * 1024).expect("channel fixture process domain");
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original)
                .expect("channel fixture runtime owner")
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

/// A real arrival creates the original receiving receipt before any page copy.
pub(super) fn receiving(owner: &Shared<Owner>) -> StdResult<RequestInput<()>> {
    let arrival = Owner::arrive(owner, Instant::now())?;
    let business = Origin::business(&arrival)?;
    let original = business.allocation_budget().clone();
    RequestInput::new(business, || Ok(((), ByteLease::new(original))))
}

/// Full boot initialization and a single actual native SQLite worker.
pub(super) struct Fixture {
    pub(super) db: DatabaseConnection,
    pub(super) seed_db: DatabaseConnection,
    pub(super) rows: ByteBudget,
    repository: SqliteRepository,
    _installed: InstalledSqlite,
}

impl Fixture {
    pub(super) async fn new() -> TestResult<Self> {
        // Keep the installed pool, its original worker and the independent row meter.
        let rows = ByteBudget::try_new(16 * 1024 * 1024)?;
        let installed = InstalledSqlite::new().await?;
        let config = InstalledSqlite::config(installed.path())?;
        let seed_db = InstalledSqlite::fixture_connection(&config).await?;
        let budget = ByteBudget::try_new(RuntimeSettings::default().storage_bytes)?;
        let (repository, db) =
            InstalledSqlite::open_with_reader_pool(&config, budget, [0x41; 32].into()).await?;
        let pool = db.get_sqlite_connection_pool();
        let initial = pool.acquire().await?;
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
        sqlx::query(
            "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) \
             VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
        )
        .bind(SDK_BOOT_CONTRACT)
        .bind(SDK_VERSION)
        .bind("a".repeat(64))
        .execute(seed_db.get_sqlite_connection_pool())
        .await?;
        Ok(Self {
            db,
            seed_db,
            rows,
            repository,
            _installed: installed,
        })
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
        .execute(self.seed_db.get_sqlite_connection_pool())
        .await?;
        if result.rows_affected() != 1 {
            return Err(IoError::other("channel fixture did not insert one row").into());
        }
        ConfigurationRow::seed(&self.seed_db, id).await?;
        Ok(())
    }

    /// Arrange an immutable supporting source on this fixture's already installed pool.
    pub(super) async fn seed_reference(&self, digest: AssetDigest) -> TestResult {
        let source = AssetSource::Scl {
            profile: "2007B4".into(),
            encoding: XmlEncoding::Utf8,
        };
        source.validate()?;
        let result = sqlx::query(
            "INSERT INTO engineering_asset(digest,size_bytes,source_json,imported_by,created_at) VALUES(?,1,?,'user:1',?)",
        )
        .bind(digest.to_string())
        .bind(serde_json::to_string(&source)?)
        .bind(Utc::now())
        .execute(self.seed_db.get_sqlite_connection_pool())
        .await?;
        if result.rows_affected() != 1 {
            return Err(IoError::other("source fixture did not insert one row").into());
        }
        Ok(())
    }

    /// Independently decode the current publication timestamp on the same fixture pool.
    pub(super) async fn publication_timestamp(&self, channel_id: i32) -> NGResult<DateTime<Utc>> {
        let row = self.db.query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT p.created_at FROM engineering_publication p JOIN channel_configuration c ON p.channel_id=c.channel_id AND p.desired_revision=c.desired_revision WHERE p.channel_id=?",
            [channel_id.into()],
        )).await.map_err(StorageError::database)?.ok_or_else(|| NGError::Error("current publication timestamp fixture missing".into()))?;
        row.try_get("", "created_at")
            .map_err(StorageError::database)
            .map_err(Into::into)
    }

    pub(super) fn reader(&self) -> Arc<dyn TopologyReader> {
        self.repository.topology_reader()
    }

    pub(super) async fn load(
        &self,
        selection: ChannelRead,
        input: RequestInput<()>,
    ) -> Result<StoredChannels, ReadFailure> {
        let retention = input.into_parts().retention;
        receiver::load(self.reader().as_ref(), selection, &retention).await
    }

    pub(super) async fn receive_under_pressure(
        &self,
        selection: ChannelRead,
        input: RequestInput<()>,
        occupy: impl FnMut() -> StdResult<Buffer<u8>>,
    ) -> TestResult<WebError> {
        let retention = input.into_parts().retention;
        let mut receiver = PressuredReceiver {
            retention: &retention,
            occupy,
            result: None,
        };
        assert!(
            self.reader()
                .read_channels(selection, &retention, &mut receiver)
                .await?
        );
        match receiver
            .result
            .ok_or("store never delivered selected rows")?
        {
            Err(error) => Ok(error),
            Ok(_) => Err("receiving ignored original allocation pressure".into()),
        }
    }

    pub(super) async fn close(self) -> TestResult {
        self.repository.close().await?;
        assert_eq!(self.rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}

struct PressuredReceiver<'a, Occupy> {
    retention: &'a InputRetention,
    occupy: Occupy,
    result: Option<WebResult<RequestInput<Vec<ChannelInfo>>>>,
}

#[async_trait(?Send)]
impl<Occupy: FnMut() -> StdResult<Buffer<u8>>> ChannelReadReceiver
    for PressuredReceiver<'_, Occupy>
{
    async fn receive(&mut self, rows: &mut dyn ChannelRows) {
        self.result = Some(match (self.occupy)() {
            Ok(_pressure) => receiver::records(rows, self.retention.clone().wrap(())).await,
            Err(error) => Err(input_error(error)),
        });
    }
}

pub(super) fn params(
    page: u32,
    page_size: u32,
    name: Option<&str>,
    status: Option<i32>,
    sort_by: Option<&str>,
    sort_order: Option<SortOrder>,
) -> ChannelPageQuery {
    ChannelPageQuery {
        window: PageWindow::new(i128::from(page), i128::from(page_size))
            .expect("channel page fixture uses a valid window"),
        name: name.map(str::to_owned),
        status,
        sort: SortParams {
            sort_by: sort_by.map(str::to_owned),
            sort_order,
        },
    }
}
