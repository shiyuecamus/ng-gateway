//! Independent declaration shapes for the three commissioning owners.

use super::{same_declaration, Owner, Prior};
use crate::{
    domain::commissioning::{
        candidate::{Intent, Selection},
        publication::{ChangeId, Confirmation, PreviewId, Rejection, ReviewBinding, ReviewDigest},
        DraftVersion,
    },
    enums::common::AccessMode,
};
use ng_gateway_models::{
    commissioning::{Entry, EntryKind, Protocol, ReviewReason},
    control::method::ActionTarget,
    value::data_type::DataType,
};
use ng_gateway_sdk::southward::commissioning::opcua_method_identity;
use serde_json::{json, Value};
use std::error::Error;
use uuid::Uuid;

fn choice(access: Option<AccessMode>) -> Selection {
    Selection {
        device_ref: "plant".into(),
        intent: Intent::Add,
        reconciled: None,
        name: None,
        key: None,
        data_type: None,
        access,
        unit: None,
        scale: None,
        offset: None,
        negate: None,
        write_binding: None,
        feedback: vec![],
        applications: vec![],
    }
}
fn signal(parent: &str, address: &str, configuration: Value) -> Entry {
    Entry {
        native_id: address.into(),
        parent: parent.into(),
        label: "Tank".into(),
        purpose: EntryKind::Point,
        key: Some("tank".into()),
        data_type: Some(DataType::Boolean),
        unit: None,
        readable: true,
        writable: false,
        configuration,
        sample: None,
        unavailable: None,
    }
}

#[test]
fn read_coordinates_do_not_grant_a_command_and_a_rebind_never_inherits_it() {
    let owner = Owner {
        protocol: Protocol::Iec104,
        parent: "4660",
        server: None,
        isolated: false,
    };
    let raw = json!({"ioa":600,"typeId":1});
    let command = json!({"ioa":730,"typeId":45,"controlMode":"selectBeforeOperate"});
    let entry = signal("4660", "4660:600:1", raw.clone());
    let input = owner.signal(&entry).expect("legal monitor").signal;
    let mut request = choice(Some(AccessMode::ReadWrite));
    assert!(matches!(
        input.bind(&request, None, false),
        Err(ReviewReason::ExplicitCommandRequired)
    ));
    request.write_binding = Some(command.clone());
    let grant = input.bind(&request, None, false).expect("explicit command");
    assert_eq!(
        grant.configuration,
        json!({"ioa":600,"typeId":1,"write":command})
    );
    assert_eq!(entry.configuration, raw);
    request.intent = Intent::Associate { point_id: 25 };
    assert!(request.validate().is_err());
    assert!(matches!(
        input.bind(&request, None, false),
        Err(ReviewReason::RebindRequiresANewSeparateControlConfirmation)
    ));
    request.access = None;
    request.write_binding = None;
    let replaced = json!({"ioa":599,"typeId":1,"write":command});
    let result = input
        .bind(
            &request,
            Some(Prior {
                access: AccessMode::ReadWrite,
                configuration: &replaced,
            }),
            false,
        )
        .expect("read association");
    assert_eq!(result.access, AccessMode::Read);
    assert_eq!(result.configuration, raw);
    assert!(matches!(
        owner.signal(&signal("4661", "4661:600:1", raw)),
        Err(ReviewReason::DifferentStation)
    ));
    let mut forged = entry.clone();
    forged.configuration["ioa"] = json!(16777216);
    assert!(matches!(
        owner.signal(&forged),
        Err(ReviewReason::CoordinateMismatch)
    ));
}

#[test]
fn mms_reimport_preserves_only_the_existing_writer_and_checks_its_logical_device() {
    let owner = Owner {
        protocol: Protocol::Iec61850,
        parent: "PLANT",
        server: None,
        isolated: false,
    };
    let read = json!({"objectReference":"PLANT/GGIO1.Ind1.stVal","functionalConstraint":"ST","qualityPath":["q"]});
    let write = json!({"objectReference":"PLANT/GGIO1.Param.setVal","functionalConstraint":"SP"});
    let entry = signal(
        "PLANT",
        r#"["PLANT/GGIO1.Ind1.stVal","ST",[]]"#,
        json!({"kind":"read","configuration":read}),
    );
    let input = owner.signal(&entry).expect("legal MMS read").signal;
    let prior = json!({"kind":"readWrite","configuration":{"read":read,"write":write}});
    let original = || {
        Some(Prior {
            access: AccessMode::ReadWrite,
            configuration: &prior,
        })
    };
    let existing = input
        .bind(&choice(None), original(), true)
        .expect("retain separate writer");
    assert_eq!(existing.access, AccessMode::ReadWrite);
    assert_eq!(existing.configuration, prior);
    let removed = input
        .bind(&choice(Some(AccessMode::Read)), original(), false)
        .expect("explicit read-only");
    assert_eq!(removed.configuration, entry.configuration);
    let mut actual = choice(Some(AccessMode::ReadWrite));
    actual.write_binding = Some(json!({"kind":"parameterWrite","configuration":write}));
    assert_eq!(
        input
            .bind(&actual, None, false)
            .expect("explicit parameter")
            .configuration,
        prior
    );
    actual.write_binding = Some(json!({"kind":"parameterWrite","configuration":{
        "objectReference":"OTHER/GGIO1.Param.setVal","functionalConstraint":"SP"
    }}));
    assert!(matches!(
        input.bind(&actual, None, false),
        Err(ReviewReason::DifferentLogicalDevice)
    ));
    let mut nested = entry.clone();
    nested.configuration = prior;
    nested.configuration["configuration"]["write"]["objectReference"] =
        json!("OTHER/GGIO1.Param.setVal");
    assert!(matches!(
        owner.signal(&nested),
        Err(ReviewReason::DifferentLogicalDevice)
    ));
}

