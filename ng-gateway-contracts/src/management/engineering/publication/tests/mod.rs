//! Exercise the four actual publication directions with canonical request and response vectors.

use schemars::JsonSchema;
mod native_payload;

use self::native_payload::{IedContract, NativeDigest, SourceSelection};
use super::{
    mapping::{AcquisitionView, MappedDeviceView, MappedPointView, PublicationMappingView},
    request::{
        ContractChannel, PublicationAcquisition, PublicationChannel, PublicationRequest,
        PublicationTarget, WorksheetQuery,
    },
    view::{PublicationPreviewView, PublicationRecordView, RemovedEntityView, WorksheetView},
};
use crate::management::{
    channel::{
        ChannelConfigurationView, ChannelConnectionPolicyView, ChannelPublicationView, Sha256Digest,
    },
    commissioning::DraftChannelView,
    connection::{ConfigurationStateView, DecimalU64, RetryPolicyView},
    engineering::{
        browse::location::BrowseComponent,
        publication::mapping::{
            goose::{
                Device, MappedSourceView, MappingRequest as GooseMappingRequest, Point,
                Source as GooseSource,
            },
            mms::{
                FieldTarget, MappedReportView, MappingPreviewView, MappingPurpose, MappingRequest,
                PointMapping, ReportMapping, ReportPointMapping,
            },
        },
    },
    schema,
};
use chrono::DateTime;
use serde_json::{json, Value};
use std::{env, error::Error, path::Path};

type Component = BrowseComponent<String, Vec<u32>>;
type Field = FieldTarget<Vec<Component>>;
type Mms = MappingRequest<PointMapping<i16, MappingPurpose<Field>>, ReportMapping>;
type Goose = GooseMappingRequest<Device, GooseSource<String, SourceSelection>, Point<i16>>;
type Input = PublicationRequest<
    PublicationTarget<DecimalU64>,
    PublicationChannel<i16, i16>,
    PublicationAcquisition<Mms, Goose, IedContract>,
>;
type Report<'a> = MappedReportView<'a, Vec<ReportPointMapping>>;
type Source =
    MappedSourceView<GooseSource<String, SourceSelection>, IedContract, Vec<NativeDigest>>;
type MmsPreview<'a> =
    MappingPreviewView<'a, Vec<MappedDeviceView<'a>>, Vec<MappedPointView<'a>>, Vec<Report<'a>>>;
type Mapping<'a> = PublicationMappingView<
    Vec<MappedDeviceView<'a>>,
    Vec<MappedPointView<'a>>,
    AcquisitionView<'a, Vec<Report<'a>>, Vec<Source>>,
>;
type Preview<'a> = PublicationPreviewView<'a, Mapping<'a>, Vec<RemovedEntityView<'a>>, IedContract>;

const REVISION: &str = "9223372036854775807";

fn mms_request() -> Value {
    let target = json!({
        "functional_constraint":"CO","domain":"IEDLD0","logical_node":"CSWI1",
        "path":[{"name":"Pos","indices":[]}],
    });
    json!({
        "server":0,"access_point":"AP1",
        "points":[{
            "name":"Position","key":"position","type":1,"unit":null,
            "purpose":{"kind":"control", "target":target,"policy":{
                "expected_control_model":2,"origin_category":3,"origin_identifier_hex":"01",
                "synchronism_check":false,"interlocking_check":true,"test":false,
                "sbo_class":"operate_once","selection_timeout_ms":"18446744073709551615",
                "termination_timeout_ms":null,
            }},
        }],
        "reports":[],
    })
}

fn goose_request() -> Value {
    json!({
        "devices":[{"domain":"IEDLD0","name":"Meter"}],
        "sources":[{
            "id":"events","selection":{
                "namespaces":{"rules":"iec71Edition2","presenceRules":"tr9010Edition1",
                    "data":[],"services":[]},
                "declaration":{"digest":"01".repeat(32),"server":0},
                "observation":{"digest":"02".repeat(32),"server":0},
                "domain":"IEDLD0","control":"events","accessPoint":"AP1","subnetwork":"bus",
            },
            "publisher":[2,0,0,0,0,1],"tag":{"kind":"tagged","identifier":0,"priority":4},
            "traffic_domain":"normal","tal_multiplier":2,"expiry_offset_ms":50,
            "max_tal_ms":10_000,"recovery_confirmations":2,
        }],
        "points":[{
            "source_index":0,"name":"Position","key":"position","type":1,"unit":null,
            "value":{"member_index":0,"path":["state",0]},"quality":null,"source_time":null,
        }],
    })
}

