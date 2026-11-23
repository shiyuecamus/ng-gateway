//! Real isolated boot SQLite and Web ownership for UserInfo/RoleInfo tests.
//! All seeded identities exist only in this in-memory database; no authentication is exercised.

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
tokio::task_local! { static TEST_EXECUTION: RuntimeContext; }

pub(super) struct OwnedSystem {
    runtime: actix_web::rt::SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original = ByteBudget::try_new(64 * 1024 * 1024).expect("user/role test domain");
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original,
        )
        .expect("user/role test runtime")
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
    let original = business.allocation_budget().clone();
    RequestInput::new(business, || Ok(((), ByteLease::new(original))))
}

pub(super) struct UserSeed<'a> {
    pub(super) id: i32,
    pub(super) username: &'a str,
    pub(super) email: &'a str,
    pub(super) status: i16,
    pub(super) additional: &'a str,
    pub(super) created: &'a str,
}
impl<'a> UserSeed<'a> {
    pub(super) fn new(id: i32, username: &'a str) -> Self {
        Self {
            id,
            username,
            email: "fixture@example.invalid",
            status: 0,
            additional: "{}",
            created: "2026-10-31 01:02:03.123456789",
        }
    }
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
            created: "2026-10-31 01:02:03.123456789",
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
        // Native-worker bookkeeping has its own real domain so tests can observe
        // HTTP input retirement without unrelated worker growth masking it.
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
    pub(super) async fn seed_user(&self, row: UserSeed<'_>) -> TestResult {
        sqlx::query("INSERT INTO main.user(id,username,password,nickname,avatar,phone,email,status,additional_info,created_at,updated_at) VALUES(?,?,'not-an-authentication-fixture',?,'/fixture/avatar','fixture-phone',?,?,?,?,?)")
            .bind(row.id).bind(row.username).bind(format!("nickname-{}-界",row.id)).bind(row.email).bind(row.status)
            .bind(row.additional).bind(row.created).bind("2026-10-31 02:03:04")
            .execute(self.db.get_sqlite_connection_pool()).await?;
        Ok(())
    }
    pub(super) async fn seed_role(&self, row: RoleSeed<'_>) -> TestResult {
        sqlx::query("INSERT INTO main.role(id,name,code,sort,type,status,additional_info,created_at,updated_at) VALUES(?,?,?,7,?,?,?,?,?)")
            .bind(row.id).bind(row.name).bind(row.code).bind(row.kind).bind(row.status).bind(row.additional)
            .bind(row.created).bind("2026-10-31 02:03:04")
            .execute(self.db.get_sqlite_connection_pool()).await?;
        Ok(())
    }
    pub(super) async fn relation(
        &self,
        from_id: i32,
        from_type: &str,
        to_id: i32,
        to_type: &str,
        kind: &str,
    ) -> TestResult {
        sqlx::query(
            "INSERT INTO main.relation(from_id,from_type,to_id,to_type,type) VALUES(?,?,?,?,?)",
        )
        .bind(from_id)
        .bind(from_type)
        .bind(to_id)
        .bind(to_type)
        .bind(kind)
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        Ok(())
    }
    /// Only fixed, test-owned SQL expressions are supplied. Physical boot constraints stay intact.
    pub(super) async fn user_projection(
        &self,
        username: &str,
        additional: &str,
        created: &str,
    ) -> TestResult {
        sqlx::query("DROP VIEW IF EXISTS temp.user")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        let sql=format!("CREATE TEMP VIEW user AS SELECT id,{username} AS username,password,nickname,avatar,phone,email,status,{additional} AS additional_info,{created} AS created_at,updated_at FROM main.user");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        Ok(())
    }
    pub(super) async fn role_projection(
        &self,
        name: &str,
        additional: &str,
        created: &str,
    ) -> TestResult {
        sqlx::query("DROP VIEW IF EXISTS temp.role")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        let sql=format!("CREATE TEMP VIEW role AS SELECT id,{name} AS name,code,sort,type,status,{additional} AS additional_info,{created} AS created_at,updated_at FROM main.role");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        Ok(())
    }
    pub(super) async fn clear_projections(&self) -> TestResult {
        for statement in [
            "DROP VIEW IF EXISTS temp.user",
            "DROP VIEW IF EXISTS temp.role",
        ] {
            sqlx::query(statement)
                .execute(self.db.get_sqlite_connection_pool())
                .await?;
        }
        Ok(())
    }
    pub(super) async fn optional_projections(&self) -> TestResult {
        self.clear_projections().await?;
        for statement in [
            "CREATE TEMP VIEW user AS SELECT id,username,password,nickname,NULL AS avatar,NULL AS phone,NULL AS email,status,additional_info,NULL AS created_at,NULL AS updated_at FROM main.user",
            "CREATE TEMP VIEW role AS SELECT id,name,code,NULL AS sort,type,status,additional_info,NULL AS created_at,NULL AS updated_at FROM main.role",
        ] {
            sqlx::query(statement).execute(self.db.get_sqlite_connection_pool()).await?;
        }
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
