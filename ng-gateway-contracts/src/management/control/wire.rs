//! Schema qualification of the actual control request and response types.

use super::{
    ControlBindingView, ControlCancelRequest, ControlCancellationView, ControlDetailRequest,
    ControlDetailView, ControlEventView, ControlOperationView, ControlReconcileRequest,
    SubmitControl,
};
use crate::management::schema::{self, JsonValue};
use chrono::DateTime;
use ng_gateway_models::{
    control::{
        binding::{ControlBinding, ControlFootprint},
        phase::ControlSendPhase,
        state::ControlOperationState,
    },
    generation::ConfigEpoch,
    sample::PointSample,
    value::NGValue,
};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde_json::{
    json,
    value::{self, RawValue},
    Map, Value,
};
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

fn operation<'a>(
    binding: &'a ControlBinding,
    evidence: &'a RawValue,
    target: &'a Value,
) -> ControlOperationView<'a, Value> {
    ControlOperationView {
        operation_id: OPERATION_ID,
        principal: "user:7",
        scope: "control",
        idempotency_key: "operation-7",
        client_request: evidence,
        fingerprint: [0xab; 32].into(),
        completion_fingerprint: None,
        cancellation: Some(cancellation()),
        target_snapshot: target,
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
    assert_eq!(Uuid::from(request.0), OPERATION_ID);
    assert!(serde_json::from_value::<ControlDetailRequest>(json!(Uuid::nil())).is_err());
    assert!(serde_json::from_value::<ControlDetailRequest>(json!("malformed")).is_err());
    let mut sample = PointSample::observed(
        17,
        "p-17".into(),
        NGValue::Timestamp(i64::MIN),
        DateTime::UNIX_EPOCH,
    );
    sample.origin.config_epoch = ConfigEpoch::from_raw(u64::MAX);
    let binding = binding()?;
    let evidence = json!({"originalProtocolField": 7});
    let response = serde_json::to_value(ControlDetailView {
        can_cancel: false,
        operation: operation(&binding, &value::to_raw_value(&evidence)?, &target()),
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
    let (input, output) = schema::roots::<
        ControlDetailRequest,
        ControlDetailView<'_, Vec<ControlEventView<'_>>, Value>,
    >()?;
    if let Some(directory) = env::var_os("NG_GATEWAY_CONTROL_DETAIL_SCHEMA_OUTPUT") {
        schema::write(Path::new(&directory), &input, &output, &response)?;
    }
    Ok(())
}

#[test]
fn control_cancel_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
    let body = json!({"idempotency_key":"cancel-7","expected_fingerprint":"ab".repeat(32),"reason":"Maintenance"});
    let request: ControlCancelRequest = serde_json::from_value(body.clone())?;
    assert_eq!(request.idempotency_key, "cancel-7");
    assert_eq!(request.expected_fingerprint.to_string(), "ab".repeat(32));
    assert_eq!(request.reason, "Maintenance");
    assert!(serde_json::from_value::<ControlCancelRequest>(json!({
        "idempotencyKey":"cancel-7","expectedFingerprint":"fingerprint","reason":"Maintenance"
    }))
    .is_err());
    let mut forged = body;
    forged["principal"] = json!("user:7");
    assert!(serde_json::from_value::<ControlCancelRequest>(forged).is_err());
    let positional: ControlCancelRequest =
        serde_json::from_value(json!(["cancel-7", "ab".repeat(32), "Maintenance"]))?;
    assert_eq!(positional.reason, "Maintenance");
    write_mutation::<ControlCancelRequest>(
        "NG_GATEWAY_CONTROL_CANCEL_SCHEMA_OUTPUT",
        "ControlCancelView",
        &["idempotency_key", "expected_fingerprint", "reason"],
    )
}

#[test]
fn control_reconcile_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
    let body = json!({"expected_fingerprint":"ab".repeat(32),"reason":"Checked independently","evidence":{"observed":7}});
    let request: ControlReconcileRequest = serde_json::from_value(body.clone())?;
    assert_eq!(request.expected_fingerprint.to_string(), "ab".repeat(32));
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
        serde_json::from_value(json!(["ab".repeat(32), "Checked independently", null]))?;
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
    let (mut input, mut output) = schema::roots::<R, ControlOperationView<'_, Value>>()?;
    schema::allow_positional(&mut input, fields, fields.len())?;
    output["title"] = json!(title);
    if let Some(directory) = env::var_os(variable) {
        let binding = binding()?;
        let response = serde_json::to_value(operation(
            &binding,
            &value::to_raw_value(&json!({}))?,
            &target(),
        ))?;
        assert_eq!(response["operation_id"], json!(OPERATION_ID));
        schema::write(Path::new(&directory), &input, &output, &response)?;
    }
    Ok(())
}

