//! Authorized quota alarm catalogue reads through the actual private Gateway.

use super::{field, GatewayProcess, TestResult};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use uuid::Uuid;

const ARCHIVE: &str = "/system/resource-quotas/alarms/archived-apps";
const RULES: &str = "/system/resource-quotas/alarm-rules";
const USERNAME: &str = "quota_alarm_reader";
const ROLE: &str = "QUOTA_ALARM_READER";
const INITIAL: &str = "Initial alarm observer credential 123";
const CURRENT: &str = "Current alarm observer credential 456";

/// Return the fixture identity from the real access-controlled management list.
fn fixture_id(list: &Value, field: &str, value: &str) -> TestResult<i64> {
    list.as_array()
        .ok_or("list response must be an array")?
        .iter()
        .find(|row| row[field].as_str() == Some(value))
        .and_then(|row| row["id"].as_i64())
        .ok_or_else(|| "fixture identity is missing".into())
}

/// Keep the exact permission and live session while observing changes to its role.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn alarm_reads_keep_authority() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    assert_eq!(
        gateway.request(Method::GET, ARCHIVE, None, None).await?.0,
        StatusCode::UNAUTHORIZED
    );
    let invalid = format!("{ARCHIVE}?beforeAppId=0");
    let (status, body) = gateway
        .request(Method::GET, &invalid, Some(&admin), None)
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(field(&body, "message")?.contains("Invalid archived app cursor"));
    let empty = json!({"scopes": [], "nextBeforeAppId": null});
    assert_eq!(gateway.ok(Method::GET, ARCHIVE, &admin, None).await?, empty);

    let rules = gateway.ok(Method::GET, RULES, &admin, None).await?;
    let rules = rules.as_array().ok_or("missing alarm rules")?;
    assert_eq!(rules.len(), 9);
    let original = rules.first().ok_or("missing first alarm rule")?;
    let id = original["id"].as_i64().ok_or("missing alarm rule ID")?;
    let high = original["highThreshold"]
        .as_u64()
        .ok_or("missing threshold")?;
    let next = high.checked_sub(1).ok_or("invalid threshold")?;
    let edit = json!({
        "ruleId": id,
        "expectedRevision": original["revision"],
        "enabled": original["enabled"],
        "highThreshold": next,
        "clearThreshold": original["clearThreshold"],
        "fireAfterMs": original["fireAfterMs"],
        "recoverAfterMs": original["recoverAfterMs"]
    });
    assert_eq!(
        gateway.ok(Method::PUT, RULES, &admin, Some(edit)).await?["highThreshold"],
        next
    );
    let rule_events = format!("{RULES}/{id}/events");
    let alarm_events = format!(
        "/system/resource-quotas/alarms/{}/events",
        Uuid::from_u128(999)
    );
    let other_scope = format!("{rule_events}?resource=quota_management");
    assert_eq!(
        gateway.ok(Method::GET, &other_scope, &admin, None).await?,
        json!([])
    );

    gateway
        .ok(
            Method::POST,
            "/role",
            &admin,
            Some(json!({"name":"Quota alarm observer","code":ROLE,"type":1})),
        )
        .await?;
    gateway
        .ok(
            Method::POST,
            "/user",
            &admin,
            Some(json!({"username":USERNAME,"password":INITIAL,"nickname":"Quota alarm observer"})),
        )
        .await?;
    let roles = gateway.ok(Method::GET, "/role/list", &admin, None).await?;
    let users = gateway.ok(Method::GET, "/user/list", &admin, None).await?;
    let role = fixture_id(&roles, "code", ROLE)?;
    let user = fixture_id(&users, "username", USERNAME)?;
    gateway
        .ok(
            Method::PUT,
            &format!("/user/{user}/roles"),
            &admin,
            Some(json!([role])),
        )
        .await?;
    let role_permissions = format!("/role/{role}/permissions");
    let read = json!({"kind":"scope","resource":"resource-quota:read","operation":"access"});
    let app = json!({"kind":"scope","resource":"northward-app:read","operation":"access"});
    let audit = json!({"kind":"scope","resource":"resource-quota:audit-read","operation":"access"});
    gateway
        .ok(Method::PUT, &role_permissions, &admin, Some(json!([read])))
        .await?;
    let temporary = gateway.login(USERNAME, INITIAL, Uuid::new_v4()).await?;
    gateway
        .ok(
            Method::PUT,
            "/auth/password",
            field(&temporary, "token")?,
            Some(json!({"old_password":INITIAL,"new_password":CURRENT})),
        )
        .await?;
    let login = gateway.login(USERNAME, CURRENT, Uuid::new_v4()).await?;
    let viewer = field(&login, "token")?;
    assert_eq!(
        gateway.ok(Method::GET, RULES, viewer, None).await?[0]["highThreshold"],
        next
    );
    for path in [ARCHIVE, &rule_events, &alarm_events] {
        assert_eq!(
            gateway
                .request(Method::GET, path, Some(viewer), None)
                .await?
                .0,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }

    gateway
        .ok(
            Method::PUT,
            &role_permissions,
            &admin,
            Some(json!([read, app, audit])),
        )
        .await?;
    assert_eq!(gateway.ok(Method::GET, ARCHIVE, viewer, None).await?, empty);
    assert_eq!(
        gateway.ok(Method::GET, &alarm_events, viewer, None).await?,
        json!([])
    );
    let events = gateway.ok(Method::GET, &rule_events, viewer, None).await?;
    let events = events.as_array().ok_or("missing rule events")?;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"]["previous"]["highThreshold"], high);
    assert_eq!(events[0]["event"]["next"]["highThreshold"], next);

    // Revoke app access in the active session, keeping independent quota/audit rights.
    gateway
        .ok(
            Method::PUT,
            &role_permissions,
            &admin,
            Some(json!([read, audit])),
        )
        .await?;
    assert_eq!(
        gateway
            .request(Method::GET, ARCHIVE, Some(viewer), None)
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        gateway.ok(Method::GET, &rule_events, viewer, None).await?,
        json!(events)
    );
    let scoped_events = format!("{alarm_events}?resource=northward_app_queue&appId=1");
    assert_eq!(
        gateway
            .request(Method::GET, &scoped_events, Some(viewer), None)
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}
