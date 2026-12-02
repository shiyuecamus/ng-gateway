//! Check the original-source command and view shapes independently.

use super::{
    asset::{
        AssetInfoView, AssetPreviewView, AssetSourceView, CaptureDeclarations, NsdIdentityView,
        ServerPreviewView, XmlEncodingView,
    },
    request::{AssetPreviewQuery, AssetUploadRequest, CaptureRequest},
};
use crate::management::{channel::Sha256Digest, connection::DecimalU64, schema};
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
    let input: CaptureRequest<DecimalU64> = serde_json::from_value(json!({
        "channel_id": 3, "configuration_revision": "9223372036854775807",
        "domains": ["IEDLD0", "IED_LD1"],
    }))?;
    assert_eq!(input.configuration_revision.0, i64::MAX as u64);
    assert_eq!(input.domains, ["IEDLD0", "IED_LD1"]);
    for changed in [
        json!({"channelId":3,"configurationRevision":"1","domains":["IEDLD0"]}),
        json!({"channel_id":3,"configuration_revision":"1","domains":[]}),
        json!({"channel_id":3,"configuration_revision":"1","domains":["IED/LD0"]}),
        json!({"channel_id":3,"configuration_revision":"1","domains":["IEDLD0"],"observed":{}}),
    ] {
        assert!(serde_json::from_value::<CaptureRequest<DecimalU64>>(changed).is_err());
    }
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
    let (mut input, mut output) = schema::roots::<CaptureRequest<DecimalU64>, AssetInfoView<'_>>()?;
    schema::allow_positional(
        &mut input,
        &["channel_id", "configuration_revision", "domains"],
        3,
    )?;
    input["title"] = json!("EngineeringCaptureRequest");
    output["title"] = json!("EngineeringCaptureView");
    if let Some(path) = env::var_os("NG_GATEWAY_ENGINEERING_CAPTURE_SCHEMA_OUTPUT") {
        schema::write(Path::new(&path), &input, &output, &view)?;
    }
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
