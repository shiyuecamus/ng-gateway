//! Physical authority discovery uses the actual installed HTTP and SQLite owners.

use super::{field, GatewayProcess, TestResult};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use uuid::Uuid;

#[tokio::test]
async fn control_bindings_survive_restart() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    let id = Uuid::new_v4();
    let authority_path = format!("/control/authorities/{id}");
    let missing_path = format!("/control/authorities/{}", Uuid::new_v4());
    let route_path = "/control/routes/1";
    for path in [&authority_path[..], route_path] {
        assert_eq!(
            gateway.request(Method::GET, path, None, None).await?.0,
            StatusCode::UNAUTHORIZED
        );
    }

    let username = "binding_reader";
    let initial = "Initial binding reader password 123";
    let password = "Changed binding reader password 456";
    gateway
        .ok(
            Method::POST,
            "/user",
            &admin,
            Some(json!({"username": username, "password": initial, "nickname": "Binding reader"})),
        )
        .await?;
    let login = gateway.login(username, initial, Uuid::new_v4()).await?;
    gateway
        .ok(
            Method::PUT,
            "/auth/password",
            field(&login, "token")?,
            Some(json!({"old_password": initial, "new_password": password})),
        )
        .await?;
    let login = gateway.login(username, password, Uuid::new_v4()).await?;
    let viewer = field(&login, "token")?;
    assert_eq!(
        gateway
            .ok(Method::GET, "/user/userinfo", viewer, None)
            .await?["username"],
        username
    );
    for path in [&authority_path[..], route_path] {
        assert_eq!(
            gateway
                .request(Method::GET, path, Some(viewer), None)
                .await?
                .0,
            StatusCode::FORBIDDEN
        );
    }

    let created = gateway
        .ok(
            Method::POST,
            "/control/authorities",
            &admin,
            Some(json!({"authorityId": id, "label": "Owned authority read fixture"})),
        )
        .await?;
    assert_eq!(created["authorityId"], id.to_string());
    assert_eq!(created["label"], "Owned authority read fixture");
    assert_eq!(
        gateway
            .ok(Method::GET, &authority_path, &admin, None)
            .await?,
        created
    );
    let (missing, _) = gateway
        .request(Method::GET, &missing_path, Some(&admin), None)
        .await?;
    assert_eq!(missing, StatusCode::NOT_FOUND);
    let (status, no_route) = gateway
        .request(Method::GET, route_path, Some(&admin), None)
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(no_route.get("data"), Some(&Value::Null));

    let file = gateway.directory.path().join("data/ng-gateway.db");
    let sqlite = file.canonicalize()?;
    #[cfg(unix)]
    let original_file = file.metadata()?;
    let marker = gateway
        .directory
        .path()
        .join("data/ng-gateway.db.identity/installation.json");
    let installation = fs::read(&marker)?;
    assert!(!installation.is_empty());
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
    assert_eq!(file.canonicalize()?, sqlite);
    #[cfg(unix)]
    {
        let reopened = file.metadata()?;
        assert_eq!(
            (reopened.dev(), reopened.ino()),
            (original_file.dev(), original_file.ino())
        );
    }
    assert_eq!(fs::read(marker)?, installation);
    assert_eq!(
        gateway
            .ok(Method::GET, &authority_path, admin, None)
            .await?,
        created
    );
    let (status, no_route) = gateway
        .request(Method::GET, route_path, Some(admin), None)
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(no_route.get("data"), Some(&Value::Null));
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}
