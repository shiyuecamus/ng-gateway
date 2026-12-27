//! Schema qualification of the actual control request and response types.

use super::{
    ControlBindingView, ControlCancelRequest, ControlCancellationView, ControlDetailRequest,
    ControlDetailView, ControlEventView, ControlOperationView, ControlReconcileRequest,
};
use crate::management::schema;
use chrono::DateTime;
use ng_gateway_models::{
    control::{
        binding::{ControlBinding, ControlFootprint},
        phase::ControlSendPhase,
        state::ControlOperationState,
    },
    sample::PointSample,
    value::NGValue,
};
use schemars::JsonSchema;
use serde_json::{json, Value};
use std::{env, error::Error, path::Path};
use uuid::Uuid;

const OPERATION_ID: Uuid = Uuid::from_u128(2);
const EXACT_REVISION: u64 = 9_007_199_254_740_993;

fn binding() -> Result<ControlBinding, Box<dyn Error>> {
    Ok(ControlBinding {
        authority_id: Uuid::from_u128(1).try_into()?,
        footprints: vec![ControlFootprint::Range {
            space: "test".into(),
            start: 0,
            end_exclusive: EXACT_REVISION,
        }],
        requires_termination: true,
        requires_release: false,
    })
}

fn cancellation() -> ControlCancellationView<'static> {
    ControlCancellationView {
        request_id: Uuid::from_u128(3),
        principal: "user:7",
        idempotency_key: "cancel-7",
        reason: "Maintenance",
        requested_at: DateTime::UNIX_EPOCH,
    }
}

fn operation<'a>(binding: &'a ControlBinding, evidence: &'a Value) -> ControlOperationView<'a> {
    ControlOperationView {
        operation_id: OPERATION_ID,
        principal: "user:7",
        scope: "control",
        idempotency_key: "operation-7",
        client_request: evidence,
        fingerprint: "retained-fingerprint",
        completion_fingerprint: None,
        cancellation: Some(cancellation()),
        target_snapshot: &Value::Null,
        channel_id: 4,
        device_id: 7,
        authority_binding_revision: EXACT_REVISION,
        binding: ControlBindingView::from(binding),
        configuration_revision: u64::MAX,
        deadline: DateTime::UNIX_EPOCH,
        state: ControlOperationState::Selected,
        phase: Some(ControlSendPhase::SelectWithValue),
        phase_mask: 8,
        event_count: 1,
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
    }
}

#[test]
fn control_detail_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
    let request: ControlDetailRequest = serde_json::from_value(json!(OPERATION_ID))?;
    assert_eq!(request.0, OPERATION_ID);
    assert!(serde_json::from_value::<ControlDetailRequest>(json!("malformed")).is_err());
    let mut sample = PointSample::observed(
        17,
        "p-17".into(),
        NGValue::Timestamp(i64::MIN),
        DateTime::UNIX_EPOCH,
    );
    sample.origin.config_epoch = Some(u64::MAX);
    let binding = binding()?;
    let evidence = json!({"originalProtocolField": 7});
    let response = serde_json::to_value(ControlDetailView {
        can_cancel: false,
        operation: operation(&binding, &evidence),
        events: [ControlEventView {
            operation_id: OPERATION_ID,
            sequence: 1,
            completion_fingerprint: None,
            cancellation: Some(cancellation()),
            previous_state: None,
            state: ControlOperationState::Selected,
            phase: Some(ControlSendPhase::SelectWithValue),
            actor: Some("user:7"),
            reason: "Maintenance",
            evidence: Some(&evidence),
            recorded_at: DateTime::UNIX_EPOCH,
        }],
        current_observation: Some(&sample),
        feedback: Vec::new(),
    })?;
    assert_eq!(response["operation"]["operation_id"], json!(OPERATION_ID));
    assert_eq!(
        response["operation"]["authority_binding_revision"],
        "9007199254740993"
    );
    assert_eq!(
        response["operation"]["configuration_revision"],
        "18446744073709551615"
    );
    assert_eq!(
        response["operation"]["binding"]["footprints"][0]["end_exclusive"],
        "9007199254740993"
    );
    assert_eq!(response["operation"]["client_request"], evidence);
    assert_eq!(response["operation"]["phase"], "selectWithValue");
    assert_eq!(response["events"][0]["sequence"], "1");
    assert_eq!(response["events"][0]["evidence"], evidence);
    assert_eq!(
        response["events"][0]["cancellation"]["idempotency_key"],
        "cancel-7"
    );
    assert_eq!(
        response["current_observation"]["value"],
        "-9223372036854775808"
    );
    assert_eq!(
        response["current_observation"]["origin"]["config_epoch"],
        "18446744073709551615"
    );
    assert_eq!(response["current_observation"]["source_time"], Value::Null);
    assert_eq!(
        response["current_observation"]["data_time"]["origin"],
        "gatewayReceived"
    );
    assert!(response.get("currentObservation").is_none());
    let (input, output) =
        schema::roots::<ControlDetailRequest, ControlDetailView<'_, Vec<ControlEventView<'_>>>>()?;
    if let Some(directory) = env::var_os("NG_GATEWAY_CONTROL_DETAIL_SCHEMA_OUTPUT") {
        schema::write(Path::new(&directory), &input, &output, &response)?;
    }
    Ok(())
}

