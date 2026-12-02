use super::{
    AppQueueChangeRequest, AppQueueChangeView, AppQueueEditView, AppQueueOwnerView,
    AppQueuePatchView, AppQueuePhaseView, AppQueueReceiptView, DecimalU64, DropPolicy,
};
use crate::management::schema;
use ng_gateway_models::change::Patch;
use serde_json::{json, Value};
use std::{env, error::Error, path::Path};
use uuid::Uuid;

#[test]
fn schema_matches_wire() -> Result<(), Box<dyn Error>> {
    let request_id = Uuid::from_u128(1);
    let request: AppQueueChangeRequest = serde_json::from_value(json!({
        "request_id": request_id,
        "edit": {
            "expected_revision": "9007199254740993",
            "patch": {
                "capacity": "0",
                "drop_policy": 0,
                "latest_max_bytes": "18446744073709551615",
                "buffer_enabled": false
            }
        }
    }))?;
    assert_eq!(request.request_id, request_id);
    assert_eq!(
        request.edit.expected_revision,
        DecimalU64(9_007_199_254_740_993)
    );
    assert_eq!(request.edit.patch.capacity, Patch::Set(DecimalU64(0)));
    assert_eq!(
        request.edit.patch.drop_policy,
        Patch::Set(DropPolicy::Discard)
    );
    assert_eq!(
        request.edit.patch.latest_max_bytes,
        Patch::Set(DecimalU64(u64::MAX))
    );
    assert_eq!(request.edit.patch.buffer_enabled, Patch::Set(false));
    assert_eq!(request.edit.patch.reply_max_bytes, Patch::Keep);

    let valid_edit = || json!({ "expected_revision": "1", "patch": { "capacity": "2" } });
    for invalid in [
        json!({ "requestId": request_id, "edit": valid_edit() }),
        json!({ "request_id": request_id, "edit": { "expectedRevision": "1", "patch": {} } }),
        json!({ "request_id": request_id, "edit": { "expected_revision": "1", "patch": { "replyMaxBytes": "2" } } }),
        json!({ "request_id": request_id, "edit": { "expected_revision": "1", "patch": { "capacity": null } } }),
        json!({ "request_id": request_id, "edit": { "expected_revision": "1", "patch": { "drop_policy": 2 } } }),
        json!({ "request_id": request_id, "edit": valid_edit(), "running": null }),
        json!(["00000000-0000-0000-0000-000000000001", valid_edit()]),
        json!({ "request_id": "not-a-uuid", "edit": valid_edit() }),
        json!({ "request_id": request_id, "edit": ["1", {}] }),
        json!({ "request_id": request_id, "edit": { "expected_revision": "1", "patch": ["1"] } }),
    ] {
        assert!(
            serde_json::from_value::<AppQueueChangeRequest>(invalid.clone()).is_err(),
            "{invalid}"
        );
    }
    for invalid in [
        json!(0),
        json!("-1"),
        json!("01"),
        json!("+1"),
        json!(""),
        json!("18446744073709551616"),
        Value::Null,
    ] {
        assert!(
            serde_json::from_value::<DecimalU64>(invalid.clone()).is_err(),
            "{invalid}"
        );
    }

    let response = serde_json::to_value(AppQueueChangeView {
        receipt: AppQueueReceiptView {
            operation_id: Uuid::from_u128(2),
            request_id,
            app_id: 7,
            edit: AppQueueEditView {
                expected_revision: DecimalU64(9_007_199_254_740_993),
                patch: AppQueuePatchView {
                    capacity: Some(DecimalU64(0)),
                    drop_policy: Some(DropPolicy::Discard),
                    block_duration: None,
                    buffer_enabled: Some(false),
                    buffer_capacity: None,
                    buffer_expire_ms: None,
                    latest_capacity: None,
                    latest_max_bytes: Some(DecimalU64(u64::MAX)),
                    delivery_max_in_flight: None,
                    delivery_max_payload_bytes: None,
                    delivery_timeout_ms: None,
                    delivery_retry_ms: None,
                    reply_capacity: None,
                    reply_max_bytes: None,
                    reply_max_in_flight: None,
                },
            },
            desired_revision: DecimalU64(9_007_199_254_740_994),
            phase: AppQueuePhaseView::Applied,
            applied_owner_id: Some(Uuid::from_u128(3)),
            created_at_ms: DecimalU64(9_007_199_254_740_992),
            updated_at_ms: DecimalU64(9_007_199_254_740_993),
        },
        running: Some(AppQueueOwnerView {
            owner_id: Uuid::from_u128(3),
            policy_revision: DecimalU64(9_007_199_254_740_994),
        }),
    })?;
    assert_eq!(
        response["receipt"]["edit"]["patch"]["latest_max_bytes"],
        "18446744073709551615"
    );
    assert_eq!(
        response["receipt"]["edit"]["patch"]["reply_capacity"],
        Value::Null
    );
    assert_eq!(response["running"]["policy_revision"], "9007199254740994");

    let (input, output) = schema::roots::<AppQueueChangeRequest, AppQueueChangeView>()?;
    assert_eq!(input["additionalProperties"], false);
    assert_eq!(output["additionalProperties"], false);
    if let Some(directory) = env::var_os("NG_GATEWAY_APP_QUEUE_CHANGE_SCHEMA_OUTPUT") {
        schema::write(Path::new(&directory), &input, &output, &response)?;
    }
    Ok(())
}
