//! Check source provenance, fact filters and the admitted comparison view.

use super::{
    AssetSelection, ComparisonEvidenceView, ComparisonFindingView, ComparisonLocationView,
    ComparisonPageView, ComparisonReasonView, ComparisonRequest, ComparisonStatusView,
    ComparisonSummaryView,
};
use crate::management::{
    channel::Sha256Digest,
    connection::DecimalU64,
    engineering::{
        asset::{AssetInfoView, AssetSourceView, CaptureDeclarations, XmlEncodingView},
        browse::declaration::{AlternateSchema, ArrayDimensionView},
    },
    schema,
};
use chrono::DateTime;
use serde_json::json;
use std::{env, error::Error, path::Path};
use uuid::Uuid;

type Input = ComparisonRequest<String, ComparisonStatusView>;
type Evidence<'a> = ComparisonEvidenceView<'a, Vec<ArrayDimensionView<'a>>, AlternateSchema<'a>>;
type View<'a> = ComparisonPageView<'a, Vec<ComparisonFindingView<'a, Evidence<'a>>>>;

fn asset(digest: [u8; 32], source: AssetSourceView<'_>) -> AssetInfoView<'_> {
    AssetInfoView {
        digest: Sha256Digest(digest),
        size_bytes: DecimalU64(u64::MAX),
        source,
        imported_by: "engineer:37",
        created_at: DateTime::UNIX_EPOCH,
    }
}

#[test]
fn compare_matches_wire() -> Result<(), Box<dyn Error>> {
    let scl = "a0".repeat(32);
    let mms = "b1".repeat(32);
    let named = json!({
        "declaration":{"digest":scl, "server":0}, "observation":{"digest":mms, "server":1},
        "domains":["MeterLD0"], "statuses":["declared_only", "unknown"], "offset":0, "limit":3,
    });
    let tuple = json!([
        [scl, 0],
        [mms, 1],
        ["MeterLD0"],
        ["declared_only", "unknown"],
        0,
        3
    ]);
    for vector in [named.clone(), tuple] {
        let request: Input = serde_json::from_value(vector)?;
        let AssetSelection { digest, server } = request.observation;
        assert_eq!(digest, mms);
        assert_eq!(server, 1);
        assert!(matches!(
            request.statuses[..],
            [
                ComparisonStatusView::DeclaredOnly,
                ComparisonStatusView::Unknown
            ]
        ));
    }
    for (name, replacement) in [
        ("domains", json!(["Meter/LD0"])),
        ("domains", json!([])),
        ("statuses", json!(["declaredOnly"])),
        ("statuses", json!(null)),
    ] {
        let mut invalid = named.clone();
        invalid[name] = replacement;
        assert!(serde_json::from_value::<Input>(invalid).is_err());
    }
    let domains = ["MeterLD0".into()];
    let path = ["Measures".into()];
    let view: View<'_> = ComparisonPageView {
        declaration: asset(
            [0xa0; 32],
            AssetSourceView::Scl {
                profile: "2007B4",
                encoding: XmlEncodingView::Utf8,
            },
        ),
        observation: asset(
            [0xb1; 32],
            AssetSourceView::Mms {
                channel_id: 7,
                configuration_revision: DecimalU64(i64::MAX as u64),
                capture_id: Uuid::from_u128(8),
                configuration_epoch: "9007199254740993",
                association_epoch: "18446744073709551615",
                started_at: DateTime::UNIX_EPOCH,
                completed_at: DateTime::UNIX_EPOCH,
                declarations: CaptureDeclarations::Unrecorded {},
            },
        ),
        declaration_server: 0,
        observation_server: 1,
        domains: &domains,
        summary: ComparisonSummaryView {
            agreement: 0,
            conflict: 1,
            declared_only: 1,
            observed_only: 0,
            unknown: 5,
        },
        total: 1,
        total_facts: 7,
        offset: 0,
        findings: vec![ComparisonFindingView {
            location: ComparisonLocationView {
                domain: "MeterLD0",
                logical_node: Some("LLN0"),
                functional_constraint: None,
                path: &path,
                member_index: Some(0),
            },
            status: ComparisonStatusView::DeclaredOnly,
            reason: ComparisonReasonView::OrderedMembers,
            declaration: Some(ComparisonEvidenceView::DataSet { member_count: 4 }),
            observation: None,
        }],
    };
    let view = serde_json::to_value(view)?;
    assert_eq!(
        view["observation"]["source"]["configuration_epoch"],
        "9007199254740993"
    );
    assert_eq!(view["findings"][0]["location"]["member_index"], 0);
    assert_eq!(view["findings"][0]["status"], "declared_only");
    assert_eq!(view["findings"][0]["declaration"]["member_count"], 4);
    assert_eq!(view["total_facts"], 7);
    assert_eq!(view["total"], 1);
    let (mut input, mut output) = schema::roots::<Input, View<'_>>()?;
    let selection = input
        .pointer_mut("/$defs/AssetSelection")
        .ok_or("asset selection schema")?;
    schema::allow_positional(selection, &["digest", "server"], 2)?;
    schema::allow_positional(
        &mut input,
        &[
            "declaration",
            "observation",
            "domains",
            "statuses",
            "offset",
            "limit",
        ],
        6,
    )?;
    input["title"] = json!("EngineeringCompareRequest");
    output["title"] = json!("EngineeringCompareView");
    if let Some(path) = env::var_os("NG_GATEWAY_ENGINEERING_COMPARE_SCHEMA_OUTPUT") {
        schema::write(Path::new(&path), &input, &output, &view)?;
    }
    Ok(())
}
