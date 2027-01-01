//! The real registration fixture shared by transaction and private identity tests.

use super::{ControlError, RegistrationOutcome, SqliteRepository};
use chrono::{Duration, Utc};
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, ControlRegistrationSession, DispatchAuthorization},
    domain::control::{
        ControlCapacity, ControlOperation, ControlRegistration, ControlRouteProposal,
        ControlTransition, ControlVerification,
    },
    domain::{auth::Claims, control_request::CancelControlRequest},
    lifecycle::installation::DatabaseOpen,
    settings::{RuntimeSettings, Sqlite},
};
use ng_gateway_models::control::{
    binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    state::ControlOperationState as State,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use ng_gateway_sdk::sdk;
use ng_gateway_storage::SqliteStorage;
use ng_gateway_test_support::sqlite::{self, InstalledSqlite};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::error::Error;
use tempfile::TempDir;
use uuid::Uuid;

pub(super) fn limits() -> ControlCapacity {
    ControlCapacity {
        max_operations: 100,
        max_bytes: 16 * 1024 * 1024,
        max_event_bytes: 128 * 1024,
        max_request_bytes: 128 * 1024,
        max_json_depth: 32,
        max_json_nodes: 4096,
        max_footprints: 64,
        max_binding_bytes: 16 * 1024,
    }
}

pub(super) fn authority_id() -> PhysicalAuthorityId {
    PhysicalAuthorityId::try_from(Uuid::from_u128(7)).expect("fixture authority UUID is non-nil")
}

pub(super) fn verification() -> ControlVerification {
    ControlVerification {
        principal: "engineer:1".into(),
        reason: "Verified physical test fixture and its route aliases".into(),
        evidence: json!({"physicalAsset":"ied-test-7","verification":"independent fixture inspection"}),
    }
}

pub(super) fn request(key: &str, target: &str) -> ControlRegistration {
    ControlRegistration {
        broker: None,
        session: None,
        operation_id: Uuid::new_v4().try_into().expect("fixture operation"),
        principal: "app:42".into(),
        scope: "http:point-write".into(),
        idempotency_key: key.parse().expect("fixture key"),
        client_request: sqlite::intent(&json!({"pointId":7,"value":{"type":"bool","value":true}})),
        target_snapshot: sqlite::resolution(1, 7, "IED/CSWI1.Pos"),
        channel_id: 1i32.try_into().expect("valid fixture channel_id"),
        device_id: 7i32.try_into().expect("valid fixture device_id"),
        authority_binding_revision: 2u64
            .try_into()
            .expect("valid fixture authority_binding_revision"),
        binding: ControlBinding {
            authority_id: authority_id(),
            footprints: vec![ControlFootprint::Object {
                space: "test-objects".into(),
                key: target.into(),
            }],
            requires_termination: true,
            requires_release: false,
        },
        configuration_revision: 1u64
            .try_into()
            .expect("valid fixture configuration_revision"),
        deadline: Utc::now() + Duration::minutes(5),
    }
}

pub(super) async fn execute<C: ConnectionTrait>(db: &C, sql: &str) -> Result<(), DbErr> {
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        sql.to_owned(),
    ))
    .await?;
    Ok(())
}

pub(super) struct DatabaseFixture {
    pub(super) installed: SqliteRepository,
    pub(super) receiving: Shared<DataLease>,
    db: DatabaseConnection,
    pub(super) writer_for_faults: DatabaseConnection,
    directory: TempDir,
}

impl DatabaseFixture {
    pub(super) fn connection(&self) -> DatabaseConnection {
        self.db.clone()
    }

    pub(super) fn directory(&self) -> &TempDir {
        &self.directory
    }

    /// Verify that the writer's real pool retires even with a fixture observer still attached.
    pub(super) async fn close(&self) -> Result<(), Box<dyn Error>> {
        self.installed.close().await?;
        assert!(self
            .writer_for_faults
            .get_sqlite_connection_pool()
            .is_closed());
        Ok(())
    }
}

