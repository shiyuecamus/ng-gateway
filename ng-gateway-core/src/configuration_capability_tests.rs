//! Actual persistent authentication and installed runtime exercise observation fences.
use super::*;
use crate::southward::capability::CapabilityOwner;
use ng_gateway_models::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority, IdentityMutation},
    domain::{capability::SouthwardCapabilities, configuration::ConfigurationRevision},
    settings::CapabilitySettings,
};
use ng_gateway_sdk::{bin_inspect::BinaryOsType, southward::capability::Definition};

pub(super) const ID: &str = "ng:southward:fixture:observe";
pub(super) const DEFINITIONS: &[Definition] = &[Definition {
    id: ID,
    permission_scope: "engineering:read",
    resource_permission: None,
    platforms: &[
        BinaryOsType::Linux,
        BinaryOsType::Mac,
        BinaryOsType::Windows,
    ],
    request_schema: "{\"type\":\"null\"}",
    response_schema: "{\"type\":\"object\"}",
    max_request_bytes: 32,
    max_response_bytes: 64,
    timeout_ms: 1000,
    requires_ready: true,
}];
struct Harness {
    topology: Fixture,
    authentication: crate::auth::tests::Fixture,
    principal: AuthenticatedPrincipal,
    owner: Arc<CapabilityOwner>,
}
impl Harness {
    async fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let topology = Fixture::new(Southward::default()).await?;
        topology.coordinator.reactivate(1, 1).await?;
        let authentication = crate::auth::tests::Fixture::new().await?;
        let principal = authentication.ready().await?;
        let owner = CapabilityOwner::new(
            tokio::runtime::Handle::current(),
            Arc::clone(&topology.coordinator.runtime),
            Arc::clone(&authentication.service) as Arc<dyn AuthenticationAuthority>,
            CapabilitySettings {
                max_pending: 1,
                max_pending_bytes: 128 * 1024,
            },
        )?;
        Ok(Self {
            topology,
            authentication,
            principal,
            owner,
        })
    }
    async fn invocation(
        &self,
    ) -> NGResult<Box<dyn ng_gateway_models::domain::capability::CapabilityInvocation>> {
        self.owner
            .admit(
                1,
                ID.into(),
                "1".parse::<ConfigurationRevision>()?,
                self.principal.clone(),
            )
            .await
    }
    async fn close(&self) -> NGResult<()> {
        self.owner.shutdown().await?;
        self.topology.coordinator.shutdown().await?;
        self.topology.coordinator.collector.stop().await?;
        self.topology.coordinator.runtime.shutdown().await?;
        self.authentication.service.stop().await?;
        Ok(())
    }
}
#[tokio::test]
async fn registry_revision_and_response_lifetime_use_actual_host_admission(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let inventory = fixture
        .owner
        .inventory(1, fixture.principal.clone())
        .await?;
    let value: serde_json::Value = serde_json::from_slice(&inventory.payload)?;
    assert_eq!(value["configurationRevision"], "1");
    assert_eq!(value["definitions"][0]["id"], ID);
    assert!(matches!(
        fixture.invocation().await,
        Err(NGError::ResourceExhausted(_))
    ));
    drop(inventory);
    assert!(matches!(
        fixture
            .owner
            .admit(
                1,
                "arbitrary-read".into(),
                "1".parse()?,
                fixture.principal.clone()
            )
            .await,
        Err(NGError::ConfigurationError(_))
    ));
    assert!(matches!(
        fixture
            .owner
            .admit(1, ID.into(), "2".parse()?, fixture.principal.clone())
            .await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert_eq!(
        fixture
            .topology
            .controls
            .capability_calls
            .load(Ordering::Acquire),
        0
    );
    let response = fixture
        .invocation()
        .await?
        .execute(bytes::Bytes::from_static(b"null"))
        .await?;
    let clone = response.payload.clone();
    drop(response);
    assert!(matches!(
        fixture.invocation().await,
        Err(NGError::ResourceExhausted(_))
    ));
    drop(clone);
    drop(fixture.invocation().await?);
    fixture.close().await?;
    Ok(())
}
#[tokio::test]
async fn runtime_replacement_and_unready_owner_cannot_receive_old_admitted_work(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let invocation = fixture.invocation().await?;
    fixture
        .topology
        .coordinator
        .apply(update_channel(1, "replaced", serde_json::json!({})))
        .await?;
    assert!(matches!(
        invocation.execute(bytes::Bytes::from_static(b"null")).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    fixture
        .topology
        .controls
        .unavailable
        .store(true, Ordering::Release);
    fixture
        .topology
        .coordinator
        .apply(update_channel(1, "unavailable", serde_json::json!({})))
        .await?;
    assert!(matches!(
        fixture
            .owner
            .admit(1, ID.into(), "3".parse()?, fixture.principal.clone())
            .await,
        Err(NGError::ServiceUnavailable)
    ));
    assert_eq!(
        fixture
            .topology
            .controls
            .capability_calls
            .load(Ordering::Acquire),
        0
    );
    fixture.close().await?;
    Ok(())
}
#[tokio::test]
async fn session_logout_cancels_an_observation_and_shutdown_joins_its_worker(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    fixture
        .topology
        .controls
        .capability_pause
        .store(true, Ordering::Release);
    let invocation = fixture.invocation().await?;
    let response = tokio::spawn(invocation.execute(bytes::Bytes::from_static(b"null")));
    tokio::time::timeout(
        Duration::from_secs(1),
        fixture.topology.controls.capability_entered.notified(),
    )
    .await?;
    fixture
        .authentication
        .service
        .logout(&fixture.principal)
        .await?;
    assert!(matches!(response.await?, Err(NGError::Authentication(_))));
    tokio::time::timeout(Duration::from_secs(1), fixture.owner.shutdown()).await??;
    fixture.close().await?;
    Ok(())
}
#[tokio::test]
async fn live_permission_removal_stops_observation_without_returning_stale_authority(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let service = &fixture.authentication.service;
    service
        .mutate(
            &fixture.principal,
            IdentityMutation::CreateUser(ng_gateway_models::domain::user::NewUser {
                username: "second-admin".into(),
                password: "Another private password 789".into(),
                nickname: "second".into(),
                avatar: None,
                phone: None,
                email: None,
                additional_info: None,
            }),
        )
        .await?;
    let row = fixture.authentication.db.query_one(Statement::from_string(DatabaseBackend::Sqlite,
        "SELECT u.id AS user_id,r.id AS role_id FROM user u,role r WHERE u.username='second-admin' AND r.code='SYSTEM_ADMIN'")).await?.ok_or("missing second administrator")?;
    let second_user: i32 = row.try_get("", "user_id")?;
    let role_id: i32 = row.try_get("", "role_id")?;
    service
        .mutate(
            &fixture.principal,
            IdentityMutation::SetUserRoles {
                user_id: second_user,
                role_ids: vec![role_id],
            },
        )
        .await?;
    let login = service
        .login(ng_gateway_models::domain::auth::LoginRequest {
            request_id: Uuid::new_v4(),
            username: Some("second-admin".into()),
            password: Some("Another private password 789".into()),
        })
        .await?;
    let second = service.authenticate(&login.token).await?;
    service
        .change_password(
            &second,
            "Another private password 789".into(),
            "Replacement private password 123".into(),
        )
        .await?;
    fixture
        .topology
        .controls
        .capability_pause
        .store(true, Ordering::Release);
    let invocation = fixture.invocation().await?;
    let response = tokio::spawn(invocation.execute(bytes::Bytes::from_static(b"null")));
    tokio::time::timeout(
        Duration::from_secs(1),
        fixture.topology.controls.capability_entered.notified(),
    )
    .await?;
    fixture
        .authentication
        .service
        .mutate(
            &fixture.principal,
            IdentityMutation::SetUserRoles {
                user_id: fixture.principal.user_id,
                role_ids: vec![],
            },
        )
        .await?;
    assert!(matches!(response.await?, Err(NGError::Authentication(_))));
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn captured_binding_fences_same_revision_runtime_replacement_and_total_deadline(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let cancelled = tokio_util::sync::CancellationToken::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let binding = fixture
        .owner
        .bind(
            1,
            vec![ID.into()],
            "1".parse()?,
            fixture.principal.clone(),
            deadline,
            cancelled.clone(),
        )
        .await?;
    let reply = binding
        .admit(ID.into())
        .await?
        .execute(bytes::Bytes::from_static(b"null"))
        .await?;
    assert_eq!(reply.configuration_revision, 1);
    drop(reply);
    fixture.topology.coordinator.reactivate(1, 1).await?;
    assert!(matches!(
        binding.verify().await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert!(matches!(
        binding.admit(ID.into()).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    drop(binding);
    assert!(!cancelled.is_cancelled());
    let deadline = std::time::Instant::now() + Duration::from_millis(80);
    let binding = fixture
        .owner
        .bind(
            1,
            vec![ID.into()],
            "1".parse()?,
            fixture.principal.clone(),
            deadline,
            cancelled,
        )
        .await?;
    let invocation = binding.admit(ID.into()).await?;
    assert!(invocation.deadline() <= deadline);
    drop(invocation);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(matches!(
        binding.admit(ID.into()).await,
        Err(NGError::Timeout(_))
    ));
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn captured_binding_cancellation_cancels_native_work_and_keeps_host_shutdown_joinable(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    fixture
        .topology
        .controls
        .capability_pause
        .store(true, Ordering::Release);
    let cancelled = tokio_util::sync::CancellationToken::new();
    let binding = fixture
        .owner
        .bind(
            1,
            vec![ID.into()],
            "1".parse()?,
            fixture.principal.clone(),
            std::time::Instant::now() + Duration::from_secs(2),
            cancelled.clone(),
        )
        .await?;
    let operation = binding.admit(ID.into()).await?;
    let waiter = tokio::spawn(operation.execute(bytes::Bytes::from_static(b"null")));
    tokio::time::timeout(
        Duration::from_secs(1),
        fixture.topology.controls.capability_entered.notified(),
    )
    .await?;
    cancelled.cancel();
    assert!(matches!(waiter.await?, Err(NGError::ServiceUnavailable)));
    tokio::time::timeout(Duration::from_secs(1), fixture.owner.shutdown()).await??;
    fixture.close().await?;
    Ok(())
}