fn contract_payload() -> Value {
    let digest = "08".repeat(32);
    json!({
        "manufacturer":"Meter Manufacturer","model":null,"firmware":null,"domains":["IEDLD0"],
        "documents":[{"digest":digest,"roles":["pics"],"label":"Source declarations","locator":null}],
        "parts":[{"part":"acsi72","edition":{"major":2,"amendment":1},
            "publication":"IEC 61850-7-2:2010/AMD1:2020","sources":[digest]}],
        "substitution":[{"support":"supported","source":digest,"locator":"p. 7",
            "objects":[{"domain":"IEDLD0","logicalNode":"CSWI1","path":[{"name":"Pos","indices":[0]}]}]}],
    })
}

fn proposal(acquisition: Value) -> Value {
    json!({
        "target":{"kind":"extend","channel_id":9,"base_revision":REVISION},
        "channel":{
            "name":"Meter","driver_id":3,"status":0,"period":null,"report_type":0,
            "connection_policy":{"read_timeout_ms":"18446744073709551615","backoff":{}},
            "connection_config":{"protocol":"mms","transport":{"kind":"tcp","host":"127.0.0.1","port":102}},
        },
        "acquisition":acquisition,
    })
}

fn configuration(state: ConfigurationStateView) -> ChannelConfigurationView<&'static str> {
    ChannelConfigurationView {
        channel_id: 9,
        desired_revision: REVISION,
        applied_revision: Some("9223372036854775806"),
        state,
        last_error: Some("driver initialization refused"),
        updated_at: DateTime::UNIX_EPOCH,
    }
}

fn publication() -> ChannelPublicationView<&'static str> {
    ChannelPublicationView {
        channel_id: 9,
        desired_revision: REVISION,
        base_revision: Some("9223372036854775806"),
        source_digest: Sha256Digest([1; 32]),
        preview_digest: Sha256Digest([2; 32]),
        published_by: "user:3",
        created_at: DateTime::UNIX_EPOCH,
    }
}

fn device() -> MappedDeviceView<'static> {
    MappedDeviceView {
        declared_instance: Some("LD0"),
        domain: "IEDLD0",
    }
}

fn point(driver_config: &Value) -> MappedPointView<'_> {
    MappedPointView {
        device_index: 0,
        name: "Position",
        key: "position",
        r#type: 1,
        unit: None,
        data_type: 5,
        access_mode: 0,
        driver_config,
    }
}

fn position_def(
    root: &mut Value,
    name: &str,
    positions: &[&str],
    minimum: usize,
) -> Result<(), Box<dyn Error>> {
    let definition = root
        .pointer_mut(&format!("/$defs/{name}"))
        .ok_or_else(|| format!("missing publication schema definition {name}"))?;
    schema::allow_positional(definition, positions, minimum)
}

fn mms_positions(root: &mut Value) -> Result<(), Box<dyn Error>> {
    position_def(root, "BrowseComponent", &["name", "indices"], 2)?;
    position_def(
        root,
        "FieldTarget",
        &["functional_constraint", "domain", "logical_node", "path"],
        4,
    )?;
    position_def(
        root,
        "PointMapping",
        &["name", "key", "type", "unit", "purpose"],
        5,
    )?;
    position_def(
        root,
        "ControlPolicy",
        &[
            "expected_control_model",
            "origin_category",
            "origin_identifier_hex",
            "synchronism_check",
            "interlocking_check",
            "test",
            "sbo_class",
            "selection_timeout_ms",
            "termination_timeout_ms",
        ],
        9,
    )?;
    position_def(
        root,
        "ReportPointMapping",
        &[
            "point_index",
            "value_member",
            "quality_member",
            "time_member",
        ],
        4,
    )?;
    position_def(
        root,
        "ReportMapping",
        &[
            "domain",
            "logical_node",
            "report_name",
            "report_id",
            "reservation",
            "points",
        ],
        6,
    )
}

