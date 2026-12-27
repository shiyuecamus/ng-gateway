//! Independent management vectors. Each fixture exercises a real directional DTO pair.
use super::*;
use crate::management::schema;
use ng_gateway_models::{
    commissioning::Acquisition,
    sample::{QualityValidity, RawQuality, SourceQuality},
};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::json;
use std::{env, error::Error, path::Path, sync::Arc};

type TestResult = Result<(), Box<dyn Error>>;
const ID: Uuid = Uuid::from_u128(39);
const REV: DecimalU64 = DecimalU64(9_007_199_254_740_993);

fn stamp() -> DraftVersionView {
    DraftVersionView {
        draft_id: ID,
        draft_rev: REV,
    }
}
fn access() -> AccessView {
    AccessView {
        channel_id: 1,
        device_id: 2,
        target_id: 17,
        operation: "point_write".into(),
        name: "Setpoint".into(),
        revision: REV,
        digest: "10".repeat(32),
        feedback: vec![json!({"point_key":"feedback","expected":{"kind":"written"}})],
        feedback_stale: false,
        applications: vec![ConsumerView {
            id: 3,
            name: "Operations".into(),
            revision: REV,
            granted: false,
        }],
    }
}

fn exercise<R: JsonSchema + DeserializeOwned, V: JsonSchema + Serialize>(
    key: &str,
    name: &str,
    command: Value,
    response: V,
) -> TestResult {
    let _: R = serde_json::from_value(command.clone())?;
    let mut forged = command.clone();
    if let Some(fields) = forged.as_object_mut() {
        fields.insert("asserted_success".into(), Value::Bool(true));
    } else {
        forged = json!({"asserted_success":true});
    }
    assert!(
        serde_json::from_value::<R>(forged).is_err(),
        "unexpected client evidence accepted"
    );
    for field in ["draft_rev", "expected_draft_rev", "revision"] {
        if command.get(field).is_some() {
            let mut numeric = command.clone();
            numeric[field] = json!(REV.0);
            assert!(serde_json::from_value::<R>(numeric).is_err());
        }
    }
    let (mut input, mut output) = schema::roots::<R, V>()?;
    input["title"] = json!(format!("{name}Request"));
    output["title"] = json!(format!("{name}View"));
    let receipt = serde_json::to_value(response)?;
    if let Some(dir) = env::var_os(key) {
        schema::write(Path::new(&dir), &input, &output, &receipt)?;
    }
    Ok(())
}

#[test]
fn options_matches_wire() -> TestResult {
    let usage = |limit: u64, used: u64| OccupancyView {
        used: DecimalU64(used),
        limit: DecimalU64(limit),
        available: DecimalU64(limit - used),
    };
    exercise::<(), OptionsView>(
        "NG_GATEWAY_COMMISSIONING_OPTIONS_SCHEMA_OUTPUT",
        "CommissioningOptions",
        json!(null),
        OptionsView {
            capacity: CapacityView {
                onboarding: usage(96, 1),
                previews: usage(32, 1),
                source_bytes: usage(1_048_576, 32768),
                original_files: usage(100, 2),
                original_bytes: usage(2_097_152, 12345),
                evidence_bytes: usage(1048576, 8192),
                history_bytes: DecimalU64(12000),
                publication_ceiling: DecimalU64(807200),
                preview_bytes: DecimalU64(4096),
                onboarding_available: DecimalU64(888832),
                edit_available: DecimalU64(901408),
                retirement_pending: false,
            },
            edit: true,
            publish: true,
            controls: false,
            observe: true,
            isolated: false,
            verify: false,
            task_seconds: 900,
            max_candidates: 250000,
            page: 64,
            max_input_bytes: DecimalU64(16777216),
            workbook: WorkbookLimits {
                file_bytes: DecimalU64(4194304),
                expanded_bytes: DecimalU64(16777216),
                entry_bytes: DecimalU64(8388608),
                cells: DecimalU64(131072),
                row_bytes: DecimalU64(8388608),
                rows: 100000,
            },
            drivers: vec![InstalledDriver {
                id: 2,
                name: "IEC".into(),
                version: "1".into(),
                protocol: "iec104".into(),
                observe: true,
                isolated: true,
                services: false,
                browse: false,
                interrogate: true,
                mms: false,
                methods: false,
            }],
            targets: Vec::new(),
        },
    )
}

