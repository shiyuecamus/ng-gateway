//! Full SQLite boot and offline terminal metadata; no runtime control owner is started.
use super::super::*;
use ::chrono::DateTime;
use ng_gateway_domain::{domain::control::ControlOperationEvent, settings::Sqlite};
use ng_gateway_models::{
    control::binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    identity::OperationId,
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_sdk::sdk;
use ng_gateway_test_support::sqlite::{self, InstalledSqlite};
use sea_orm::{sqlx, DatabaseConnection};
use std::{
    error::Error,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
};
use uuid::Uuid;

pub(super) type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
const COLUMNS: &[&str] = &[
    "operation_id",
    "principal",
    "scope",
    "idempotency_key",
    "client_request",
    "fingerprint",
    "completion_fingerprint",
    "cancellation_json",
    "target_snapshot",
    "channel_id",
    "device_id",
    "authority_id",
    "authority_binding_revision",
    "binding_json",
    "max_footprints",
    "max_binding_bytes",
    "configuration_revision",
    "requires_termination",
    "requires_release",
    "deadline",
    "state",
    "phase",
    "phase_mask",
    "event_count",
    "max_events",
    "max_event_bytes",
    "max_json_depth",
    "max_json_nodes",
    "max_request_bytes",
    "retained_bytes",
    "remaining_bytes",
    "created_at",
    "created_at_key",
    "updated_at",
];

/// One actual native connection and an unstarted coordinator share the original result budget.
pub(super) struct Fixture {
    pub(super) db: DatabaseConnection,
    pub(super) coordinator: Arc<ControlCoordinator>,
    pub(super) original: ByteBudget,
    pub(super) id: OperationId,
    seed: ControlOperation,
    rows: ByteBudget,
    installation: SqliteRepository,
    _installed: InstalledSqlite,
}
impl Fixture {
    /// Complete the private boot schema and its real terminal audit triggers before any read.
    pub(super) async fn new() -> TestResult<Self> {
        let installed = InstalledSqlite::new().await?;
        let config = Sqlite {
            path: installed
                .path()
                .to_str()
                .ok_or("SQLite path must be UTF-8")?
                .into(),
            max_read_connections: 1,
            max_value_bytes: 8 * 1024 * 1024,
            max_result_rows: 2048,
            max_result_bytes: 8 * 1024 * 1024,
            result_storage_bytes: 16 * 1024 * 1024,
            ..Sqlite::default()
        };
        let native_budget = ByteBudget::try_new(64 * 1024 * 1024)?;
        let rows = ByteBudget::try_new(config.result_storage_bytes)?;
        let (installation, db) =
            InstalledSqlite::open_with_reader_pool(&config, native_budget, [0x41; 32].into())
                .await?;
        let pool = db.get_sqlite_connection_pool();
        let initial = pool.acquire().await?;
        let options = pool
            .connect_options()
            .as_ref()
            .clone()
            .row_data_budget(&rows);
        pool.set_connect_options(options);
        initial.close().await?;
        let baseline = rows.used_bytes();
        let probe = sqlx::query("SELECT 1").fetch_one(pool).await?;
        assert!(rows.used_bytes() > baseline);
        drop(probe);
        assert_eq!(rows.used_bytes(), baseline);
        let id = OperationId::try_from(Uuid::from_u128(153))?;
        let authority = PhysicalAuthorityId::try_from(Uuid::from_u128(1))?;
        let created: DateTime<Utc> = "2026-10-30T00:00:00+00:00".parse()?;
        let deadline: DateTime<Utc> = "2030-01-01T00:00:00+00:00".parse()?;
        let operation = ControlOperation {
            operation_id: id,
            principal: "app:11".into(),
            scope: "control".into(),
            idempotency_key: "inert-read153".parse().expect("fixture key"),
            client_request: sqlite::intent(&serde_json::json!({"array": vec![Value::Null; 128]})),
            fingerprint: [0xaa; 32].into(),
            completion_fingerprint: None,
            cancellation: None,
            target_snapshot: sqlite::registered_target("app:11", &"payload".repeat(1024)),
            channel_id: 1i32.try_into().expect("valid fixture channel_id"),
            device_id: 2i32.try_into().expect("valid fixture device_id"),
            authority_binding_revision: 1u64
                .try_into()
                .expect("valid fixture authority_binding_revision"),
            binding: ControlBinding {
                authority_id: authority,
                footprints: vec![ControlFootprint::WholeAuthority],
                requires_termination: false,
                requires_release: false,
            },
            configuration_revision: 1u64
                .try_into()
                .expect("valid fixture configuration_revision"),
            deadline,
            state: ControlOperationState::Registered,
            phase: None,
            phase_mask: 0,
            event_count: 0,
            created_at: created,
            updated_at: created,
        };
        let retained = i64::try_from(serde_json::to_vec(&operation)?.len())?;
        let seed_db = InstalledSqlite::fixture_connection(&config).await?;
        let mut transaction = seed_db.get_sqlite_connection_pool().begin().await?;
        // Only inert parent metadata satisfies the real occupancy foreign keys.
        // No driver image, runtime channel, registration API or provider is created.
        sqlx::query("INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'Read153 fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/not-loaded',?,'{}')")
            .bind(sdk::SDK_BOOT_CONTRACT)
            .bind(sdk::SDK_VERSION)
            .bind("a".repeat(64))
            .execute(&mut *transaction).await?;
        sqlx::query("INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'Read153 inert channel','{}','{}')")
            .execute(&mut *transaction).await?;
        sqlx::query("INSERT INTO device(id,channel_id,device_name,device_type,driver_config) VALUES(2,1,'Read153 inert device','fixture','{}')")
            .execute(&mut *transaction).await?;
        sqlx::query("INSERT INTO control_authority(authority_id,label,state,revision,created_at,updated_at) VALUES(?,'Inert read153 fixture','unverified',1,?,?)")
            .bind(authority.to_string()).bind(created.to_rfc3339()).bind(created.to_rfc3339())
            .execute(&mut *transaction).await?;
        sqlx::query("INSERT INTO control_operation(operation_id,principal,scope,idempotency_key,client_request,fingerprint,target_snapshot,credential_generation,channel_id,device_id,authority_id,authority_binding_revision,binding_json,max_footprints,max_binding_bytes,configuration_revision,requires_termination,requires_release,deadline,state,phase,phase_mask,event_count,max_events,max_event_bytes,max_json_depth,max_json_nodes,max_request_bytes,retained_bytes,remaining_bytes,created_at,updated_at) VALUES(?,?,?,?,?,?,?,NULL,1,2,?,1,?,64,16384,1,0,0,?,'registered',NULL,0,0,32,4096,32,8192,65536,?,131072,?,?)")
            .bind(id.to_string()).bind(&operation.principal).bind(&operation.scope).bind(operation.idempotency_key.as_ref())
            .bind(serde_json::to_string(&operation.client_request)?).bind(operation.fingerprint.to_string())
            .bind(serde_json::to_string(&operation.target_snapshot)?).bind(authority.to_string())
            .bind(serde_json::to_string(&operation.binding)?).bind(deadline.to_rfc3339()).bind(retained)
            .bind(created.to_rfc3339()).bind(created.to_rfc3339()).execute(&mut *transaction).await?;
        sqlx::query("INSERT INTO control_operation_claim(operation_id,ordinal,authority_id,kind,space,object_key,range_start,range_end) VALUES(?,0,?,'wholeAuthority',NULL,NULL,NULL,NULL)")
            .bind(id.to_string()).bind(authority.to_string()).execute(&mut *transaction).await?;
        sqlx::query("INSERT INTO control_operation_occupancy(operation_id,ordinal,authority_id,channel_id,device_id,kind,space,object_key,range_start,range_end) VALUES(?,0,?,1,2,'wholeAuthority',NULL,NULL,NULL,NULL)")
            .bind(id.to_string()).bind(authority.to_string()).execute(&mut *transaction).await?;
        for (sequence, previous_state, state) in [
            (1_u64, None, ControlOperationState::Registered),
            (
                2,
                Some(ControlOperationState::Registered),
                ControlOperationState::FailedBeforeDispatch,
            ),
        ] {
            let event = ControlOperationEvent {
                operation_id: id,
                sequence,
                completion_fingerprint: None,
                cancellation: None,
                previous_state,
                state,
                phase: None,
                actor: Some("app:11".into()),
                reason: "Offline terminal metadata; no registration or dispatch API".into(),
                evidence: Some(serde_json::json!({"fixture": true})),
                recorded_at: created,
            };
            let bytes = i64::try_from(serde_json::to_vec(&event)?.len())?;
            assert!(bytes <= 4096);
            sqlx::query("INSERT INTO control_operation_event(operation_id,sequence,completion_fingerprint,cancellation_json,previous_state,state,phase,phase_mask,actor,reason,evidence,recorded_at,encoded_bytes) VALUES(?,?,NULL,NULL,?,?,NULL,0,?,?,?,?,?)")
                .bind(id.to_string()).bind(i64::try_from(sequence)?).bind(previous_state.map(|value| value.to_string()))
                .bind(state.to_string()).bind(&event.actor).bind(&event.reason)
                .bind(serde_json::to_string(&event.evidence)?).bind(created.to_rfc3339()).bind(bytes)
                .execute(&mut *transaction).await?;
        }
        transaction.commit().await?;
        seed_db.close().await?;
        let (state, event_count): (String, i64) =
            sqlx::query_as("SELECT state,event_count FROM control_operation WHERE operation_id=?")
                .bind(id.to_string())
                .fetch_one(db.get_sqlite_connection_pool())
                .await?;
        let occupied: i64 = sqlx::query_scalar("SELECT count(*) FROM control_operation_occupancy")
            .fetch_one(db.get_sqlite_connection_pool())
            .await?;
        assert_eq!(state, "failedBeforeDispatch");
        assert_eq!(event_count, 2);
        assert_eq!(occupied, 0);
        assert!(sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(db.get_sqlite_connection_pool())
            .await?
            .is_empty());
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let coordinator = ControlCoordinator::new(
            installation.control_operations(),
            ControlSettings::default(),
            original.clone(),
        )?;
        Ok(Self {
            db,
            coordinator,
            original,
            id,
            seed: operation,
            rows,
            installation,
            _installed: installed,
        })
    }

    /// Create only an inert SELECT projection before the first reader prepares its statement.
    pub(super) async fn project(&self, changes: &[(&str, &str)]) -> TestResult {
        if changes.iter().any(|(name, _)| !COLUMNS.contains(name)) {
            return Err(IoError::from(StdErrorKind::InvalidInput).into());
        }
        let columns = COLUMNS
            .iter()
            .map(|column| {
                let value = changes
                    .iter()
                    .find(|(name, _)| name == column)
                    .map_or(*column, |(_, value)| *value);
                format!("{value} AS \"{column}\"")
            })
            .collect::<Vec<_>>()
            .join(",");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW control_operation AS SELECT {columns} FROM main.control_operation"
        )))
        .execute(self.db.get_sqlite_connection_pool())
        .await?;
        Ok(())
    }

    /// Compare the native reader to the independently seeded row and its audited event count.
    pub(super) fn expected(&self, state: ControlOperationState) -> ControlOperation {
        let mut row = self.seed.clone();
        row.state = state;
        row.event_count = 2;
        row
    }

    /// Allocate one receiving capability from this coordinator's existing original domain.
    pub(super) fn receiving(&self) -> StdResult<Shared<DataLease>> {
        Shared::try_new(&self.original, || {
            DataLease::from(ByteLease::new(self.original.clone()))
        })
    }

    /// Close the exact installed pool and check its attached native row budget.
    pub(super) async fn close(self) -> TestResult {
        let Self {
            _installed,
            db,
            coordinator,
            original: _,
            id: _,
            seed: _,
            rows,
            installation,
        } = self;
        drop(coordinator);
        drop(db);
        installation.close().await?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