fn proposal_positions(root: &mut Value) -> Result<(), Box<dyn Error>> {
    mms_positions(root)?;
    position_def(
        root,
        "MmsMappingRequest",
        &["server", "access_point", "points", "reports"],
        4,
    )?;
    position_def(
        root,
        "GooseMappingRequest",
        &["devices", "sources", "points"],
        3,
    )?;
    position_def(root, "Device", &["domain", "name"], 2)?;
    position_def(root, "Field", &["member_index", "path"], 2)?;
    position_def(
        root,
        "Point",
        &[
            "source_index",
            "name",
            "key",
            "type",
            "unit",
            "value",
            "quality",
            "source_time",
        ],
        8,
    )?;
    position_def(
        root,
        "Source",
        &[
            "id",
            "selection",
            "publisher",
            "tag",
            "traffic_domain",
            "tal_multiplier",
            "expiry_offset_ms",
            "max_tal_ms",
            "recovery_confirmations",
        ],
        9,
    )?;
    position_def(
        root,
        "PublicationChannel",
        &[
            "name",
            "driver_id",
            "status",
            "period",
            "report_type",
            "connection_policy",
            "connection_config",
        ],
        7,
    )
}

fn declarations<R: JsonSchema, V: JsonSchema>(
    operation: &str,
    title: &str,
    value: &Value,
    define: impl FnOnce(&mut Value) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let (mut input, mut output) = schema::roots::<R, V>()?;
    define(&mut input)?;
    input["title"] = json!(format!("{title}Request"));
    output["title"] = json!(format!("{title}View"));
    if let Some(path) = env::var_os(format!("NG_GATEWAY_ENGINEERING_{operation}_SCHEMA_OUTPUT")) {
        schema::write(Path::new(&path), &input, &output, value)?;
    }
    Ok(())
}

#[test]
fn mapping_matches_wire() -> Result<(), Box<dyn Error>> {
    let mut input = mms_request();
    let parsed: Mms = serde_json::from_value(input.clone())?;
    let MappingPurpose::Control { policy, .. } = &parsed.points[0].purpose else {
        return Err("expected a control mapping".into());
    };
    assert_eq!(policy.selection_timeout_ms, Some(DecimalU64(u64::MAX)));
    input["points"][0]["purpose"]["policy"]["selection_timeout_ms"] = json!(u64::MAX);
    assert!(serde_json::from_value::<Mms>(input).is_err());
    let payload = json!({"purpose":{"kind":"read"}});
    let view: MmsPreview<'_> = MappingPreviewView {
        digest: Sha256Digest([1; 32]),
        server: 0,
        access_point: Some("AP1"),
        devices: vec![device()],
        points: vec![point(&payload)],
        reports: vec![],
    };
    let view = serde_json::to_value(view)?;
    assert_eq!(view["points"][0]["device_index"], 0);
    assert_eq!(view["points"][0]["driver_config"], payload);
    declarations::<Mms, MmsPreview<'_>>("MAPPING", "EngineeringMapping", &view, |input| {
        mms_positions(input)?;
        schema::allow_positional(input, &["server", "access_point", "points", "reports"], 4)
    })
}