#[test]
fn create_matches_wire() -> TestResult {
    exercise::<CreateDraft, DraftVersionView>(
        "NG_GATEWAY_COMMISSIONING_CREATE_SCHEMA_OUTPUT",
        "CommissioningCreate",
        json!({"request_id":"00000000-0000-0000-0000-000000000027","protocol":"opcua","devices":[]}),
        stamp(),
    )
}

#[test]
fn list_matches_wire() -> TestResult {
    exercise::<DraftListQuery, DraftListView>(
        "NG_GATEWAY_COMMISSIONING_LIST_SCHEMA_OUTPUT",
        "CommissioningList",
        json!({"scope":"editable"}),
        DraftListView {
            cursor: None,
            items: vec![DraftListItem {
                restored_from: None,
                change_id: None,
                draft_id: ID,
                draft_rev: REV,
                protocol: Protocol::Iec104,
                channel_id: None,
                device_id: None,
                name: None,
                selected: 0,
                expires_ms: REV,
            }],
        },
    )
}

#[test]
fn draft_matches_wire() -> TestResult {
    exercise::<DraftIdentity, DraftView>(
        "NG_GATEWAY_COMMISSIONING_DRAFT_SCHEMA_OUTPUT",
        "CommissioningDraft",
        json!("00000000-0000-0000-0000-000000000027"),
        DraftView {
            restored_from: None,
            task_id: None,
            engineering_source: None,
            observable: false,
            isolated_endpoint: None,
            draft_id: ID,
            draft_rev: REV,
            protocol: Protocol::Iec61850,
            channel_id: None,
            device_id: None,
            base_revision: None,
            channel: None,
            devices: Vec::new(),
            sources: vec![SourceView {
                retired: 0,
                source_id: ID,
                kind: SourceKind::Scl,
                label: "source.scd".into(),
                digest: "05".repeat(32),
                asset_digest: Some("05".repeat(32)),
                endpoint: None,
                created_ms: REV,
                entries: 1,
                complete: true,
                gaps: 0,
                reason: None,
                generation: None,
                first: None,
                last: None,
                interrogation: None,
            }],
            selected: 0,
            change_id: None,
            expires_ms: REV,
        },
    )
}

#[test]
fn update_matches_wire() -> TestResult {
    exercise::<UpdateDraft, DraftVersionView>(
        "NG_GATEWAY_COMMISSIONING_UPDATE_SCHEMA_OUTPUT",
        "CommissioningUpdate",
        json!({"expected_draft_rev":"9007199254740993","channel":null,"devices":[]}),
        stamp(),
    )
}

#[test]
fn source_matches_wire() -> TestResult {
    exercise::<AttachSource, DraftVersionView>(
        "NG_GATEWAY_COMMISSIONING_SOURCE_SCHEMA_OUTPUT",
        "CommissioningSource",
        json!({"expected_draft_rev":"9007199254740993","label":"site","asset_digest":"0505050505050505050505050505050505050505050505050505050505050505"}),
        stamp(),
    )
}

#[test]
fn entries_matches_wire() -> TestResult {
    exercise::<EntryQuery, EntryPage>(
        "NG_GATEWAY_COMMISSIONING_ENTRIES_SCHEMA_OUTPUT",
        "CommissioningEntries",
        json!({"draft_rev":"9007199254740993","source_id":"00000000-0000-0000-0000-000000000027","count":64,"purpose":"point"}),
        EntryPage {
            source_id: ID,
            draft_rev: REV,
            entries: vec![EntryView {
                assessment: Some(Assessment {
                    category: Disposition::New,
                    existing_id: None,
                    reason: "new_coordinate".into(),
                }),
                ordinal: 1,
                native_id: "1:9:1".into(),
                parent: "1".into(),
                label: "Signal".into(),
                purpose: EntryKind::Point,
                key: Some("signal".into()),
                data_type: Some(DataType::Boolean),
                unit: None,
                readable: true,
                writable: false,
                configuration: json!({"ioa":9,"typeId":1}),
                sample: Some(ObservedValue {
                    acquisition: Acquisition::Iec104 {
                        cause: 20,
                        originator: 3,
                        negative: false,
                    },
                    value: json!(false),
                    value_present: true,
                    origin: None,
                    quality: Some(SourceQuality {
                        test: Some(false),
                        validity: QualityValidity::Questionable,
                        raw: Some(RawQuality {
                            protocol: Arc::from("iec104-siq"),
                            bytes: Arc::from([0x10]),
                            bit_len: 8,
                        }),
                    }),
                    received_ms: 1_788_991_234_567,
                    source_time: None,
                }),
                unavailable: None,
                selection: None,
            }],
            cursor: Some("next".into()),
        },
    )
}