#[test]
fn ua_membership_and_rank_require_the_same_identity_and_real_effective_permissions() {
    let owner = Owner {
        protocol: Protocol::OpcUa,
        parent: "",
        server: Some("urn:server"),
        isolated: true,
    };
    let id = "nsu=urn:unit;s=Tank";
    let mut variable = signal(
        "nsu=urn:unit;s=Group",
        id,
        json!({"nodeId":id,"serverUri":"urn:server",
        "accessLevel":3,"userAccessLevel":1,"typeId":"i=1","valueRank":-1,"dimensions":null}),
    );
    let input = owner.signal(&variable).expect("read-only variable").signal;
    assert!(matches!(
        input.bind(&choice(Some(AccessMode::ReadWrite)), None, false),
        Err(ReviewReason::UnsupportedWriteAccess)
    ));
    let mut other = variable.clone();
    other.configuration["dimensions"] = json!([3]);
    assert_eq!(
        same_declaration(Protocol::OpcUa, &variable, &other),
        Ok(false)
    );
    other = variable.clone();
    other.configuration["nodeId"] = json!("nsu=urn:other;s=Tank");
    assert!(matches!(
        owner.signal(&other),
        Err(ReviewReason::CoordinateMismatch)
    ));
    variable.writable = true;
    assert!(matches!(
        owner.signal(&variable),
        Err(ReviewReason::AccessChanged)
    ));
    variable.configuration["userAccessLevel"] = json!(3);
    let input = owner.signal(&variable).expect("granted variable").signal;
    assert_eq!(
        input
            .bind(&choice(Some(AccessMode::ReadWrite)), None, false)
            .expect("write-enabled variable")
            .configuration,
        json!({"nodeId":id})
    );
}

#[test]
fn method_requires_the_native_owner_order_and_current_permission() {
    let server = "urn:station";
    let object = "nsu=urn:unit;s=Tank";
    let method = "nsu=urn:unit;s=Apply";
    let owner = Owner {
        protocol: Protocol::OpcUa,
        parent: "",
        server: Some(server),
        isolated: true,
    };
    let argument = |name: &str| json!({"name":name,"type_id":"i=6","data_type":5,"value_rank":-1,"dimensions":[],"optional":false});
    let mut entry = signal(
        object,
        &opcua_method_identity(server, object, method),
        json!({"kind":"opcua_method",
        "signature":{"server_uri":server,"object_id":object,"method_id":method,"declaration":method,
            "inputs":[argument("Left"),argument("Right")],"outputs":[],"types":[],"defaults":[]},
        "userExecutable":true}),
    );
    entry.purpose = EntryKind::Action;
    entry.writable = true;
    entry.readable = false;
    entry.data_type = None;
    let base = owner.method(&entry).expect("verified method");
    let mut request = choice(Some(AccessMode::Write));
    request.write_binding = Some(json!({"effect":{"kind":"authority"},"output_limit":8192}));
    let ActionTarget::OpcuaMethod(target) = base.bind(&request).expect("explicit effects") else {
        panic!("method became a parameter write");
    };
    entry.configuration["signature"]["inputs"] = json!([argument("Right"), argument("Left")]);
    assert_ne!(
        &target.signature,
        owner.method(&entry).expect("changed signature").signature()
    );
    entry.configuration["userExecutable"] = json!(false);
    assert!(matches!(
        owner.method(&entry),
        Err(ReviewReason::InvalidMethodSelection)
    ));
    entry.configuration["userExecutable"] = json!(true);
    entry.parent = "nsu=urn:unit;s=OtherTank".into();
    assert!(matches!(
        owner.method(&entry),
        Err(ReviewReason::WrongMethodOwner)
    ));
}

#[test]
fn review_checks_retain_the_first_failure_and_original_wire_identity() -> Result<(), Box<dyn Error>>
{
    assert!(ChangeId::try_from(Uuid::nil()).is_err());
    assert!(PreviewId::try_from(Uuid::nil()).is_err());
    let version = DraftVersion {
        draft_id: Uuid::from_u128(17),
        revision: 4,
    };
    let preview = PreviewId::try_from(Uuid::from_u128(18))?;
    let digest = ReviewDigest([0x13; 32]);
    let review = ReviewBinding {
        version,
        preview,
        digest,
        expires_ms: 101,
        reconnect: &[2, 4],
    };
    let mut action = Confirmation {
        change_id: Uuid::from_u128(19).try_into()?,
        version,
        preview_id: preview,
        preview_digest: digest,
        confirmed_reconnect_channels: vec![2, 4],
    };
    assert_eq!(review.check(&action, 100), Ok(()));
    assert_eq!(
        serde_json::to_value(&action)?["change_id"],
        json!("00000000-0000-0000-0000-000000000013")
    );
    action.confirmed_reconnect_channels = vec![2, 5];
    assert_eq!(review.check(&action, 100), Err(Rejection::Reconnect));
    action.preview_digest = ReviewDigest([0; 32]);
    assert_eq!(review.check(&action, 100), Err(Rejection::Review));
    action.preview_id = Uuid::new_v4().try_into()?;
    assert_eq!(review.check(&action, 100), Err(Rejection::Replaced));
    action.version.revision = 5;
    assert_eq!(review.check(&action, 100), Err(Rejection::Revision));
    assert_eq!(review.check(&action, 101), Err(Rejection::Expired));
    Ok(())
}
