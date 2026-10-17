//! Explicit original identities deny field substitution across data, service and application roles.

use ng_gateway_sdk::engineering::{NsdIdentity, NsdRole};
use std::error::Error;

#[test]
fn role_identity_wire_contract_rejects_namespace_substitution_and_implicit_roles(
) -> Result<(), Box<dyn Error>> {
    let application = r#"{"role":"applicability","version":2,"date":"2025-04-28T12:00:00Z"}"#;
    let identity: NsdIdentity = serde_json::from_str(application)?;
    identity.validate("2017B6")?;
    assert_eq!(identity.role(), NsdRole::Applicability);
    for changed in [
        application.replace("\"role\":\"applicability\",", ""),
        application.replace("\"version\":2", "\"version\":2,\"namespace\":\"Forged\""),
        application.replace("applicability", "service"),
        application.replace("\"date\":", "\"release\":4,\"date\":"),
    ] {
        assert!(serde_json::from_str::<NsdIdentity>(&changed).is_err());
    }
    Ok(())
}

#[test]
fn grammar_purpose_and_stage_constraints_remain_independent_of_component_release(
) -> Result<(), Box<dyn Error>> {
    let data = r#"{"role":"data","namespace":"Core","namespaceType":"private","version":2007,"revision":"B","release":3,"publicationStage":"draftIS"}"#;
    let identity: NsdIdentity = serde_json::from_str(data)?;
    identity.validate("2017B6")?;
    assert!(identity.validate("2017B5").is_err());
    assert!(identity.validate("2016").is_err());
    assert!(identity.validate("2017B7").is_err());
    let service = data.replace("\"role\":\"data\"", "\"role\":\"service\"");
    assert!(serde_json::from_str::<NsdIdentity>(&service).is_err());
    Ok(())
}