#[test]
fn select_matches_wire() -> TestResult {
    exercise::<SelectEntries, DraftVersionView>(
        "NG_GATEWAY_COMMISSIONING_SELECT_SCHEMA_OUTPUT",
        "CommissioningSelect",
        json!({"expected_draft_rev":"9007199254740993","source_id":"00000000-0000-0000-0000-000000000027","filter":{"purpose":"point"},"intent":"add","choice":{"device_ref":"A","offset":0,"unit":null,"negate":false}}),
        stamp(),
    )
}

#[test]
fn start_matches_wire() -> TestResult {
    exercise::<StartTask, TaskView>(
        "NG_GATEWAY_COMMISSIONING_START_SCHEMA_OUTPUT",
        "CommissioningStart",
        json!({"expected_draft_rev":"9007199254740993","mode":"observe","duration_secs":15}),
        TaskView {
            task_id: ID,
            draft_id: ID,
            draft_rev: REV,
            phase: "observing".into(),
            generation: None,
            expires_ms: REV,
            entries: 0,
            gaps: 0,
            source_id: None,
            detail: None,
            problem: None,
            browsed: false,
            services: false,
            directory: false,
            interrogation: false,
            mms: false,
        },
    )
}

fn publication_room() -> PublicationSpaceView {
    PublicationSpaceView {
        permanent_growth: DecimalU64(1315),
        permanent_after: DecimalU64(25639),
        projected: DecimalU64(25639),
        ceiling: DecimalU64(49152),
        onboarding_reserve: DecimalU64(8192),
        editing_reserve: DecimalU64(8192),
        remaining: DecimalU64(23513),
        shortfall: DecimalU64(0),
        fits: true,
    }
}

#[test]
fn review_matches_wire() -> TestResult {
    exercise::<ReviewDraft, ReviewView>(
        "NG_GATEWAY_COMMISSIONING_REVIEW_SCHEMA_OUTPUT",
        "CommissioningReview",
        json!({"expected_draft_rev":"9007199254740993"}),
        ReviewView {
            storage: publication_room(),
            restored_from: None,
            edited_devices: 0,
            removed_devices: 0,
            base_revision: Some(DecimalU64(4)),
            breakdown: std::collections::BTreeMap::from([
                (ComparisonClass::Added, 2),
                (ComparisonClass::Outside, 500),
            ]),
            preview_id: ID,
            draft_id: ID,
            draft_rev: REV,
            preview_digest: "12".repeat(32),
            expires_ms: REV,
            activation: "reconnect".into(),
            desired: Some(REV),
            applied: Some(DecimalU64(1)),
            channel_changed: false,
            engineering_changed: true,
            report_activation: 2,
            goose_subscriptions: 0,
            new_devices: 0,
            new_points: 2,
            new_actions: 0,
            control_targets: 1,
            changed: 0,
            retained: 500,
            removed: 0,
            unobserved: 1,
            conflict_count: 0,
            conflicts: Vec::new(),
            differences: vec![DifferenceView {
                source_id: ID,
                ordinal: 1,
                existing_id: None,
                key: "signal".into(),
                reason: "add_observed".into(),
            }],
            applications: vec![RecipientView {
                id: 3,
                name: "SCADA".into(),
                plugin: "kafka".into(),
                revision: REV,
                applied: Some(DecimalU64(7)),
                enabled: true,
                all_devices: false,
            }],
            retired_grants: 1,
            stale_feedback: 2,
            reconnect_channels: vec![1],
            can_publish: true,
        },
    )
}

