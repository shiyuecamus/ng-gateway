//! Real boot SQLite, independent native bookkeeping, and original Web input ownership.
use crate::ingress::owner::{Origin, Owner};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_runtime::{
    admission::{native::NativeJoinScope, ByteBudget, ByteLease},
    allocation::Shared,
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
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
tokio::task_local! {static TEST_EXECUTION:RuntimeContext;}
pub(super) struct OwnedSystem {
    runtime: actix_web::rt::SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original = ByteBudget::try_new(64 * 1024 * 1024).expect("menu test original domain");
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original,
        )
        .expect("menu test runtime")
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
pub(super) fn receiving(owner: &Shared<Owner>) -> io::Result<RequestInput<()>> {
    let origin = Owner::arrive(owner, Instant::now())?;
    let business = Origin::business(&origin)?;
    let budget = business.allocation_budget().clone();
    RequestInput::new(business, || Ok(((), ByteLease::new(budget))))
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
            .max_result_rows(4096)
            .max_result_bytes(8 * 1024 * 1024)
            .foreign_keys(true)
            .disable_statement_logging();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        let db = SqlxSqliteConnector::from_sqlx_sqlite_pool(pool);
        ng_gateway_storage::boot::initialize(&db).await?;
        Ok(Self { db, rows, native })
    }
    pub(super) async fn seed_menu(&self, row: MenuSeed<'_>) -> TestResult {
        sqlx::query("INSERT INTO main.menu(id,parent_id,name,type,path,component,sort,title,icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu,status) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)").bind(row.id).bind(row.parent).bind(row.name).bind(row.kind).bind(row.path).bind(row.component).bind(row.sort).bind(row.title).bind(row.icon).bind(row.affix).bind(row.keep).bind(row.hidden).bind(row.hide_children).bind(row.status).execute(self.db.get_sqlite_connection_pool()).await?;
        Ok(())
    }
    pub(super) async fn seed_role(&self, row: RoleSeed<'_>) -> TestResult {
        sqlx::query("INSERT INTO main.role(id,name,code,sort,type,status,additional_info,created_at,updated_at) VALUES(?,?,?,7,?,?,?,?,?)").bind(row.id).bind(row.name).bind(row.code).bind(row.kind).bind(row.status).bind(row.additional).bind(row.created).bind("2026-10-31 02:03:04").execute(self.db.get_sqlite_connection_pool()).await?;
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
        .execute(self.db.get_sqlite_connection_pool())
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
        let Self { db, rows, native } = self;
        let database = db.close().await;
        let joined = native.shutdown().await;
        database?;
        joined?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
