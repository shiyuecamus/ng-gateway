//! Full SQLite boot and offline terminal metadata; no runtime control owner is started.
use super::super::*;
use ng_gateway_runtime::admission::native::NativeJoinScope;
use ng_gateway_sdk::control_binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteConnectOptions, SqlitePoolOptions},
        ConnectOptions,
    },
    SqlxSqliteConnector,
};
use std::{error::Error, io};
use tokio::runtime::Handle;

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
    pub(super) id: Uuid,
    rows: ByteBudget,
    native: NativeJoinScope,
}
impl Fixture {
    /// Complete the private boot schema and its real terminal audit triggers before any read.
    pub(super) async fn new() -> TestResult<Self> {
        let native_budget = ByteBudget::try_new(64 * 1024 * 1024)?;
        let native = NativeJoinScope::new(&Handle::current(), &native_budget, 2)?;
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
        let id = Uuid::from_u128(153);
        let authority = PhysicalAuthorityId::try_from(Uuid::from_u128(1))?;
        let created: chrono::DateTime<Utc> = "2026-10-30T00:00:00+00:00".parse()?;
        let deadline: chrono::DateTime<Utc> = "2030-01-01T00:00:00+00:00".parse()?;
        let operation = ControlOperation {
            operation_id: id,
            principal: "fixture:read-only".into(),
            scope: "control".into(),
            idempotency_key: "inert-read153".into(),
            client_request: serde_json::json!({"array": vec![Value::Null; 128]}),
            fingerprint: "a".repeat(64),
            completion_fingerprint: None,
            cancellation: None,
            target_snapshot: serde_json::json!({"payload": "payload".repeat(1024), "fixture": true}),
            channel_id: 1,
            device_id: 2,
            authority_binding_revision: 1,
            binding: ControlBinding {
                authority_id: authority,
                footprints: vec![ControlFootprint::WholeAuthority],
                requires_termination: false,
                requires_release: false,
            },
            configuration_revision: 1,
            deadline,
            state: ControlOperationState::Registered,
            phase: None,
            phase_mask: 0,
            event_count: 0,
            created_at: created,
            updated_at: created,
        };
        let retained = i64::try_from(serde_json::to_vec(&operation)?.len())?;
        let mut transaction = db.get_sqlite_connection_pool().begin().await?;
        // Only inert parent metadata satisfies the real occupancy foreign keys.
        // No driver image, runtime channel, registration API or provider is created.
        sqlx::query("INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'Read153 fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/not-loaded',?,'{}')")
            .bind(ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT)
            .bind(ng_gateway_sdk::sdk::SDK_VERSION)
            .bind("a".repeat(64))
            .execute(&mut *transaction).await?;
        sqlx::query("INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'Read153 inert channel','{}','{}')")
            .execute(&mut *transaction).await?;
        sqlx::query("INSERT INTO device(id,channel_id,device_name,device_type,driver_config) VALUES(2,1,'Read153 inert device','fixture','{}')")
            .execute(&mut *transaction).await?;
        sqlx::query("INSERT INTO control_authority(authority_id,label,state,revision,created_at,updated_at) VALUES(?,'Inert read153 fixture','unverified',1,?,?)")
            .bind(authority.to_string()).bind(created.to_rfc3339()).bind(created.to_rfc3339())
            .execute(&mut *transaction).await?;
        sqlx::query("INSERT INTO control_operation(operation_id,principal,scope,idempotency_key,client_request,fingerprint,target_snapshot,channel_id,device_id,authority_id,authority_binding_revision,binding_json,max_footprints,max_binding_bytes,configuration_revision,requires_termination,requires_release,deadline,state,phase,phase_mask,event_count,max_events,max_event_bytes,max_json_depth,max_json_nodes,max_request_bytes,retained_bytes,remaining_bytes,created_at,updated_at) VALUES(?,?,?,?,?,?,?,1,2,?,1,?,64,16384,1,0,0,?,'registered',NULL,0,0,32,4096,32,8192,65536,?,131072,?,?)")
            .bind(id.to_string()).bind(&operation.principal).bind(&operation.scope).bind(&operation.idempotency_key)
            .bind(serde_json::to_string(&operation.client_request)?).bind(&operation.fingerprint)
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
            let event = ng_gateway_models::domain::control::ControlOperationEvent {
                operation_id: id,
                sequence,
                completion_fingerprint: None,
                cancellation: None,
                previous_state,
                state,
                phase: None,
                actor: Some("fixture:read-only".into()),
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
        let state: String =
            sqlx::query_scalar("SELECT state FROM control_operation WHERE operation_id=?")
                .bind(id.to_string())
                .fetch_one(db.get_sqlite_connection_pool())
                .await?;
        let occupied: i64 = sqlx::query_scalar("SELECT count(*) FROM control_operation_occupancy")
            .fetch_one(db.get_sqlite_connection_pool())
            .await?;
        assert_eq!(state, "failedBeforeDispatch");
        assert_eq!(occupied, 0);
        assert!(sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(db.get_sqlite_connection_pool())
            .await?
            .is_empty());
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let coordinator =
            ControlCoordinator::new(db.clone(), ControlSettings::default(), original.clone())?;
        Ok(Self {
            db,
            coordinator,
            original,
            id,
            rows,
            native,
        })
    }

    /// Create only an inert SELECT projection before the first reader prepares its statement.
    pub(super) async fn project(&self, changes: &[(&str, &str)]) -> TestResult {
        if changes.iter().any(|(name, _)| !COLUMNS.contains(name)) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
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

    /// Allocate one receiving capability from this coordinator's existing original domain.
    pub(super) fn receiving(&self) -> io::Result<Shared<DataLease>> {
        Shared::try_new(&self.original, || {
            DataLease::from(ByteLease::new(self.original.clone()))
        })
    }

    /// The coordinator was never launched; close its pool and join the actual native worker.
    pub(super) async fn close(self) -> TestResult {
        let Self {
            db,
            coordinator,
            original: _,
            id: _,
            rows,
            native,
        } = self;
        drop(coordinator);
        let closed = db.close().await;
        let joined = native.shutdown().await;
        closed?;
        joined?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
