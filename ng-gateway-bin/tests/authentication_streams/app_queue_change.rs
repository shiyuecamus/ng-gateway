//! One app queue edit survives readback and restart through the active HTTP boundary.

use super::{field, GatewayProcess, TestResult};
use ng_gateway_domain::{
    domain::app::NewApp,
    enums::common::Status,
    lifecycle::installation::DatabaseOpen,
    settings::{RuntimeSettings, Sqlite},
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{northward::model::QueuePolicy, retry::RetryPolicy};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use uuid::Uuid;

#[tokio::test]
async fn receipt_survives_restart() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    gateway.stop().await?;
    let path = gateway.directory.path().join("data/ng-gateway.db");
    let settings = Sqlite {
        path: path
            .to_str()
            .ok_or("fixture database path is not UTF-8")?
            .into(),
        max_read_connections: 1,
        ..Sqlite::default()
    };
    let budget = ByteBudget::try_new(RuntimeSettings::default().storage_bytes)?;
    let seed = SqliteRepository::open(
        &settings,
        budget.clone().into(),
        DatabaseOpen::Run([0x41; 32].into()),
    )
    .await?;
    let apps = seed.app_configuration_store();
    let original = QueuePolicy::default();
    let desired_capacity = original.latest_capacity + 1;
    let created = apps
        .create(NewApp {
            plugin_id: 1,
            name: "Revision-bound queue edit".into(),
            description: None,
            config: json!({}),
            retry_policy: RetryPolicy::default(),
            queue_policy: original,
        })
        .await?;
    let app = apps
        .change_status(created.id, Status::Disabled, created.revision)
        .await?;
    assert_eq!(app.status, Status::Disabled);
    drop(apps);
    seed.close().await?;
    gateway.spawn().await?;
    let database = SqliteRepository::open(&settings, budget.into(), DatabaseOpen::Client).await?;
    let scope = format!("/system/resource-quotas/apps/{}/delivery-queue", app.id);
    let catalog = format!("{scope}/catalog");
    let previews = format!("{scope}/previews");
    let changes = format!("{scope}/changes");
    let before = gateway.ok(Method::GET, &catalog, &admin, None).await?;
    let revision = field(&before, "desiredRevision")?;
    let identity = Uuid::new_v4();
    let by_request = format!("{changes}/by-request/{identity}");
    let edit = json!({
        "expected_revision": revision,
        "patch": {"latest_capacity": desired_capacity.to_string()},
    });
    for input in [
        json!({"expectedRevision": revision, "patch": edit["patch"]}),
        json!([revision, edit["patch"]]),
        json!({"expected_revision": revision, "patch": ["1"]}),
        json!({"expected_revision": revision, "patch": {"latest_capacity": null}}),
        json!({"expected_revision": revision, "patch": {"latest_capacity": desired_capacity}}),
        json!({"expected_revision": revision, "patch": {"latestCapacity": desired_capacity.to_string()}}),
    ] {
        assert_eq!(
            gateway
                .request(Method::POST, &previews, Some(&admin), Some(input))
                .await?
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    let retired = json!({"requestId": identity, "edit": edit});
    assert_eq!(
        gateway
            .request(Method::POST, &changes, Some(&admin), Some(retired))
            .await?
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        gateway.ok(Method::GET, &by_request, &admin, None).await?,
        Value::Null
    );
    assert_eq!(
        gateway.ok(Method::GET, &catalog, &admin, None).await?,
        before
    );

    let preview = gateway
        .ok(Method::POST, &previews, &admin, Some(edit.clone()))
        .await?;
    assert_eq!(preview["expectedRevision"], revision);
    assert_eq!(
        preview["desired"]["latestCapacity"],
        desired_capacity.to_string()
    );
    let request = json!({"request_id": identity, "edit": edit});
    let response = gateway
        .ok(Method::POST, &changes, &admin, Some(request.clone()))
        .await?;
    let receipt = &response["receipt"];
    let operation_id = field(receipt, "operation_id")?.parse::<Uuid>()?;
    let new_revision = revision.parse::<u64>()? + 1;
    assert_eq!(receipt["app_id"], app.id);
    assert_eq!(receipt["request_id"], identity.to_string());
    assert_eq!(receipt["desired_revision"], new_revision.to_string());
    assert_eq!(receipt["phase"], "SAVED_DISABLED");
    assert_eq!(receipt["edit"]["expected_revision"], revision);
    assert_eq!(
        receipt["edit"]["patch"]["latest_capacity"],
        desired_capacity.to_string()
    );
    assert_eq!(receipt["edit"]["patch"]["capacity"], Value::Null);
    assert!(receipt.get("operationId").is_none());
    assert_eq!(response["running"], Value::Null);
    let by_operation = format!("{changes}/{operation_id}");
    assert_eq!(
        gateway.ok(Method::GET, &by_operation, &admin, None).await?,
        response
    );
    assert_eq!(
        gateway.ok(Method::GET, &by_request, &admin, None).await?,
        response
    );
    assert_eq!(
        gateway
            .ok(Method::POST, &changes, &admin, Some(request.clone()))
            .await?,
        response
    );
    let mut conflict = request;
    conflict["edit"]["patch"]["latest_capacity"] = json!((desired_capacity + 1).to_string());
    assert_eq!(
        gateway
            .request(Method::POST, &changes, Some(&admin), Some(conflict))
            .await?
            .0,
        StatusCode::CONFLICT
    );
    let stored = database
        .app_queue_reader()
        .source(app.id)
        .await?
        .ok_or("app quota is missing after confirmed update")?;
    assert_eq!(stored.desired_revision.0, new_revision);
    assert_eq!(stored.policy.latest_capacity, desired_capacity);
    database.close().await?;

    gateway.stop().await?;
    gateway.spawn().await?;
    let login = gateway
        .login(
            "system_admin",
            "Independent acceptance credential 123",
            Uuid::new_v4(),
        )
        .await?;
    let admin = field(&login, "token")?;
    assert_eq!(
        gateway.ok(Method::GET, &by_request, admin, None).await?,
        response
    );
    assert_eq!(
        gateway.ok(Method::GET, &by_operation, admin, None).await?,
        response
    );
    let reopened = gateway.ok(Method::GET, &catalog, admin, None).await?;
    assert_eq!(reopened["desiredRevision"], new_revision.to_string());
    assert_eq!(
        reopened["configured"]["latestCapacity"],
        desired_capacity.to_string()
    );

    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}