#[test]
fn control_submit_schema_and_wire_match() -> Result<(), Box<dyn Error>> {
    let command = json!({"operation":"action","target_id":5,"expected_channel_id":4,"expected_device_id":7,
        "expected_configuration_revision":"9007199254740993","idempotency_key":"operation-7","input":{"enabled":false,"setpoint":"18446744073709551615"}});
    let parsed: SubmitControl = serde_json::from_value(command.clone())?;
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
        assert!(serde_json::from_value::<SubmitControl>(missing).is_err());
    }
    let mut forged = command;
    forged["principal"] = json!("user:7");
    assert!(serde_json::from_value::<SubmitControl>(forged).is_err());
    let (mut input, mut output) =
        schema::roots::<SubmitControl, ControlOperationView<'_, Value>>()?;
    input["title"] = json!("ControlSubmitRequest");
    output["title"] = json!("ControlSubmitView");
    if let Some(path) = env::var_os("NG_GATEWAY_CONTROL_SUBMIT_SCHEMA_OUTPUT") {
        let binding = binding()?;
        schema::write(
            Path::new(&path),
            &input,
            &output,
            &serde_json::to_value(operation(
                &binding,
                &value::to_raw_value(&json!({}))?,
                &target(),
            ))?,
        )?;
    }
    Ok(())
}

/// JSON objects built here are closed, including optional values represented by null.
fn closed<const N: usize>(entries: [(&str, Value); N]) -> Value {
    let keys: Vec<_> = entries.iter().map(|(key, _)| *key).collect();
    let properties: Map<_, _> = entries
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    json!({"type":"object","properties":properties,"required":keys,"additionalProperties":false})
}

fn array(items: Value) -> Value {
    json!({"type":"array","items":items})
}

fn branch(kind: &str, input: Value) -> Value {
    closed([
        ("kind", json!({"type":"string","const":kind})),
        ("input", input),
    ])
}

fn scalar() -> Value {
    let field = |types: &[i16], value: Value| {
        closed([
            ("dataType", json!({"type":"integer","enum":types})),
            ("value", value),
        ])
    };
    json!({"oneOf":[
        field(&[0],json!({"type":"boolean"})),
        field(&[1,2,3,4,5,6],json!({"type":"integer"})),
        field(&[7,14,13],json!({"type":"string","pattern":"^(0|-?[1-9][0-9]*)$"})),
        field(&[8],json!({"type":"string","pattern":"^(0|[1-9][0-9]*)$"})),
        field(&[9,10],json!({"type":"number"})),
        field(&[11],json!({"type":"string"})),
        field(&[12],json!({"type":"string","pattern":"^([0-9a-f]{2})*$"}))
    ]})
}

fn method_binding(json_value: &Value) -> Value {
    let text = json!({"type":"string"});
    let boolean = json!({"type":"boolean"});
    let integer = json!({"type":"integer"});
    let natural = json!({"type":"integer","minimum":0,"maximum":u32::MAX});
    let name = || ("name", text.clone());
    let argument = closed([
        name(),
        ("type_id", text.clone()),
        (
            "data_type",
            json!({"anyOf":[{"type":"null"},{"type":"integer","minimum":0,"maximum":14}]}),
        ),
        ("value_rank", integer.clone()),
        ("dimensions", array(natural.clone())),
        ("optional", boolean.clone()),
    ]);
    let scalar_type = closed([
        ("kind", json!({"const":"scalar"})),
        (
            "data_type",
            json!({"type":"integer","minimum":0,"maximum":14}),
        ),
    ]);
    let enumeration = closed([
        ("kind", json!({"const":"enumeration"})),
        ("literals", array(closed([name(), ("value", integer)]))),
    ]);
    let structure = closed([
        ("kind", json!({"const":"structure"})),
        ("encoding_id", text.clone()),
        ("optional_fields", boolean),
        (
            "fields",
            array(closed([
                ("field", argument.clone()),
                ("max_string_length", natural.clone()),
            ])),
        ),
    ]);
    let dependency = closed([
        ("type_id", text.clone()),
        ("base_type_id", text.clone()),
        name(),
        (
            "definition",
            json!({"oneOf":[scalar_type,enumeration,structure]}),
        ),
    ]);
    let signature = closed([
        ("server_uri", text.clone()),
        ("object_id", text.clone()),
        ("declaration", text.clone()),
        ("method_id", text.clone()),
        ("inputs", array(argument.clone())),
        ("outputs", array(argument)),
        ("types", array(dependency)),
        (
            "defaults",
            array(closed([name(), ("value", json_value.clone())])),
        ),
    ]);
    let effect = json!({"oneOf":[
        closed([("kind",json!({"const":"authority"}))]),
        closed([("kind",json!({"const":"nodes"})), ("nodes",array(text))])
    ]});
    closed([
        ("signature", signature),
        ("effect", effect),
        ("output_limit", natural),
    ])
}