#[test]
fn publication_matches_wire() -> Result<(), Box<dyn Error>> {
    let input =
        proposal(json!({"protocol":"mms","mapping":mms_request(),"contract":contract_payload()}));
    let parsed: Input = serde_json::from_value(input.clone())?;
    assert!(matches!(
        parsed.target,
        PublicationTarget::Extend { channel_id: 9, .. }
    ));
    let mut malformed = input.clone();
    malformed["target"] = json!({"kind":"create","channel_id":9});
    assert!(serde_json::from_value::<Input>(malformed).is_err());
    let mut goose_input = proposal(json!({"protocol":"goose","mapping":goose_request()}));
    goose_input["channel"]["connection_config"] = json!({"protocol":"goose"});
    let parsed: Input = serde_json::from_value(goose_input)?;
    let PublicationAcquisition::Goose { mapping } = parsed.acquisition else {
        return Err("expected GOOSE mapping".into());
    };
    assert_eq!(mapping.sources[0].publisher, [2, 0, 0, 0, 0, 1]);
    let payload = json!({"purpose":{"kind":"read"}});
    let preview: Preview<'_> = PublicationPreviewView {
        preview_digest: Sha256Digest([2; 32]),
        current_configuration: Some(configuration(ConfigurationStateView::Active)),
        mapping: PublicationMappingView {
            digest: Sha256Digest([1; 32]),
            devices: vec![device()],
            points: vec![point(&payload)],
            acquisition: AcquisitionView::Mms {
                server: 0,
                access_point: Some("AP1"),
                reports: vec![],
            },
        },
        device_ids: &[Some(11)],
        point_ids: &[None],
        removed: vec![],
        contract: Some(serde_json::from_value(contract_payload())?),
    };
    let view = serde_json::to_value(preview)?;
    assert_eq!(view["current_configuration"]["desired_revision"], REVISION);
    assert_eq!(view["device_ids"], json!([11]));
    assert_eq!(view["point_ids"], json!([null]));
    declarations::<Input, Preview<'_>>("PUBLICATION", "EngineeringPublication", &view, |input| {
        proposal_positions(input)?;
        schema::allow_positional(input, &["target", "channel", "acquisition"], 3)
    })
}

#[test]
fn current_contract_matches_wire() -> Result<(), Box<dyn Error>> {
    let path: ContractChannel = serde_json::from_value(json!({"channel_id":9}))?;
    assert_eq!(path.channel_id, 9);
    assert!(serde_json::from_value::<ContractChannel>(json!({"channelId":9})).is_err());
    let record = PublicationRecordView {
        publication: publication(),
        contract: serde_json::from_value::<IedContract>(contract_payload())?,
    };
    let view = serde_json::to_value(record)?;
    assert_eq!(view["publication"]["desired_revision"], REVISION);
    assert_eq!(
        view["contract"]["substitution"][0]["objects"][0]["path"][0]["indices"],
        json!([0])
    );
    declarations::<ContractChannel, Option<PublicationRecordView<'_, IedContract>>>(
        "CONTRACT",
        "EngineeringContract",
        &view,
        |_| Ok(()),
    )
}

#[test]
fn worksheet_matches_wire() -> Result<(), Box<dyn Error>> {
    type Acquisition = PublicationAcquisition<Mms, Goose, IedContract>;
    for origin in ["installed", "draft"] {
        serde_json::from_value::<WorksheetQuery>(json!({"origin":origin}))?;
    }
    assert!(serde_json::from_value::<WorksheetQuery>(json!({"origin":"observed"})).is_err());
    let request = json!({"protocol":"mms","contract":contract_payload(),"mapping":mms_request()});
    let view = WorksheetView {
        asset_digest: Sha256Digest([2; 32]),
        channel: DraftChannelView {
            name: "Meter".to_owned(),
            driver_id: 3,
            collection_type: 1,
            period: Some(1000),
            report_type: 0,
            status: 1,
            driver_config: json!({"protocol":"mms","transport":{"kind":"tcp","host":"127.0.0.1","port":102}}),
            connection_policy: ChannelConnectionPolicyView {
                connect_timeout_ms: DecimalU64(5000),
                read_timeout_ms: DecimalU64(10000),
                write_timeout_ms: DecimalU64(5000),
                backoff: RetryPolicyView {
                    max_attempts: None,
                    initial_interval_ms: DecimalU64(250),
                    max_interval_ms: DecimalU64(3000),
                    randomization_factor: 0.1,
                    multiplier: 2.0,
                    max_elapsed_time_ms: None,
                },
            },
        },
        acquisition: serde_json::from_value::<Acquisition>(request.clone())?,
    };
    let view = serde_json::to_value(view)?;
    assert_eq!(view["acquisition"], request);
    let multicast = json!({"protocol":"goose","mapping":goose_request()});
    let restored = serde_json::to_value(serde_json::from_value::<Acquisition>(multicast.clone())?)?;
    assert_eq!(restored, multicast);
    declarations::<WorksheetQuery, WorksheetView<Acquisition>>(
        "WORKSHEET",
        "EngineeringWorksheet",
        &view,
        |_| Ok(()),
    )
}
