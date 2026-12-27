//! Check the original-source command and view shapes independently.

use super::{
    asset::{
        AssetInfoView, AssetPreviewView, AssetSourceView, CaptureDeclarations, NsdIdentityView,
        ServerPreviewView, XmlEncodingView,
    },
    request::{AssetPreviewQuery, AssetUploadRequest},
};
use crate::management::{
    channel::Sha256Digest,
    commissioning::{TaskOperation, TaskView},
    connection::DecimalU64,
    schema,
};
use chrono::DateTime;
use serde_json::json;
use std::{env, error::Error, path::Path};
use uuid::Uuid;

fn asset(source: AssetSourceView<'_>) -> AssetInfoView<'_> {
    AssetInfoView {
        digest: Sha256Digest([0xa1; 32]),
        size_bytes: DecimalU64(u64::MAX),
        source,
        imported_by: "engineer:37",
        created_at: DateTime::UNIX_EPOCH,
    }
}

#[test]
fn capture_matches_wire() -> Result<(), Box<dyn Error>> {
    let id = Uuid::from_u128(7);
    let body = json!({"draft_id":id,"expected_draft_rev":"9223372036854775807","operation":"mms","domains":["IEDLD0","IED_LD1"]});
    let input: TaskOperation = serde_json::from_value(body.clone())?;
    assert_eq!(input.expected_draft_rev.0, i64::MAX as u64);
    assert_eq!(input.domains, ["IEDLD0", "IED_LD1"]);
    for bad in [json!([]), json!(["IED/LD0"]), json!(vec!["LD"; 257])] {
        let mut invalid = body.clone();
        invalid["domains"] = bad;
        assert!(serde_json::from_value::<TaskOperation>(invalid).is_err());
    }
    for field in [
        "observed",
        "configuration_revision",
        "channel_id",
        "request",
        "service",
    ] {
        let mut invalid = body.clone();
        invalid[field] = json!("invalid");
        assert!(serde_json::from_value::<TaskOperation>(invalid).is_err());
    }
    let task = TaskView {
        task_id: Uuid::from_u128(9),
        draft_id: id,
        draft_rev: DecimalU64(8),
        phase: "reading".into(),
        generation: Some("9007199254740993".into()),
        expires_ms: DecimalU64(1798200000000),
        entries: 1,
        gaps: 0,
        source_id: None,
        detail: None,
        problem: None,
        browsed: false,
        services: true,
        directory: false,
        interrogation: false,
        mms: true,
    };
    let view = serde_json::to_value(task)?;
    let (mut input, mut output) = schema::roots::<TaskOperation, TaskView>()?;
    schema::allow_positional(
        &mut input,
        &[
            "draft_id",
            "expected_draft_rev",
            "operation",
            "parent",
            "ca",
            "qualifier",
            "domains",
        ],
        6,
    )?;
    input["title"] = json!("CommissioningOperationRequest");
    output["title"] = json!("CommissioningOperationView");
    if let Some(path) = env::var_os("NG_GATEWAY_COMMISSIONING_OPERATION_SCHEMA_OUTPUT") {
        schema::write(Path::new(&path), &input, &output, &view)?;
    }
    Ok(())
}

#[test]
fn capture_provenance_is_independent_of_the_acquisition_command() -> Result<(), Box<dyn Error>> {
    let now = DateTime::UNIX_EPOCH;
    let view = serde_json::to_value(asset(AssetSourceView::Mms {
        channel_id: 3,
        configuration_revision: DecimalU64(i64::MAX as u64),
        capture_id: Uuid::from_u128(7),
        configuration_epoch: "9007199254740993",
        association_epoch: "18446744073709551615",
        started_at: now,
        completed_at: now,
        declarations: CaptureDeclarations::Published {
            snapshot_digest: Sha256Digest([0x32; 32]),
        },
    }))?;
    assert_eq!(
        view["source"]["configuration_revision"],
        "9223372036854775807"
    );
    assert_eq!(view["source"]["association_epoch"], u64::MAX.to_string());

    let draft = serde_json::to_value(asset(AssetSourceView::DraftMms {
        draft_id: Uuid::from_u128(9),
        draft_revision: DecimalU64(7),
        endpoint: "127.0.0.1:1102".into(),
        driver_sha256: Sha256Digest([7; 32]),
        capture_id: Uuid::from_u128(8),
        configuration_epoch: "7",
        association_epoch: "11",
        started_at: now,
        completed_at: now,
    }))?;
    assert_eq!(draft["source"]["kind"], "draft_mms");
    assert!(
        draft["source"].get("channel_id").is_none()
            && draft["source"].get("declarations").is_none()
    );
    Ok(())
}

#[test]
fn commit_matches_wire() -> Result<(), Box<dyn Error>> {
    assert_eq!(AssetUploadRequest::<Vec<u8>>::FIELD, "file");
    let sources = [
        AssetSourceView::Document {},
        AssetSourceView::Scl {
            profile: "2007B4",
            encoding: XmlEncodingView::Utf16Le,
        },
        AssetSourceView::Nsd {
            schema: "2017B6",
            identity: NsdIdentityView::Data {
                namespace: "IEC 61850-7-4",
                namespace_type: Some("basic"),
                version: 2,
                revision: 'A',
                release: 1,
                publication_stage: "IS",
            },
            encoding: XmlEncodingView::Utf8,
        },
    ];
    let output_vectors = sources
        .into_iter()
        .map(|source| serde_json::to_value(asset(source)))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(output_vectors[0]["source"], json!({"kind":"document"}));
    assert_eq!(output_vectors[1]["size_bytes"], u64::MAX.to_string());
    assert_eq!(
        output_vectors[2]["source"]["identity"]["namespace_type"],
        "basic"
    );
    let (mut input, mut output) =
        schema::roots::<AssetUploadRequest<Vec<u8>>, AssetInfoView<'_>>()?;
    input["title"] = json!("EngineeringCommitRequest");
    output["title"] = json!("EngineeringCommitView");
    if let Some(path) = env::var_os("NG_GATEWAY_ENGINEERING_COMMIT_SCHEMA_OUTPUT") {
        schema::write(Path::new(&path), &input, &output, &json!(output_vectors))?;
    }
    Ok(())
}

#[test]
fn preview_matches_wire() -> Result<(), Box<dyn Error>> {
    let query: AssetPreviewQuery = serde_json::from_value(json!({"limit": 16}))?;
    assert_eq!(query.offset, 0);
    assert_eq!(query.limit, Some(16));
    let preview = AssetPreviewView {
        asset: asset(AssetSourceView::Scl {
            profile: "2007B4",
            encoding: XmlEncodingView::Utf8,
        }),
        total_servers: 2,
        offset: 1,
        servers: vec![ServerPreviewView {
            index: 1,
            ied_name: Some("Meter"),
            access_point_count: 2,
            logical_device_count: 3,
            logical_node_count: 4,
            report_count: 5,
            goose_count: 6,
        }],
    };
    let view = serde_json::to_value(preview)?;
    assert_eq!(view["servers"][0]["ied_name"], "Meter");
    assert_eq!(view["asset"]["size_bytes"], u64::MAX.to_string());
    let (mut input, mut output) =
        schema::roots::<AssetPreviewQuery, AssetPreviewView<'_, Vec<ServerPreviewView<'_>>>>()?;
    input["title"] = json!("EngineeringPreviewRequest");
    output["title"] = json!("EngineeringPreviewView");
    if let Some(path) = env::var_os("NG_GATEWAY_ENGINEERING_PREVIEW_SCHEMA_OUTPUT") {
        schema::write(Path::new(&path), &input, &output, &view)?;
    }
    Ok(())
}
