//! Pure target JSON projection only; no Session, registration or control workflow.
use super::*;
use crate::{
    authentication::ControlRegistrationSession,
    domain::control::target::{RegisteredTarget, UserAuthorization},
};
use std::error::Error;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

#[test]
fn target_metadata_projection_preserves_native_replacement_and_values() -> TestResult {
    let session_id = Uuid::from_u128(7);
    for generation in [0, i64::MAX, -1, 9] {
        let proof = UserAuthorization::try_from(ControlRegistrationSession {
            user_id: 7,
            credential_generation: generation,
            session_id,
        });
        if generation <= 0 {
            assert!(proof.is_err());
            continue;
        }
        let proof = proof?;
        assert_eq!(
            serde_json::to_value(proof)?,
            serde_json::json!({
                "userId":7, "credentialGeneration":generation.to_string(), "sessionId":session_id
            })
        );
        assert_eq!(
            serde_json::from_str::<UserAuthorization>(&serde_json::to_string(&proof)?)?,
            proof
        );
    }
    for stale in [
        serde_json::json!({}),
        serde_json::json!({"userAuthorization":null,"wide":u64::MAX,"float":-0.0,"nested":[0.1,"界",false]}),
        serde_json::json!({"userAuthorization":{"obsolete":"replaced"},"payload":"x".repeat(32*1024)}),
    ] {
        assert!(serde_json::from_value::<RegisteredTarget>(stale).is_err());
    }
    Ok(())
}

#[test]
fn target_projection_refuses_recovers_and_keeps_the_last_actual_value_owner() -> TestResult {
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let initial = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let stable = original.used_bytes();
    let source = serde_json::json!({"payload":"中".repeat(4096)});
    let input = Source::Value(&source);
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("pressure")?;
    assert!(matches!(
        to_value(&receiving, input),
        Err(CopyError::Capacity)
    ));
    drop(pressure);
    for _ in 0..3 {
        let value = to_value(&receiving, input)?;
        assert_eq!(value["payload"], source["payload"]);
        assert!(original.used_bytes() > stable);
        drop(value);
        assert_eq!(original.used_bytes(), stable);
    }
    let value = to_value(&receiving, input)?;
    drop(receiving);
    assert_eq!(value["payload"], source["payload"]);
    assert!(original.used_bytes() > initial);
    drop(value);
    assert_eq!(original.used_bytes(), initial);
    Ok(())
}
