use ng_gateway_models::{
    domain::configuration::ConfigurationState, entities::app::ActiveModel, enums::common::Status,
};
use ng_gateway_repository::{
    app::AppRepository,
    app_configuration::{AppConfigurationError, AppConfigurationRepository},
};
use ng_gateway_sdk::{northward::model::QueuePolicy, retry::RetryPolicy};
use sea_orm::{ActiveValue::Set, ConnectOptions, Database};
use serde_json::json;

#[tokio::test]
async fn app_revision_cas_retains_last_applied_when_activation_fails(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options).await?;
    ng_gateway_storage::boot::initialize(&db).await?;
    let created = AppRepository::create(
        &db,
        ActiveModel {
            plugin_id: Set(1),
            name: Set("test".into()),
            config: Set(json!({})),
            retry_policy: Set(serde_json::to_value(RetryPolicy::default())?),
            queue_policy: Set(serde_json::to_value(QueuePolicy::default())?),
            status: Set(Status::Enabled),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(created.validate_configuration()?, 1);

    let desired = AppConfigurationRepository::advance(
        &db,
        ActiveModel {
            id: Set(created.id),
            config: Set(json!({"trusted_client_certs": ["public-cert"]})),
            ..Default::default()
        },
        1,
    )
    .await?;
    assert_eq!(desired.validate_configuration()?, 2);
    assert_eq!(desired.configuration_state, ConfigurationState::Pending);
    assert!(matches!(
        AppConfigurationRepository::advance(
            &db,
            ActiveModel {
                id: Set(created.id),
                name: Set("stale".into()),
                ..Default::default()
            },
            1,
        )
        .await,
        Err(AppConfigurationError::Conflict { .. })
    ));
    AppConfigurationRepository::mark_activating(&db, created.id, 2).await?;
    let active =
        AppConfigurationRepository::mark_applied(&db, created.id, 2, ConfigurationState::Active)
            .await?;
    assert_eq!(active.applied_revision, Some(2));

    let next = AppConfigurationRepository::advance(
        &db,
        ActiveModel {
            id: Set(created.id),
            config: Set(json!({"trusted_client_certs": []})),
            ..Default::default()
        },
        2,
    )
    .await?;
    assert_eq!(next.desired_revision, 3);
    let failed = AppConfigurationRepository::mark_failed(
        &db,
        created.id,
        3,
        "certificate validation failed",
    )
    .await?;
    assert_eq!(failed.configuration_state, ConfigurationState::Failed);
    assert_eq!(failed.applied_revision, Some(2));
    assert_eq!(
        failed.activation_error.as_deref(),
        Some("certificate validation failed")
    );
    Ok(())
}