#[test]
fn change_matches_wire() -> TestResult {
    exercise::<SubmitChange, ChangeView>(
        "NG_GATEWAY_COMMISSIONING_CHANGE_SCHEMA_OUTPUT",
        "CommissioningChange",
        json!({"draft_id":"00000000-0000-0000-0000-000000000027","draft_rev":"9007199254740993","change_id":"00000000-0000-0000-0000-000000000027","preview_id":"00000000-0000-0000-0000-000000000027","preview_digest":"1212121212121212121212121212121212121212121212121212121212121212","confirmed_reconnect_channels":[1]}),
        ChangeView {
            evidence: EvidenceAccess::Samples,
            change_id: ID,
            draft_id: ID,
            draft_rev: REV,
            committed_ms: REV,
            channels: vec![ChannelOutcome {
                channel_id: 1,
                target_revision: REV,
                desired: Some(REV),
                applied: Some(DecimalU64(1)),
                state: Some("failed".into()),
                diagnostic: Some("peer unavailable".into()),
                verification: None,
            }],
        },
    )
}

#[test]
fn grant_matches_wire() -> TestResult {
    exercise::<GrantChange, AccessView>(
        "NG_GATEWAY_COMMISSIONING_GRANT_SCHEMA_OUTPUT",
        "CommissioningGrant",
        json!({"channel_id":1,"device_id":2,"operation":"point_write","target_id":17,"expected_digest":"1010101010101010101010101010101010101010101010101010101010101010","applications":[],"feedback":[],"reason":"Lab withdrawal"}),
        access(),
    )
}

#[test]
fn access_matches_wire() -> TestResult {
    exercise::<ControlAddress, AccessView>(
        "NG_GATEWAY_COMMISSIONING_ACCESS_SCHEMA_OUTPUT",
        "CommissioningAccess",
        json!({"channel_id":1,"device_id":2,"operation":"point_write","target_id":17}),
        access(),
    )
}

#[test]
fn recheck_matches_wire() -> TestResult {
    exercise::<StartVerification, VerificationStarted>(
        "NG_GATEWAY_COMMISSIONING_RECHECK_SCHEMA_OUTPUT",
        "CommissioningRecheck",
        json!({"channel_id":1,"revision":"9007199254740993","points":[10,11],"applications":[3]}),
        VerificationStarted { run_id: ID },
    )
}

#[test]
fn verification_matches_wire() -> TestResult {
    exercise::<VerificationQuery, VerificationPage>(
        "NG_GATEWAY_COMMISSIONING_VERIFICATION_SCHEMA_OUTPUT",
        "CommissioningVerification",
        json!({"point_id":17,"app_id":3,"limit":1}),
        VerificationPage {
            summary: VerificationSummary {
                run_id: ID,
                change_id: ID,
                channel_id: 1,
                revision: REV,
                attempt: DecimalU64(1),
                boot_id: ID,
                predecessor: None,
                started_ms: REV,
                deadline_ms: REV,
                finished_ms: None,
                state: VerificationState::Active,
                activated: true,
                expected: 2,
                observed: 1,
                qualified: 0,
                gaps: DecimalU64(0),
            },
            applications: vec![3],
            rows: vec![VerificationMember {
                point_id: 17,
                device_id: 2,
                key: "pressure".into(),
                source: Some(SourceLocation {
                    source_id: ID,
                    ordinal: 8,
                }),
                first_qualified: false,
                first: Some(serde_json::value::to_raw_value(&json!({"value":false}))?),
                subsequent_qualified: None,
                outputs: vec![DeliveryView {
                    app_id: 3,
                    kind: EvidenceKind::Delivery,
                    field: "pressure".into(),
                    observed_ms: REV,
                    original: serde_json::value::to_raw_value(&json!({"topic":"measures"}))?,
                }],
                more_outputs: false,
            }],
            next: None,
        },
    )
}

#[test]
fn inspect_matches_wire() -> TestResult {
    exercise::<InspectDelivery, InspectionView>(
        "NG_GATEWAY_COMMISSIONING_INSPECT_SCHEMA_OUTPUT",
        "CommissioningInspect",
        json!({"check_id":"00000000-0000-0000-0000-000000000027","delivery_id":"00000000-0000-0000-0000-000000000027","app_id":3,"point_id":17}),
        InspectionView {
            check_id: ID,
            delivery_id: ID,
            run_id: ID,
            point_id: 17,
            app_id: 3,
            reader: None,
            finding: Finding::Unconfigured,
            observed_sha256: None,
            receipt_sha256: "ab".repeat(32),
            finished_ms: REV.0.to_string(),
        },
    )
}

