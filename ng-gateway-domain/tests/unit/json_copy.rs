//! Pure native JSON and original-domain ownership regressions for Control copies.
//! No database, route, authority, Session, or protocol execution is performed.

use super::*;
use crate::domain::control::ControlVerificationState;
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    control::{binding::PhysicalAuthorityId, state::ControlOperationState},
    identity::BindingRevision,
};
use serde_json::json;
use std::error::Error;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

#[test]
fn control_json_copies_match_native_clone_envelopes_and_formatted_route() -> TestResult {
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    // Native serde_json emits escaped string segments separately. Quoted keys,
    // DEL, slash/quote pairs and punctuation inside strings exercise that stream.
    let source = json!({
        "key\\\"\u{7f}": "界\\\"[,]:\u{7f}\n\u{0}tail",
        "arrays": [[], {}, null, true, 18446744073709551615_u64, -17, 1.25],
        "nested": {"empty": "", "punctuation": "[,:]\\\\\""},
    });
    let expected = source.clone();
    let copied = copy_value(&receiving, &source)?;
    assert_eq!(*copied, expected);
    let encoded = to_string(&receiving, &copied)?;
    assert_eq!(*encoded, serde_json::to_string(&source)?);
    assert!(encoded.retained().bytes() >= encoded.capacity());
    drop(encoded);
    drop(copied);

    let outcomes = [
        ControlOutcome::ServiceAccepted { response: None },
        ControlOutcome::ProtocolSucceeded {
            evidence: source.clone(),
            response: Some(Value::Null),
        },
        ControlOutcome::Indeterminate {
            reason: "escaped \"reason\" \\ \u{7f}".into(),
            evidence: Some(json!([{}, [], "界"])),
        },
    ];
    for outcome in outcomes {
        let expected = json!({"driverCompletion": &outcome});
        let copied = field(&receiving, "driverCompletion", Source::Outcome(&outcome))?;
        assert_eq!(*copied, expected);
        drop(copied);
    }

    let absent_response: Option<Value> = None;
    let response_null = Value::Null;
    let expected = json!({"termination": &source, "response": absent_response});
    let copied = fields(
        &receiving,
        &[
            ("termination", Source::Value(&source)),
            ("response", Source::Value(&response_null)),
        ],
    )?;
    assert_eq!(*copied, expected);
    drop(copied);

    let cancel = json!({"accepted": true, "text": "cancel\\\"\u{7f}"});
    let state = ControlOperationState::ProtocolSucceeded;
    let expected = json!({"cancel": &cancel, "operateResultState": state});
    let copied = fields(
        &receiving,
        &[
            ("cancel", Source::Value(&cancel)),
            ("operateResultState", Source::State(&state)),
        ],
    )?;
    assert_eq!(*copied, expected);
    drop(copied);

    let replaced = json!({"discarded": "first\\\"\u{7f}"});
    let last_value = json!([{}, [], "last 界\\\""]);
    let expected = json!({"sameKey": &replaced, "sameKey": &last_value});
    let copied = fields(
        &receiving,
        &[
            ("sameKey", Source::Value(&replaced)),
            ("sameKey", Source::Value(&last_value)),
        ],
    )?;
    assert_eq!(*copied, expected);
    assert_eq!(copied["sameKey"], last_value);
    assert_eq!(
        copied
            .as_object()
            .ok_or("native envelope is not an object")?
            .len(),
        1
    );
    drop(copied);

    let time =
        DateTime::parse_from_rfc3339("2026-10-31T12:34:56.123456789+00:00")?.with_timezone(&Utc);
    assert!(BindingRevision::try_from(u64::MAX).is_err());
    let route = ControlRouteBinding {
        authority_id: PhysicalAuthorityId::try_from(Uuid::from_u128(7))?,
        channel_id: 1.try_into()?,
        device_id: 7.try_into()?,
        revision: i64::MAX.try_into()?,
        authority_revision: Some(9_i64.try_into()?),
        state: ControlVerificationState::Unverified,
        route_snapshot: source,
        configuration_fingerprint: "a".repeat(64).parse()?,
        verified_by: Some("operator\\\"\u{7f}".into()),
        verified_at: Some(time),
        verification_evidence: Some(json!({"empty": []})),
        updated_at: time,
    };
    let expected = serde_json::to_value(&route)?;
    let copied = to_value(&receiving, Source::Route(&route))?;
    assert_eq!(*copied, expected);
    assert_eq!(copied["revision"], i64::MAX.to_string());
    assert_eq!(copied["configurationFingerprint"], "a".repeat(64));
    assert_eq!(copied["channelId"], 1);
    assert_eq!(copied["deviceId"], 7);
    assert_eq!(copied["authorityRevision"], "9");
    drop(copied);
    assert_eq!(
        receiving.bytes(),
        0,
        "successful temporary copies do not accumulate in the caller receipt"
    );
    drop(receiving);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn control_json_copy_refusal_recovers_and_transfer_consume_keep_original_responsibility(
) -> TestResult {
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let caller_live = original.used_bytes();
    let source = Value::String("界\\\"\u{7f}".repeat(2048));
    let pressure = original
        .reserve(
            original
                .limit()
                .checked_sub(caller_live)
                .ok_or("fixture counter overflow")?,
        )
        .ok_or("fixture pressure admission")?;
    assert!(matches!(
        copy_value(&receiving, &source),
        Err(CopyError::Capacity)
    ));
    assert!(matches!(
        field(&receiving, "driverCompletion", Source::Value(&source)),
        Err(CopyError::Capacity)
    ));
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);
    assert_eq!(original.used_bytes(), caller_live);

    let envelope = field(&receiving, "driverCompletion", Source::Value(&source))?;
    assert_eq!(*envelope, json!({"driverCompletion": &source}));
    drop(envelope);
    assert_eq!(original.used_bytes(), caller_live);
    let copied = copy_value(&receiving, &source)?;
    assert_eq!(*copied, source);
    assert!(copied.retained().is_admitted_by(&original));
    let actual_capacity = match &*copied {
        Value::String(text) => text.capacity(),
        _ => return Err("string copy changed its native Value variant".into()),
    };
    assert!(copied.retained().bytes() >= actual_capacity);
    let encoded = to_string(&receiving, &copied)?;
    assert_eq!(*encoded, serde_json::to_string(&source)?);
    assert!(encoded.retained().is_admitted_by(&original));
    assert!(encoded.retained().bytes() >= encoded.capacity());
    drop(encoded);

    let transferred = copied.transfer(&receiving)?;
    assert_eq!(transferred, source);
    assert!(receiving.is_admitted_by(&original));
    assert!(receiving.bytes() >= actual_capacity);
    let after_transfer = original.used_bytes();
    let temporary = copy_value(&receiving, &source)?;
    let consumed = temporary
        .consume(|value| async {
            let capacity = match &value {
                Value::String(text) => text.capacity(),
                _ => return Err("consume changed native Value shape".into()),
            };
            assert!(original.used_bytes() >= after_transfer + capacity);
            let length = value.as_str().ok_or("string copy absent")?.len();
            drop(value);
            Ok::<_, Box<dyn Error + Send + Sync>>(length)
        })
        .await?;
    assert_eq!(
        consumed,
        source.as_str().ok_or("source string absent")?.len()
    );
    assert_eq!(original.used_bytes(), after_transfer);

    let alias = receiving.clone();
    let last = alias.clone();
    drop(receiving);
    drop(alias);
    assert!(last.bytes() >= actual_capacity);
    assert!(original.used_bytes() >= baseline + actual_capacity);
    assert_eq!(transferred, source);
    drop(transferred);
    drop(last);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
