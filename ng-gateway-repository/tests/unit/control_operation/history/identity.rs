//! Body-free recovery after durable registration on the real installed schema.

use super::{ControlError, SqliteControlOperations};
use crate::registration_database::{database, limits, operation, request};
use ng_gateway_test_support::sqlite::control_registration;
use std::error::Error;

#[tokio::test]
async fn body_free_recovery_returns_only_the_authenticated_principals_original_intent(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    assert!(fixture.directory().path().join("control.db").is_file());
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let mut original = request("lost-response", "physical-original");
    original.scope = "control".into();
    let registered = operation(
        fixture
            .installed
            .control_operations()
            .register(
                control_registration(&original, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let recovered = SqliteControlOperations::find_by_identity(
        &db,
        &original.principal,
        &original.scope,
        &original.idempotency_key,
        &limits(),
        &receiving,
    )
    .await?
    .ok_or("lost original intent")?;
    assert_eq!(recovered.operation_id, registered.operation_id);
    assert_eq!(recovered.client_request, original.client_request);
    assert!(SqliteControlOperations::find_by_identity(
        &db,
        "user:another",
        &original.scope,
        &original.idempotency_key,
        &limits(),
        &receiving,
    )
    .await?
    .is_none());
    assert!(SqliteControlOperations::find_by_identity(
        &db,
        &original.principal,
        "different-scope",
        &original.idempotency_key,
        &limits(),
        &receiving,
    )
    .await?
    .is_none());
    for (principal, scope, key) in [
        ("", "control", "key"),
        ("user:42", " ", "key"),
        ("user:42", "control", "\n"),
    ] {
        let result = match key.parse() {
            Ok(checked) => SqliteControlOperations::find_by_identity(
                &db,
                principal,
                scope,
                &checked,
                &limits(),
                &receiving,
            )
            .await
            .map(|_| ()),
            Err(_) => {
                super::received_identity_validation(principal, scope, key, &limits(), &receiving)
            }
        };
        assert!(matches!(result, Err(ControlError::InvalidInput(_))));
    }
    db.close().await?;
    fixture.close().await?;
    Ok(())
}
