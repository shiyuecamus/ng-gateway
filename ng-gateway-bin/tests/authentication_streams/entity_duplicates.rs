//! Duplicate contact checks run before the original identity transaction.

use super::{GatewayProcess, TestResult};
use reqwest::{Method, StatusCode};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_duplicate_write_recovers() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    let owner = json!({
        "username": "duplicate_contact_owner",
        "nickname": "Contact owner",
        "password": "Fixture contact owner password 123",
        "phone": "+12025550111",
        "email": "duplicate-contact-owner@example.test",
    });
    gateway
        .ok(Method::POST, "/user", &admin, Some(owner.clone()))
        .await?;
    let users = gateway.ok(Method::GET, "/user/list", &admin, None).await?;
    let id = users
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["username"] == owner["username"]))
        .and_then(|row| row["id"].as_i64())
        .ok_or("created contact owner is missing")?;

    let duplicate = json!({
        "error": "Bad Request",
        "message": "BadRequest: `duplicate entity for username, email, or phone`",
    });
    for field in ["username", "email", "phone"] {
        let mut conflict = json!({
            "username": "duplicate_contact_retry",
            "nickname": "Contact retry",
            "password": "Fixture contact retry password 123",
        });
        conflict[field] = owner[field].clone();
        assert_eq!(
            gateway
                .request(Method::POST, "/user", Some(&admin), Some(conflict))
                .await?,
            (StatusCode::BAD_REQUEST, duplicate.clone()),
            "duplicate {field}"
        );
    }
    assert_eq!(
        gateway.ok(Method::GET, "/user/list", &admin, None).await?,
        users
    );

    let retained = json!({
        "id": id,
        "nickname": "Retained own contact",
        "phone": owner["phone"],
        "email": owner["email"],
    });
    gateway
        .ok(Method::PUT, "/user", &admin, Some(retained.clone()))
        .await?;
    let detail = format!("/user/detail/{id}");
    let after = gateway.ok(Method::GET, &detail, &admin, None).await?;
    assert_eq!(after["nickname"], retained["nickname"]);
    assert_eq!(after["phone"], retained["phone"]);
    assert_eq!(after["email"], retained["email"]);

    let absent_id = i32::MAX;
    let absent_target = json!({
        "id": absent_id,
        "nickname": "Absent target",
        "email": owner["email"],
    });
    let (status, response) = gateway
        .request(Method::PUT, "/user", Some(&admin), Some(absent_target))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(response, duplicate);
    assert_eq!(gateway.ok(Method::GET, &detail, &admin, None).await?, after);

    let retry = json!({
        "username": "duplicate_contact_retry",
        "nickname": "Contact retry",
        "password": "Fixture contact retry password 123",
        "email": "duplicate-contact-retry@example.test",
    });
    gateway
        .ok(Method::POST, "/user", &admin, Some(retry))
        .await?;
    let users = gateway.ok(Method::GET, "/user/list", &admin, None).await?;
    let retry_id = users
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["username"] == "duplicate_contact_retry")
        })
        .and_then(|row| row["id"].as_i64())
        .ok_or("corrected retry did not create a user")?;
    let retry_detail = format!("/user/detail/{retry_id}");
    let original_retry = gateway.ok(Method::GET, &retry_detail, &admin, None).await?;
    let taken_contact = json!({
        "id": retry_id,
        "nickname": "Should not be written",
        "email": owner["email"],
    });
    assert_eq!(
        gateway
            .request(Method::PUT, "/user", Some(&admin), Some(taken_contact))
            .await?,
        (StatusCode::BAD_REQUEST, duplicate)
    );
    assert_eq!(
        gateway.ok(Method::GET, &retry_detail, &admin, None).await?,
        original_retry
    );

    gateway
        .ok(
            Method::PUT,
            "/user",
            &admin,
            Some(json!({"id": id, "nickname": "Clear and preserve", "phone": null})),
        )
        .await?;
    let cleared = gateway.ok(Method::GET, &detail, &admin, None).await?;
    assert!(cleared["phone"].is_null());
    assert_eq!(cleared["email"], owner["email"]);

    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}
