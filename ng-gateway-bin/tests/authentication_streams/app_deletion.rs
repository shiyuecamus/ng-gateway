use super::{GatewayProcess, TestResult};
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
use serde_json::json;

#[tokio::test]
async fn real_gateway_deletes_only_the_inspected_app_revision() -> TestResult {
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
    let created = apps
        .create(NewApp {
            plugin_id: 1,
            name: "Revision-bound deletion".into(),
            description: None,
            config: json!({}),
            retry_policy: RetryPolicy::default(),
            queue_policy: QueuePolicy::default(),
        })
        .await?;
    let app = apps
        .change_status(created.id, Status::Disabled, created.revision)
        .await?;
    drop(apps);
    seed.close().await?;
    gateway.spawn().await?;
    let database = SqliteRepository::open(&settings, budget.into(), DatabaseOpen::Client).await?;
    let reader = database.app_queue_reader();
    let original = reader.source(app.id).await?.ok_or("missing app revision")?;
    let route = format!("/northward-app/{}", app.id);
    let delete = format!("{route}?expected_revision={}", app.revision);
    let unauthorized = gateway
        .send_request(Method::DELETE, &delete, None, None)
        .await?;
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    for (query, expected) in [
        ("", StatusCode::BAD_REQUEST),
        ("expectedRevision=1", StatusCode::BAD_REQUEST),
        (
            "expected_revision=1&expected_revision=2",
            StatusCode::BAD_REQUEST,
        ),
        (
            "expected_revision=9223372036854775808",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        ("expected_revision=1", StatusCode::CONFLICT),
    ] {
        let response = gateway
            .send_request(
                Method::DELETE,
                &format!("{route}?{query}"),
                Some(&admin),
                None,
            )
            .await?;
        assert_eq!(response.status(), expected, "query {query}");
    }
    let retained = reader
        .source(app.id)
        .await?
        .ok_or("a rejected deletion removed the app")?;
    assert_eq!(retained.desired_revision, original.desired_revision);
    assert_eq!(retained.state, original.state);

    assert_eq!(
        gateway.ok(Method::DELETE, &delete, &admin, None).await?,
        true
    );
    assert!(reader.source(app.id).await?.is_none());
    drop(reader);
    database.close().await?;
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}
