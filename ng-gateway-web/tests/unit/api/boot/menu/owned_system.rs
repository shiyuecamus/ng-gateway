//! Real boot SQLite, independent native bookkeeping, and original Web input ownership.
use crate::ingress::owner::{Origin, Owner};
use actix_web::rt::{System, SystemRunner};
use ng_gateway_domain::{ports::menu::MenuReader, settings::Sqlite, web::input::RequestInput};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{sqlx, DatabaseConnection};
use std::{
    error::Error as StdError,
    future::Future,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem::size_of,
    sync::Arc,
    time::Instant,
};
use tempfile::TempDir;
use tokio::runtime::{Builder, Runtime};
pub(super) type TestResult<T = ()> = Result<T, Box<dyn StdError>>;
tokio::task_local! {static TEST_EXECUTION:RuntimeContext;}
pub(super) struct OwnedSystem {
    runtime: SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original = ByteBudget::try_new(64 * 1024 * 1024).expect("menu test original domain");
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original)
                .expect("menu test runtime")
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
pub(super) fn receiving(owner: &Shared<Owner>) -> StdResult<RequestInput<()>> {
    let origin = Owner::arrive(owner, Instant::now())?;
    let business = Origin::business(&origin)?;
    let budget = business.allocation_budget().clone();
    RequestInput::new(business, || Ok(((), ByteLease::new(budget))))
}
/// Materialize the real ID input only after reserving its exact Vec capacity.
pub(super) fn role_ids(owner: &Shared<Owner>, ids: &[i32]) -> StdResult<RequestInput<Vec<i32>>> {
    let receiving = receiving(owner)?;
    let original = receiving.origin().allocation_budget().clone();
    receiving.derive(|| {
        let bytes = ids
            .len()
            .checked_mul(size_of::<i32>())
            .ok_or(StdErrorKind::OutOfMemory)?;
        let credit = original.reserve(bytes).ok_or(StdErrorKind::OutOfMemory)?;
        let mut values = Vec::new();
        values
            .try_reserve_exact(ids.len())
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if values.capacity() != ids.len() {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        values.extend_from_slice(ids);
        Ok((values, credit))
    })
}

pub(super) struct RoleSeed<'a> {
    pub(super) id: i32,
    pub(super) name: &'a str,
    pub(super) code: &'a str,
    pub(super) status: i16,
    pub(super) kind: i16,
    pub(super) additional: &'a str,
    pub(super) created: &'a str,
}
impl<'a> RoleSeed<'a> {
    pub(super) fn new(id: i32, name: &'a str) -> Self {
        Self {
            id,
            name,
            code: name,
            status: 0,
            kind: 1,
            additional: "{}",
            created: "2026-10-31 01:02:03",
        }
    }
}
pub(super) struct MenuSeed<'a> {
    pub(super) id: i32,
    pub(super) parent: i32,
    pub(super) name: &'a str,
    pub(super) kind: i16,
    pub(super) path: &'a str,
    pub(super) component: &'a str,
    pub(super) sort: i32,
    pub(super) title: &'a str,
    pub(super) icon: &'a str,
    pub(super) affix: bool,
    pub(super) keep: bool,
    pub(super) hidden: bool,
    pub(super) hide_children: bool,
    pub(super) status: i16,
}
impl<'a> MenuSeed<'a> {
    pub(super) fn new(id: i32, parent: i32, name: &'a str) -> Self {
        Self {
            id,
            parent,
            name,
            kind: 1,
            path: "/fixture/path",
            component: "Fixture",
            sort: 0,
            title: "fixture-title",
            icon: "fixture-icon",
            affix: false,
            keep: false,
            hidden: false,
            hide_children: false,
            status: 0,
        }
    }
}
pub(super) struct Fixture {
    pub(super) db: DatabaseConnection,
    pub(super) seed_db: DatabaseConnection,
    pub(super) rows: ByteBudget,
    pub(super) reader: Arc<dyn MenuReader>,
    repository: SqliteRepository,
    _directory: TempDir,
}
impl Fixture {
    pub(super) async fn new() -> TestResult<Self> {
        let native_budget = ByteBudget::try_new(64 * 1024 * 1024)?;
        let rows = ByteBudget::try_new(16 * 1024 * 1024)?;
        let directory = TempDir::new()?;
        let path = directory.path().join("gateway.db");
        let config = Sqlite {
            path: path
                .to_str()
                .ok_or_else(|| {
                    IoError::new(
                        StdErrorKind::InvalidInput,
                        "temporary SQLite path must be UTF-8",
                    )
                })?
                .into(),
            max_read_connections: 1,
            max_value_bytes: 8 * 1024 * 1024,
            max_result_rows: 4096,
            max_result_bytes: 8 * 1024 * 1024,
            result_storage_bytes: rows.limit(),
            ..Sqlite::default()
        };
        let (repository, db) =
            InstalledSqlite::open_with_reader_pool(&config, native_budget, [0x41; 32].into())
                .await?;
        let seed_db = InstalledSqlite::fixture_connection(&config).await?;
        let reader = repository.menu_reader();
        let pool = db.get_sqlite_connection_pool();
        let initial = pool.acquire().await?;
        // Meter the installed pool's next physical connection in the test's row domain.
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
        Ok(Self {
            seed_db,
            db,
            rows,
            reader,
            repository,
            _directory: directory,
        })
    }
    pub(super) async fn seed_menu(&self, row: MenuSeed<'_>) -> TestResult {
        sqlx::query("INSERT INTO main.menu(id,parent_id,name,type,path,component,sort,title,icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu,status) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)").bind(row.id).bind(row.parent).bind(row.name).bind(row.kind).bind(row.path).bind(row.component).bind(row.sort).bind(row.title).bind(row.icon).bind(row.affix).bind(row.keep).bind(row.hidden).bind(row.hide_children).bind(row.status).execute(self.seed_db.get_sqlite_connection_pool()).await?;
        Ok(())
    }
    pub(super) async fn seed_role(&self, row: RoleSeed<'_>) -> TestResult {
        sqlx::query("INSERT INTO main.role(id,name,code,sort,type,status,additional_info,created_at,updated_at) VALUES(?,?,?,7,?,?,?,?,?)").bind(row.id).bind(row.name).bind(row.code).bind(row.kind).bind(row.status).bind(row.additional).bind(row.created).bind("2026-10-31 02:03:04").execute(self.seed_db.get_sqlite_connection_pool()).await?;
        Ok(())
    }
    pub(super) async fn relation(
        &self,
        from: i32,
        from_type: &str,
        to: i32,
        to_type: &str,
        kind: &str,
    ) -> TestResult {
        sqlx::query(
            "INSERT INTO main.relation(from_id,from_type,to_id,to_type,type) VALUES(?,?,?,?,?)",
        )
        .bind(from)
        .bind(from_type)
        .bind(to)
        .bind(to_type)
        .bind(kind)
        .execute(self.seed_db.get_sqlite_connection_pool())
        .await?;
        Ok(())
    }
    /// Only trusted test SELECT expressions are used; main.menu and all boot constraints stay intact.
    pub(super) async fn projection(&self, select: &str) -> TestResult {
        sqlx::query("DROP VIEW IF EXISTS temp.menu")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW menu AS {select}"
        )))
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        Ok(())
    }
    pub(super) async fn own_rows(&self) -> TestResult {
        self.projection("SELECT * FROM main.menu WHERE id>=1000")
            .await
    }
    pub(super) async fn close(self) -> TestResult {
        self.seed_db.clone().close().await?;
        let Self {
            _directory,
            rows,
            repository,
            ..
        } = self;
        repository.close().await?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
