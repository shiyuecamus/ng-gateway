//! Real isolated boot SQLite and Web ownership for UserInfo/RoleInfo tests.
//! The installed temporary database is independent of authentication state.

use super::super::{super::role::RoleReads, UserProfileReads};
use crate::ingress::owner::{Origin, Owner};
use actix_web::rt::{System, SystemRunner};
use ng_gateway_domain::{
    lifecycle::ApplicationReadiness, settings::Sqlite, web::input::RequestInput,
};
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
    sync::Arc,
    time::Instant,
};
use tempfile::TempDir;
use tokio::runtime::{Builder, Runtime};

pub(super) type TestResult<T = ()> = Result<T, Box<dyn StdError>>;
tokio::task_local! { static TEST_EXECUTION: RuntimeContext; }

pub(super) struct OwnedSystem {
    runtime: SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original = ByteBudget::try_new(64 * 1024 * 1024).expect("user/role test domain");
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original)
                .expect("user/role test runtime")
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
/// A ready application using its installed repository in this isolated fixture.
struct Ready;

impl ApplicationReadiness for Ready {
    fn is_ready(&self) -> bool {
        true
    }
}

pub(super) struct Fixture {
    pub(super) db: DatabaseConnection,
    pub(super) seed_db: DatabaseConnection,
    pub(super) rows: ByteBudget,
    pub(super) roles: Arc<RoleReads>,
    pub(super) profiles: Arc<UserProfileReads>,
    pub(super) repository: SqliteRepository,
    _directory: TempDir,
}
impl Fixture {
    pub(super) async fn new() -> TestResult<Self> {
        // Native-worker bookkeeping has its own real domain so tests can observe
        // HTTP input retirement without unrelated worker growth masking it.
        let native_budget = ByteBudget::try_new(64 * 1024 * 1024)?;
        let readiness = Shared::try_new(&native_budget, || Ready)?
            .map(|ready| ready as &dyn ApplicationReadiness);
        let rows = ByteBudget::try_new(16 * 1024 * 1024)?;
        let directory = TempDir::new()?;
        let file = directory.path().join("gateway.db");
        let config = Sqlite {
            path: file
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
        let roles = Arc::new(RoleReads::new(repository.role_reader(), readiness.clone()));
        let profiles = Arc::new(UserProfileReads::new(
            repository.user_profile_reader(),
            readiness,
        ));
        let pool = db.get_sqlite_connection_pool();
        let initial = pool.acquire().await?;
        // Keep the actual installed pool; transfer the next row receipt to this test's meter.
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
            roles,
            profiles,
            repository,
            _directory: directory,
        })
    }
    pub(super) async fn seed_user(&self, row: UserSeed<'_>) -> TestResult {
        sqlx::query("INSERT INTO main.user(id,username,password,nickname,avatar,phone,email,status,additional_info,created_at,updated_at) VALUES(?,?,'not-an-authentication-fixture',?,'/fixture/avatar','fixture-phone',?,?,?,?,?)")
            .bind(row.id).bind(row.username).bind(format!("nickname-{}-界",row.id)).bind(row.email).bind(row.status)
            .bind(row.additional).bind(row.created).bind("2026-10-31 02:03:04")
            .execute(self.seed_db.get_sqlite_connection_pool()).await?;
        Ok(())
    }
    pub(super) async fn seed_role(&self, row: RoleSeed<'_>) -> TestResult {
        sqlx::query("INSERT INTO main.role(id,name,code,sort,type,status,additional_info,created_at,updated_at) VALUES(?,?,?,7,?,?,?,?,?)")
            .bind(row.id).bind(row.name).bind(row.code).bind(row.kind).bind(row.status).bind(row.additional)
            .bind(row.created).bind("2026-10-31 02:03:04")
            .execute(self.seed_db.get_sqlite_connection_pool()).await?;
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
        .execute(self.seed_db.get_sqlite_connection_pool())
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