#[test]
fn control_cancel_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
    let body = json!({"idempotency_key":"cancel-7","expected_fingerprint":"fingerprint","reason":"Maintenance"});
    let request: ControlCancelRequest = serde_json::from_value(body.clone())?;
    assert_eq!(request.idempotency_key, "cancel-7");
    assert_eq!(request.expected_fingerprint, "fingerprint");
    assert_eq!(request.reason, "Maintenance");
    assert!(serde_json::from_value::<ControlCancelRequest>(json!({
        "idempotencyKey":"cancel-7","expectedFingerprint":"fingerprint","reason":"Maintenance"
    }))
    .is_err());
    let mut forged = body;
    forged["principal"] = json!("user:7");
    assert!(serde_json::from_value::<ControlCancelRequest>(forged).is_err());
    let positional: ControlCancelRequest =
        serde_json::from_value(json!(["cancel-7", "fingerprint", "Maintenance"]))?;
    assert_eq!(positional.reason, "Maintenance");
    write_mutation::<ControlCancelRequest>(
        "NG_GATEWAY_CONTROL_CANCEL_SCHEMA_OUTPUT",
        "ControlCancelView",
        &["idempotency_key", "expected_fingerprint", "reason"],
    )
}

#[test]
fn control_reconcile_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
    let body = json!({"expected_fingerprint":"fingerprint","reason":"Checked independently","evidence":{"observed":7}});
    let request: ControlReconcileRequest = serde_json::from_value(body.clone())?;
    assert_eq!(request.expected_fingerprint, "fingerprint");
    assert_eq!(request.reason, "Checked independently");
    assert_eq!(request.evidence, json!({"observed":7}));
    let mut forged = body;
    forged["state"] = json!("protocolSucceeded");
    assert!(serde_json::from_value::<ControlReconcileRequest>(forged).is_err());
    assert!(serde_json::from_value::<ControlReconcileRequest>(json!({
        "expectedFingerprint":"fingerprint","reason":"Checked independently","evidence":null
    }))
    .is_err());
    let positional: ControlReconcileRequest =
        serde_json::from_value(json!(["fingerprint", "Checked independently", null]))?;
    assert_eq!(positional.evidence, Value::Null);
    write_mutation::<ControlReconcileRequest>(
        "NG_GATEWAY_CONTROL_RECONCILE_SCHEMA_OUTPUT",
        "ControlReconcileView",
        &["expected_fingerprint", "reason", "evidence"],
    )
}

fn write_mutation<R: JsonSchema>(
    variable: &str,
    title: &str,
    fields: &[&str],
) -> Result<(), Box<dyn Error>> {
    let (mut input, mut output) = schema::roots::<R, ControlOperationView<'_>>()?;
    schema::allow_positional(&mut input, fields, fields.len())?;
    output["title"] = json!(title);
    if let Some(directory) = env::var_os(variable) {
        let binding = binding()?;
        let response = serde_json::to_value(operation(&binding, &Value::Null))?;
        assert_eq!(response["operation_id"], json!(OPERATION_ID));
        schema::write(Path::new(&directory), &input, &output, &response)?;
    }
    Ok(())
}

#[test]
fn control_submit_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
    let command = json!({"operation":"action","target_id":5,"expected_channel_id":4,"expected_device_id":7,
        "expected_configuration_revision":"9007199254740993","idempotency_key":"operation-7","input":{"enabled":false,"setpoint":"18446744073709551615"}});
    let parsed: super::SubmitControl = serde_json::from_value(command.clone())?;
    assert_eq!(parsed.input["enabled"], false);
    assert_eq!(
        parsed.expected_configuration_revision,
        EXACT_REVISION.to_string()
    );
    for field in [
        "target_id",
        "operation",
        "input",
        "expected_channel_id",
        "expected_device_id",
        "expected_configuration_revision",
        "idempotency_key",
    ] {
        let mut missing = command.clone();
        missing
            .as_object_mut()
            .ok_or("object expected")?
            .remove(field);
        assert!(serde_json::from_value::<super::SubmitControl>(missing).is_err());
    }
    let mut forged = command;
    forged["principal"] = json!("user:7");
    assert!(serde_json::from_value::<super::SubmitControl>(forged).is_err());
    let (mut input, mut output) =
        schema::roots::<super::SubmitControl, ControlOperationView<'_>>()?;
    input["title"] = json!("ControlSubmitRequest");
    output["title"] = json!("ControlSubmitView");
    if let Some(path) = env::var_os("NG_GATEWAY_CONTROL_SUBMIT_SCHEMA_OUTPUT") {
        let binding = binding()?;
        schema::write(
            Path::new(&path),
            &input,
            &output,
            &serde_json::to_value(operation(&binding, &Value::Null))?,
        )?;
    }
    Ok(())
}