#[test]
fn workbook_matches_wire() -> TestResult {
    exercise::<AttachWorkbook, DraftVersionView>(
        "NG_GATEWAY_COMMISSIONING_WORKBOOK_SCHEMA_OUTPUT",
        "CommissioningWorkbook",
        json!({"expected_draft_rev":"9007199254740993","label":"Plant 2"}),
        stamp(),
    )
}

#[test]
fn comparison_matches_wire() -> TestResult {
    exercise::<ComparisonQuery, ComparisonPage>(
        "NG_GATEWAY_COMMISSIONING_COMPARISON_SCHEMA_OUTPUT",
        "CommissioningComparison",
        json!({"draft_rev":"9007199254740993","category":"changed","preview_id":"00000000-0000-0000-0000-000000000027"}),
        ComparisonPage {
            preview_id: ID,
            draft_rev: REV,
            category: ComparisonClass::Changed,
            total: 1,
            start: 0,
            cursor: None,
            items: vec![ComparisonEntry {
                overlaps: Vec::new(),
                kind: "point".into(),
                reason: "field_override".into(),
                key: "power".into(),
                device_id: Some(2),
                existing_id: Some(3),
                proposed_id: Some(3),
                previous: None,
                source: Some(SourceLocation {
                    source_id: ID,
                    ordinal: 4,
                }),
                base: None,
                adopted: None,
                current: Some(serde_json::value::to_raw_value(&json!({"name":"old"}))?),
                offered: None,
                proposed: Some(serde_json::value::to_raw_value(&json!({"name":"new"}))?),
                choice: None,
            }],
        },
    )
}

#[test]
fn inventory_matches_wire() -> TestResult {
    exercise::<InventoryRequest, InventoryView>(
        "NG_GATEWAY_COMMISSIONING_INVENTORY_SCHEMA_OUTPUT",
        "CommissioningInventory",
        json!({"expected_draft_rev":"9007199254740993","source_id":"00000000-0000-0000-0000-000000000027","device_ref":"rtu"}),
        InventoryView {
            inventory_id: Uuid::from_u128(43),
            source_id: ID,
            draft_rev: REV,
            installed_revision: Some(DecimalU64(3)),
            unseen: 2,
            counts: std::collections::BTreeMap::from([
                (Disposition::New, 2),
                (Disposition::Same, 500),
            ]),
            expires_ms: REV,
        },
    )
}

#[test]
fn versions_match_wire() -> TestResult {
    exercise::<VersionsQuery, VersionsView>(
        "NG_GATEWAY_COMMISSIONING_VERSIONS_SCHEMA_OUTPUT",
        "CommissioningVersions",
        json!({"head":"9007199254740993","before":"42"}),
        VersionsView {
            channel_id: 1,
            head: REV,
            applied: Some(REV),
            before: None,
            versions: vec![VersionView {
                revision: DecimalU64(41),
                content_sha256: "ab".repeat(32),
                created_ms: REV,
                restored_from: Some(DecimalU64(39)),
                change_id: Some(ID),
                bytes: 1048576,
            }],
        },
    )
}

pub(in crate::management) fn edit_review() -> EditReviewView {
    let counts = || EditCounts {
        added: 1,
        changed: 1,
        removed: 0,
        retained: 500,
    };
    EditReviewView {
        storage: publication_room(),
        draft_id: ID,
        draft_rev: DecimalU64(1),
        preview_id: Uuid::from_u128(43),
        preview_digest: "f0".repeat(32),
        expires_ms: DecimalU64(2_000_000_000_000),
        channels: vec![EditedChannel {
            channel_id: 1,
            name: "Station".into(),
            expected: Some(REV),
            applied: Some(REV),
            target: DecimalU64(REV.0 + 1),
            activation: EditActivation::Reconnect,
            verification_points: 1,
            devices: counts(),
            points: counts(),
            actions: counts(),
        }],
        control_targets: 2,
        retired_grants: 1,
        stale_feedback: 1,
        applications: vec![29],
        reconnect_channels: vec![1],
    }
}

#[test]
fn edit_matches_wire() -> TestResult {
    exercise::<EditQuery, EditReviewView>(
        "NG_GATEWAY_COMMISSIONING_EDIT_SCHEMA_OUTPUT",
        "CommissioningEdit",
        json!({"request_id":ID,"expected":"1@9007199254740993"}),
        edit_review(),
    )
}