pub(super) async fn database() -> Result<DatabaseFixture, Box<dyn Error>> {
    let directory = TempDir::new()?;
    let path = directory.path().join("control.db");
    let configuration = Sqlite {
        path: path
            .to_str()
            .ok_or("the fixture path must be UTF-8")?
            .into(),
        max_read_connections: 1,
        ..Sqlite::default()
    };
    let storage_budget = ByteBudget::try_new(RuntimeSettings::default().storage_bytes)?;
    let storage = SqliteStorage::connect(
        &configuration,
        storage_budget.into(),
        DatabaseOpen::InitializeEmpty([0x41; 32].into()),
    )
    .await?;
    // Capture the single physical boot connection before the real dispatcher takes ownership.
    // Connection-local SQLite fault controls must affect this connection, never the seed reader.
    let mut writer_for_faults = None;
    let storage = storage
        .initialize(async |connection| {
            writer_for_faults = Some(connection.clone());
            Ok(())
        })
        .await?;
    let writer_for_faults = writer_for_faults.ok_or("fixture writer missing")?;
    let installed = SqliteRepository::install(storage).await?;
    let db = InstalledSqlite::fixture_connection(&configuration).await?;
    execute(&db, "PRAGMA foreign_keys=ON").await?;
    execute(&db, "PRAGMA busy_timeout=5000").await?;
    let authorities = installed.control_authority();
    // One original receiving domain belongs to this existing database fixture.
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    for id in [1, 2] {
        let bytes = format!("fixture-driver-image-{id}");
        let checksum = hex::encode(Sha256::digest(bytes.as_bytes()));
        db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(?,?,?,0,'0.0.0-boot',?, ?,2,1,?, ?,?,'{}')",
            vec![id.into(),format!("fixture-{id}").into(),format!("fixture-protocol-{id}").into(),sdk::SDK_BOOT_CONTRACT.into(),sdk::SDK_VERSION.into(),
                (bytes.len() as i64).into(),format!("/fixture/driver-{id}").into(),checksum.into()],
        )).await?;
    }
    execute(&db, "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'channel-1','{}','{}'),(2,1,'channel-2','{}','{}')").await?;
    execute(&db, "INSERT INTO device(id,channel_id,device_name,device_type,driver_config) VALUES(7,1,'device-7','fixture','{}'),(8,2,'device-8','fixture','{}')").await?;
    authorities
        .create(
            authority_id(),
            "test physical IED".into(),
            "engineer:1",
            &limits(),
            &receiving,
        )
        .await?;
    authorities
        .verify(
            authority_id(),
            1_i64.try_into()?,
            verification(),
            &limits(),
            &receiving,
        )
        .await?;
    for (channel_id, device_id) in [(1, 7), (2, 8)] {
        authorities
            .propose_route(
                ControlRouteProposal {
                    authority_id: authority_id(),
                    channel_id: channel_id.try_into()?,
                    device_id: device_id.try_into()?,
                    expected_revision: None,
                    route_snapshot: json!({"verifiedAccessPoint":channel_id}),
                },
                "engineer:1",
                "Declare a route alias",
                &limits(),
                &receiving,
            )
            .await?;
        authorities
            .verify_route(
                device_id.try_into()?,
                1_i64.try_into()?,
                verification(),
                &limits(),
                &receiving,
            )
            .await?;
    }
    Ok(DatabaseFixture {
        installed,
        receiving,
        db,
        writer_for_faults,
        directory,
    })
}

pub(super) fn operation(outcome: RegistrationOutcome) -> BackingOwner<ControlOperation, ByteLease> {
    match outcome {
        RegistrationOutcome::Created {
            operation: value, ..
        }
        | RegistrationOutcome::Existing(value) => value,
    }
}

pub(super) fn evidence(state: State) -> ControlTransition {
    ControlTransition {
        state,
        reason: "Correlated test protocol response".into(),
        evidence: Some(json!({"association":1,"ctlNum":17})),
    }
}

pub(super) async fn channel_occupied(
    db: &DatabaseConnection,
    channel_id: i32,
) -> Result<bool, ControlError> {
    Ok(db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT operation_id FROM control_operation_occupancy WHERE channel_id=? LIMIT 1",
            [channel_id.into()],
        ))
        .await?
        .is_some())
}

pub(super) async fn number(
    db: &DatabaseConnection,
    sql: &str,
    column: &str,
) -> Result<i64, Box<dyn Error>> {
    Ok(db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            sql.to_owned(),
        ))
        .await?
        .ok_or("missing scalar row")?
        .try_get("", column)?)
}

/// Independently observe the revision before testing the control writer's checks.
pub(super) async fn observed_policy_revision(db: &DatabaseConnection) -> Result<i64, DbErr> {
    db.query_one_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "SELECT revision FROM auth_policy_state WHERE id=1",
    ))
    .await?
    .ok_or_else(|| DbErr::RecordNotFound("control fixture policy revision".into()))?
    .try_get("", "revision")
}

pub(super) async fn operator(
    db: &DatabaseConnection,
) -> Result<(AuthenticatedPrincipal, DispatchAuthorization), Box<dyn Error>> {
    execute(db,"INSERT INTO user(id,username,password,nickname,status) VALUES(42,'cancel-operator','unused','Operator',0)").await?;
    execute(
        db,
        "UPDATE auth_user_state SET bootstrap_required=0 WHERE user_id=42",
    )
    .await?;
    let now = Utc::now().timestamp();
    let expires = now + 3600;
    let session = Uuid::new_v4();
    db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,"INSERT INTO auth_session(session_id,request_id,user_id,credential_generation,created_at,expires_at) VALUES(?,?,42,1,?,?)",[session.to_string().into(),Uuid::new_v4().to_string().into(),now.into(),expires.into()])).await?;
    let principal = AuthenticatedPrincipal {
        user_id: 42,
        credential_generation: 1,
        bootstrap_required: false,
        claims: Claims {
            jti: session.to_string(),
            sub: "42".into(),
            iss: "fixture".into(),
            aud: None,
            exp: expires,
            nbf: now,
            iat: now,
            user_id: "42".into(),
            username: "cancel-operator".into(),
            access_token_expire: expires,
        },
    };
    Ok((
        principal,
        DispatchAuthorization {
            user_id: 42,
            credential_generation: 1,
            policy_revision: observed_policy_revision(db).await?,
        },
    ))
}
pub(super) fn human_request(
    principal: &AuthenticatedPrincipal,
    key: &str,
) -> Result<ControlRegistration, Box<dyn Error>> {
    let mut registration = request(key, key);
    registration.principal = "user:42".into();
    registration.scope = "control".into();
    registration.session = Some(ControlRegistrationSession::try_from(principal)?);
    registration.binding.footprints = vec![ControlFootprint::Object {
        space: "iec61850.mms.control".into(),
        key: key.into(),
    }];
    registration.binding.requires_termination = false;
    Ok(registration)
}
pub(super) fn cancellation(operation: &ControlOperation, key: &str) -> CancelControlRequest {
    CancelControlRequest {
        idempotency_key: key.parse().expect("fixture key"),
        expected_fingerprint: operation.fingerprint,
        reason: "Operator stopped this reviewed control before Operate".into(),
    }
}
