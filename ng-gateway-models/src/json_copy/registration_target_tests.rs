//! Pure target JSON projection only; no Session, registration or control workflow.
use super::*;
use std::error::Error;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

#[test]
fn target_metadata_projection_preserves_native_replacement_and_values() -> TestResult {
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    for source in [
        serde_json::json!({}),
        serde_json::json!({"userAuthorization":null,"wide":u64::MAX,"float":-0.0,"nested":[0.1,"界\\\"",false]}),
        serde_json::json!({"userAuthorization":{"obsolete":"replaced"},"payload":"x".repeat(32*1024)}),
    ] {
        for generation in ["0", "9223372036854775807", "-1"] {
            let session_id = "00000000-0000-0000-0000-000000000007";
            let mut expected = source.clone();
            expected["userAuthorization"] = serde_json::json!({
                "userId":7, "credentialGeneration":generation, "sessionId":session_id,
            });
            let actual = to_value(
                &receiving,
                Source::RegistrationTarget {
                    snapshot: &source,
                    user_id: 7,
                    credential_generation: generation,
                    session_id,
                },
            )?;
            assert_eq!(*actual, expected);
            assert_eq!(
                serde_json::to_vec(&*actual)?,
                serde_json::to_vec(&expected)?
            );
            assert_eq!(receiving.bytes(), 0);
        }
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
    let input = Source::RegistrationTarget {
        snapshot: &source,
        user_id: 7,
        credential_generation: "9",
        session_id: "fixture-uuid-text",
    };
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
    assert_eq!(value["userAuthorization"]["credentialGeneration"], "9");
    assert!(original.used_bytes() > initial);
    drop(value);
    assert_eq!(original.used_bytes(), initial);
    Ok(())
}