pub(super) fn target_schema(generator: &mut SchemaGenerator) -> Schema {
    let external = json!(generator.subschema_for::<JsonValue>());
    let integer = json!({"type":"integer","minimum":1,"maximum":i32::MAX});
    let text = json!({"type":"string"});
    let epoch =
        json!({"type":"string","pattern":"^[1-9][0-9]{0,19}$","format":"gateway-uint64-decimal"});
    let point = branch(
        "point",
        closed([
            ("pointId", integer.clone()),
            ("pointKey", text.clone()),
            ("pointName", text.clone()),
            ("logical", scalar()),
            ("wire", scalar()),
        ]),
    );
    let action = branch(
        "parameter_action",
        closed([
            ("actionId", integer.clone()),
            ("actionName", text.clone()),
            ("command", text.clone()),
            (
                "parameters",
                array(closed([
                    ("key", text.clone()),
                    ("logical", scalar()),
                    ("wire", scalar()),
                ])),
            ),
        ]),
    );
    let argument = closed([
        ("position", json!({"type":"integer","minimum":0})),
        ("key", text.clone()),
        (
            "value",
            json!({"oneOf":[
                closed([("encoding",json!({"const":"scalar"})), ("value",scalar())]),
                closed([("encoding",json!({"const":"protocol"})), ("value",external.clone())])
            ]}),
        ),
    ]);
    let method = branch(
        "method",
        closed([
            ("actionId", integer.clone()),
            ("actionName", text.clone()),
            ("command", text.clone()),
            ("binding", method_binding(&external)),
            ("arguments", array(argument)),
        ]),
    );
    let driver = closed([
        (
            "checksum",
            json!({"type":"string","pattern":"^[0-9a-f]{64}$"}),
        ),
        ("driverType", text.clone()),
        ("version", text.clone()),
        ("bootContract", text.clone()),
        ("sdkVersion", text.clone()),
        ("osType", json!({"enum":[0,1,2]})),
        ("osArch", json!({"enum":[0,1,2]})),
        ("size", json!({"type":"integer","minimum":1})),
    ]);
    let footprint = json!({"oneOf":[
        closed([("kind",json!({"const":"wholeAuthority"}))]),
        closed([("kind",json!({"const":"object"})),("key",text.clone()),("space",text.clone())]),
        closed([("kind",json!({"const":"range"})),("space",text.clone()),("start",text.clone()),("endExclusive",text.clone())])
    ]});
    let binding = closed([
        ("authorityId", text.clone()),
        ("footprints", array(footprint)),
        ("requiresTermination", json!({"type":"boolean"})),
        ("requiresRelease", json!({"type":"boolean"})),
    ]);
    let resolved = closed([
        ("channelId", integer.clone()),
        ("deviceId", integer.clone()),
        ("channelName", text.clone()),
        ("deviceName", text.clone()),
        ("driverArtifact", driver),
        (
            "association",
            closed([
                ("configEpoch", epoch.clone()),
                ("sessionEpoch", epoch.clone()),
            ]),
        ),
        (
            "protocolBinding",
            json!({"anyOf":[{"type":"null"},binding]}),
        ),
        ("target", json!({"oneOf":[point,action,method]})),
    ]);
    let proof = closed([
        ("userId", integer),
        ("sessionId", text),
        ("credentialGeneration", epoch),
    ]);
    schemars::json_schema!({
        "type":"object",
        "properties":{"format":{"const":"resolved-control.1"},"resolution":resolved,"userAuthorization":{"anyOf":[{"type":"null"},proof]}},
        "required":["format","resolution","userAuthorization"],
        "additionalProperties":false
    })
}

fn target() -> Value {
    json!({
        "format":"resolved-control.1",
        "resolution":{
            "channelId":4,"deviceId":7,"channelName":"line","deviceName":"pump",
            "driverArtifact":{"checksum":"ab".repeat(32),"driverType":"modbus","version":"1","bootContract":"native","sdkVersion":"1","osType":1,"osArch":1,"size":1},
            "association":{"configEpoch":"1","sessionEpoch":"2"},"protocolBinding":null,
            "target":{"kind":"point","input":{"pointId":5,"pointKey":"value","pointName":"Value",
                "logical":{"dataType":12,"value":"00abff"},"wire":{"dataType":12,"value":"00abff"}}}
        },
        "userAuthorization":{"userId":7,"sessionId":OPERATION_ID,"credentialGeneration":"1"}
    })
}
