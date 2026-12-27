//! Validate durable host provenance before passing its exact records to protocol replay.

use super::capture::DeclarationFacts;
use ng_engineering_iec61850::{
    mms_capture::Archive,
    mms_replay::{self, Error as ReplayError},
};
use ng_gateway_domain::{
    domain::{engineering::AssetSource, ied_contract::CapturedDeclarations},
    error::engineering::EngineeringError,
};
use ng_gateway_sdk::engineering::CapturedDeclarationProvenance;
use ng_proto_iec61850::engineering::Model;

fn decode_archive<'a>(
    original: &'a [u8],
    metadata: &AssetSource,
    maximum: usize,
) -> Result<(Archive<'a, AssetSource, CapturedDeclarations>, usize), EngineeringError> {
    metadata.validate()?;
    let remaining = mms_replay::archive_scratch(maximum, original.len()).map_err(replay_error)?;
    let archive: Archive<'_, AssetSource, CapturedDeclarations> = serde_json::from_slice(original)
        .map_err(|_| EngineeringError::Integrity("invalid captured source archive"))?;
    match metadata {
        AssetSource::DraftMms { .. }
            if matches!(&archive.declarations, CapturedDeclarations::Unrecorded {}) => {}
        AssetSource::Mms {
            channel_id,
            configuration_revision,
            declarations,
            ..
        } => {
            archive
                .declarations
                .validate(*channel_id, *configuration_revision)
                .map_err(|_| {
                    EngineeringError::Integrity("captured documentary snapshot identity is invalid")
                })?;
            if CapturedDeclarationProvenance::try_from(DeclarationFacts(&archive.declarations))?
                != *declarations
            {
                return Err(EngineeringError::Integrity(
                    "captured documentary snapshot digest differs from provenance",
                ));
            }
        }
        _ => {
            return Err(EngineeringError::Integrity(
                "observed archive lacks matching capture authority",
            ))
        }
    }
    if archive.source != *metadata || archive.records.len() > 65536 {
        return Err(EngineeringError::Integrity(
            "observed source provenance or record count differs",
        ));
    }
    Ok((archive, remaining))
}

/// Extract historical claims from this immutable original, never from the current channel contract.
pub(super) fn captured_declarations(
    original: &[u8],
    metadata: &AssetSource,
    maximum: usize,
) -> Result<CapturedDeclarations, EngineeringError> {
    Ok(decode_archive(original, metadata, maximum)?.0.declarations)
}

pub(super) fn compile(
    original: &[u8],
    metadata: &AssetSource,
    maximum: usize,
) -> Result<Model, EngineeringError> {
    metadata.validate()?;
    let (AssetSource::DraftMms {
        configuration_epoch,
        association_epoch,
        ..
    }
    | AssetSource::Mms {
        configuration_epoch,
        association_epoch,
        ..
    }) = metadata
    else {
        return Err(EngineeringError::Integrity(
            "observed archive lacks captured provenance",
        ));
    };
    let (archive, remaining) = decode_archive(original, metadata, maximum)?;
    mms_replay::replay(
        &archive.records,
        configuration_epoch,
        association_epoch,
        maximum,
        remaining,
        &mut || Ok(()),
    )
    .map_err(replay_error)
}

/// Preserve the physical replay failure at the host's engineering boundary.
pub(super) fn replay_error(error: ReplayError) -> EngineeringError {
    match error {
        ReplayError::Capacity(reason) => EngineeringError::Capacity(reason),
        ReplayError::Integrity(reason) => EngineeringError::Integrity(reason),
        ReplayError::InvalidInput(reason) => EngineeringError::InvalidInput(reason),
        ReplayError::Stopping => EngineeringError::Stopping,
        ReplayError::Deadline => EngineeringError::Deadline,
    }
}

#[cfg(test)]
mod tests {
    use super::compile;
    use crate::engineering::capture;
    use chrono::Utc;
    use ng_gateway_domain::{
        domain::{
            engineering::AssetSource,
            engineering_publication::EngineeringPublicationRecord,
            ied_contract::{CapturedContract, CapturedDeclarations},
        },
        error::engineering::EngineeringError,
    };
    use ng_gateway_sdk::engineering::{
        declarations::{DocumentReference, DocumentRole, IedContract},
        AssetDigest, CapturedDeclarationProvenance,
    };
    use ng_proto_iec61850::{
        engineering::FunctionalConstraint,
        mms::data::{AccessResult, Data},
    };
    use serde_json::{json, Value};
    use std::{error::Error, str};
    use uuid::Uuid;

    fn fixture() -> Result<(Vec<u8>, AssetSource), Box<dyn Error>> {
        let now = Utc::now();
        let source = AssetSource::Mms {
            declarations: CapturedDeclarationProvenance::Unrecorded {},
            channel_id: 1,
            configuration_revision: "1".parse()?,
            capture_id: Uuid::new_v4(),
            configuration_epoch: "4".into(),
            association_epoch: "7".into(),
            started_at: now,
            completed_at: now,
        };
        let bytes = serde_json::to_vec(
            &json!({"source":source,"declarations":{"kind":"unrecorded"},"records":[
                {"operation":{"kind":"directory","class":"variables","domain":"PlantDomain","continue_after":null},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"directory","names":["GGIO1$ST$Ind"],"more_follows":false,"continue_after":null}}},
                {"operation":{"kind":"variableType","domain":"PlantDomain","item":"GGIO1$ST$Ind"},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"variableType","deletable":false,"specification":{"kind":"structure","packed":true,"components":[
                    {"name":"stVal","specification":{"kind":"boolean"}},
                    {"name":"q","specification":{"kind":"bitString","length":-13}},
                    {"name":"t","specification":{"kind":"utcTime"}}
                ]}}}}
            ]}),
        )?;
        Ok((bytes, source))
    }

    /// A digest-bound archive still must prove complete native directory pagination and type coverage.
    #[test]
    fn captured_directory_replay_rejects_unterminated_pages_and_missing_fcd_types(
    ) -> Result<(), Box<dyn Error>> {
        let (bytes, source) = fixture()?;
        let original: Value = serde_json::from_slice(&bytes)?;
        for defect in ["unfinished", "continuation", "missing-type"] {
            let mut changed = original.clone();
            let record = &mut changed["records"][0];
            match defect {
                "unfinished" => {
                    record["response"]["result"]["more_follows"] = json!(true);
                    record["response"]["result"]["continue_after"] = json!("GGIO1$ST$Ind");
                }
                "continuation" => record["operation"]["continue_after"] = json!("foreign"),
                "missing-type" => {
                    record["response"]["result"]["names"] = json!(["GGIO1$EX$Ind", "GGIO1$ST$Ind"])
                }
                _ => return Err("unknown directory test defect".into()),
            }
            assert!(
                compile(&serde_json::to_vec(&changed)?, &source, 8 * 1024 * 1024).is_err(),
                "captured directory defect accepted: {defect}"
            );
        }
        Ok(())
    }
    #[test]
    fn captured_replay_preserves_native_types_without_guessing_nameplates(
    ) -> Result<(), Box<dyn Error>> {
        let (bytes, source) = fixture()?;
        let model = compile(&bytes, &source, 8 * 1024 * 1024)?;
        let server = &model.servers()[0];
        assert_eq!(server.ied_name, None);
        assert!(server.access_points.is_empty());
        let device = server.device("PlantDomain").ok_or("domain")?;
        assert_eq!(device.declared_instance, None);
        let node = device.node("GGIO1").ok_or("LN")?;
        assert_eq!(node.declared_class, None);
        assert_eq!(node.object("Ind").ok_or("DO")?.children.len(), 3);
        assert!(matches!(
            compile(&bytes, &source, 1024),
            Err(EngineeringError::Capacity(_))
        ));
        Ok(())
    }

    /// Hierarchy and namespace reads retain separate FC identities and require complete matching types.
    #[test]
    fn captured_hierarchy_reads_preserve_grref_without_cross_fc_or_partial_archive_acceptance(
    ) -> Result<(), Box<dyn Error>> {
        let (bytes, source) = fixture()?;
        let mut archive: Value = serde_json::from_slice(&bytes)?;
        archive["records"][0]["response"]["result"]["names"] =
            json!(["GGIO1$ST$Ind", "LLN0$EX$GrRef", "LLN0$SP$GrRef"]);
        let records = archive["records"].as_array_mut().ok_or("archive records")?;
        for (item, field, length) in [
            ("LLN0$EX$GrRef", "dataNs", -255),
            ("LLN0$SP$GrRef", "setSrcRef", -129),
        ] {
            records.push(json!({"operation":{"kind":"variableType","domain":"PlantDomain","item":item},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"variableType","deletable":false,"specification":{"kind":"structure","packed":false,"components":[{"name":field,"specification":{"kind":"visibleString","length":length}}]}}}}));
        }
        for (kind, item, value) in [
            ("namespaceRead", "LLN0$EX$GrRef", "Vendor:2020A"),
            ("hierarchyRead", "LLN0$SP$GrRef", "ParentDomain"),
        ] {
            records.push(json!({"operation":{"kind":kind,"variables":[{"domain":"PlantDomain","item":item}]},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"read","results":[{"kind":"success","value":{"kind":"structure","values":[{"kind":"visibleString","value":value}]}}]}}}));
        }
        let model = compile(&serde_json::to_vec(&archive)?, &source, 8 * 1024 * 1024)?;
        let object = model.servers()[0]
            .device("PlantDomain")
            .ok_or("domain")?
            .node("LLN0")
            .ok_or("LLN0")?
            .object("GrRef")
            .ok_or("GrRef")?;
        assert_eq!(object.observed_reads.len(), 2);
        for (fc, value) in [
            (FunctionalConstraint::Ex, "Vendor:2020A"),
            (FunctionalConstraint::Sp, "ParentDomain"),
        ] {
            let read = object
                .observed_reads
                .iter()
                .find(|read| read.functional_constraint == fc)
                .ok_or("exact FC read absent")?;
            assert!(
                matches!(&read.result, AccessResult::Success(Data::Structure(fields)) if matches!(fields.as_slice(), [Data::VisibleString(actual)] if &**actual==value))
            );
        }
        let source_records = archive["records"].as_array().ok_or("records")?;
        let hierarchy = source_records
            .last()
            .ok_or("hierarchy read absent")?
            .clone();
        for defect in [
            "missing",
            "duplicate",
            "foreign-role",
            "wrong-FC",
            "extra-path",
            "wrong-count",
        ] {
            let mut changed = archive.clone();
            let records = changed["records"].as_array_mut().ok_or("records")?;
            match defect {
                "missing" => {
                    records.pop();
                }
                "duplicate" => records.push(hierarchy.clone()),
                "foreign-role" => {
                    records.last_mut().ok_or("read")?["operation"]["kind"] = "namespaceRead".into()
                }
                "wrong-FC" => {
                    records.last_mut().ok_or("read")?["operation"]["variables"][0]["item"] =
                        "LLN0$CF$GrRef".into()
                }
                "extra-path" => {
                    records.last_mut().ok_or("read")?["operation"]["variables"][0]["item"] =
                        "LLN0$SP$GrRef$setSrcRef".into()
                }
                _ => records.last_mut().ok_or("read")?["response"]["result"]["results"] = json!([]),
            }
            assert!(
                compile(&serde_json::to_vec(&changed)?, &source, 8 * 1024 * 1024).is_err(),
                "hierarchy defect accepted: {defect}"
            );
        }
        let mut failed = archive.clone();
        failed["records"]
            .as_array_mut()
            .ok_or("records")?
            .last_mut()
            .ok_or("read")?["response"]["result"]["results"] =
            json!([{"kind":"failure","error":3}]);
        let model = compile(&serde_json::to_vec(&failed)?, &source, 8 * 1024 * 1024)?;
        assert!(model.servers()[0]
            .device("PlantDomain")
            .ok_or("domain")?
            .node("LLN0")
            .ok_or("LN")?
            .object("GrRef")
            .ok_or("DO")?
            .observed_reads
            .iter()
            .any(
                |read| read.functional_constraint == FunctionalConstraint::Sp
                    && matches!(read.result, AccessResult::Failure(_))
            ));
        Ok(())
    }

    /// Actual CF values retain native order and cannot borrow EX/ST or another capture role.
    #[test]
    fn captured_configuration_reads_require_complete_cf_and_retain_control_model_values(
    ) -> Result<(), Box<dyn Error>> {
        let (bytes, source) = fixture()?;
        let mut archive: Value = serde_json::from_slice(&bytes)?;
        archive["records"][0]["response"]["result"]["names"] =
            json!(["GGIO1$CF$Ind", "GGIO1$ST$Ind"]);
        let records = archive["records"].as_array_mut().ok_or("records")?;
        records.push(json!({"operation":{"kind":"variableType","domain":"PlantDomain","item":"GGIO1$CF$Ind"},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"variableType","deletable":false,"specification":{"kind":"structure","packed":false,"components":[{"name":"sboTimeout","specification":{"kind":"unsigned","width":32}},{"name":"ctlModel","specification":{"kind":"integer","width":32}}]}}}}));
        records.push(json!({"operation":{"kind":"configurationRead","variables":[{"domain":"PlantDomain","item":"GGIO1$CF$Ind"}]},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"read","results":[{"kind":"success","value":{"kind":"structure","values":[{"kind":"unsigned","value":"1000"},{"kind":"integer","value":"4"}]}}]}}}));
        let model = compile(&serde_json::to_vec(&archive)?, &source, 8 * 1024 * 1024)?;
        let object = model.servers()[0]
            .device("PlantDomain")
            .ok_or("domain")?
            .node("GGIO1")
            .ok_or("LN")?
            .object("Ind")
            .ok_or("DO")?;
        assert_eq!(object.observed_reads.len(), 1);
        let read = &object.observed_reads[0];
        assert_eq!(read.functional_constraint, FunctionalConstraint::Cf);
        assert!(
            matches!(&read.result,AccessResult::Success(Data::Structure(values)) if matches!(values.as_slice(),[Data::Unsigned(1000),Data::Integer(4)]))
        );
        let original = archive["records"]
            .as_array()
            .ok_or("records")?
            .last()
            .ok_or("CF read")?
            .clone();
        for defect in [
            "missing",
            "duplicate",
            "foreign-role",
            "wrong-FC",
            "extra-path",
            "wrong-count",
            "wrong-epoch",
        ] {
            let mut changed = archive.clone();
            let records = changed["records"].as_array_mut().ok_or("records")?;
            match defect {
                "missing" => {
                    records.pop();
                }
                "duplicate" => records.push(original.clone()),
                "foreign-role" => {
                    records.last_mut().ok_or("read")?["operation"]["kind"] = "namespaceRead".into()
                }
                "wrong-FC" => {
                    records.last_mut().ok_or("read")?["operation"]["variables"][0]["item"] =
                        "GGIO1$ST$Ind".into()
                }
                "extra-path" => {
                    records.last_mut().ok_or("read")?["operation"]["variables"][0]["item"] =
                        "GGIO1$CF$Ind$ctlModel".into()
                }
                "wrong-epoch" => {
                    records.last_mut().ok_or("read")?["response"]["session_epoch"] = "8".into()
                }
                _ => records.last_mut().ok_or("read")?["response"]["result"]["results"] = json!([]),
            }
            assert!(
                compile(&serde_json::to_vec(&changed)?, &source, 8 * 1024 * 1024).is_err(),
                "configuration defect accepted: {defect}"
            );
        }
        let mut failed = archive;
        failed["records"]
            .as_array_mut()
            .ok_or("records")?
            .last_mut()
            .ok_or("read")?["response"]["result"]["results"] =
            json!([{"kind":"failure","error":3}]);
        let model = compile(&serde_json::to_vec(&failed)?, &source, 8 * 1024 * 1024)?;
        assert!(model.servers()[0]
            .device("PlantDomain")
            .ok_or("domain")?
            .node("GGIO1")
            .ok_or("LN")?
            .object("Ind")
            .ok_or("DO")?
            .observed_reads
            .iter()
            .any(
                |read| read.functional_constraint == FunctionalConstraint::Cf
                    && matches!(read.result, AccessResult::Failure(_))
            ));
        Ok(())
    }

    #[test]
    fn namespace_read_belongs_only_to_its_exact_ex_fcd_when_other_constraints_share_the_do(
    ) -> Result<(), Box<dyn Error>> {
        let (bytes, source) = fixture()?;
        let mut archive: Value = serde_json::from_slice(&bytes)?;
        archive["records"][0]["response"]["result"]["names"] =
            json!(["GGIO1$EX$Ind", "GGIO1$ST$Ind"]);
        let records = archive["records"].as_array_mut().ok_or("archive records")?;
        records.push(json!({"operation":{"kind":"variableType","domain":"PlantDomain","item":"GGIO1$EX$Ind"},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"variableType","deletable":false,"specification":{"kind":"structure","packed":false,"components":[{"name":"dataNs","specification":{"kind":"visibleString","length":-255}}]}}}}));
        records.push(json!({"operation":{"kind":"namespaceRead","variables":[{"domain":"PlantDomain","item":"GGIO1$EX$Ind"}]},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"read","results":[{"kind":"success","value":{"kind":"structure","values":[{"kind":"visibleString","value":"ActualData:2007B"}]}}]}}}));
        let model = compile(&serde_json::to_vec(&archive)?, &source, 8 * 1024 * 1024)?;
        let object = model.servers()[0]
            .device("PlantDomain")
            .ok_or("domain")?
            .node("GGIO1")
            .ok_or("node")?
            .object("Ind")
            .ok_or("object")?;
        assert_eq!(object.observed_reads.len(), 1);
        assert_eq!(
            object.observed_reads[0].functional_constraint,
            FunctionalConstraint::Ex
        );
        assert!(object.has_constraint(FunctionalConstraint::St));
        assert!(object.has_constraint(FunctionalConstraint::Ex));
        assert!(object.default_values.is_empty());
        Ok(())
    }

    #[test]
    fn observed_graph_refuses_capacity() -> Result<(), Box<dyn Error>> {
        let (bytes, source) = fixture()?;
        let start = bytes
            .len()
            .checked_mul(3)
            .ok_or("fixture scratch overflow")?;
        let mut witnessed = false;
        for maximum in (start..start + 16384).step_by(32) {
            if let Err(EngineeringError::Capacity("observed engineering graph")) =
                compile(&bytes, &source, maximum)
            {
                witnessed = true;
                break;
            }
        }
        assert!(
            witnessed,
            "the real reconstructed graph must refuse the original capacity"
        );
        assert!(compile(&bytes, &source, 8 * 1024 * 1024).is_ok());
        Ok(())
    }

    #[test]
    fn complete_documentary_snapshot_is_digest_bound_and_keeps_catalog_provenance_compact(
    ) -> Result<(), Box<dyn Error>> {
        let (bytes, mut source) = fixture()?;
        let claims = CapturedDeclarations::Published {
            snapshot: Box::new(CapturedContract {
                publication: EngineeringPublicationRecord {
                    channel_id: 1,
                    desired_revision: "1".into(),
                    base_revision: None,
                    source_digest: AssetDigest::from([2; 32]),
                    preview_digest:
                        ng_gateway_domain::domain::commissioning::publication::ReviewDigest([3; 32]),
                    published_by: "user:1".into(),
                    created_at: Utc::now(),
                },
                contract: IedContract {
                    substitution: vec![],
                    manufacturer: Some("Claimed vendor".into()),
                    model: None,
                    firmware: Some("claim-v1".into()),
                    domains: vec!["PlantDomain".into()],
                    documents: (1..=32)
                        .map(|index| DocumentReference {
                            digest: AssetDigest::from([index; 32]),
                            roles: vec![DocumentRole::VendorDocumentation],
                            label: "Documentary label".repeat(12),
                            locator: Some("Clause locator".repeat(12)),
                        })
                        .collect(),
                    parts: vec![],
                },
            }),
        };
        claims.validate(1, "1".parse()?)?;
        let AssetSource::Mms { declarations, .. } = &mut source else {
            return Err("source kind".into());
        };
        *declarations =
            CapturedDeclarationProvenance::try_from(capture::DeclarationFacts(&claims))?;
        assert!(serde_json::to_vec(&source)?.len() < 4096);
        let mut archive: Value = serde_json::from_slice(&bytes)?;
        archive["source"] = serde_json::to_value(&source)?;
        archive["declarations"] = serde_json::to_value(&claims)?;
        let original = serde_json::to_vec(&archive)?;
        assert!(original.len() > 4096);
        assert!(compile(&original, &source, 8 * 1024 * 1024).is_ok());
        archive["declarations"]["snapshot"]["contract"]["firmware"] = json!("claim-v2");
        assert!(matches!(
            compile(&serde_json::to_vec(&archive)?, &source, 8 * 1024 * 1024),
            Err(EngineeringError::Integrity(
                "captured documentary snapshot digest differs from provenance"
            ))
        ));
        let mut missing: Value = serde_json::from_slice(&original)?;
        missing
            .as_object_mut()
            .ok_or("archive object")?
            .remove("declarations");
        assert!(matches!(
            compile(&serde_json::to_vec(&missing)?, &source, 8 * 1024 * 1024),
            Err(EngineeringError::Integrity(_))
        ));
        Ok(())
    }
    #[test]
    fn provenance_epoch_or_final_type_corruption_rejects_the_complete_source(
    ) -> Result<(), Box<dyn Error>> {
        let (bytes, source) = fixture()?;
        let text = str::from_utf8(&bytes)?;
        for changed in [
            text.replacen("\"session_epoch\":\"7\"", "\"session_epoch\":\"8\"", 1),
            text.replacen("\"utcTime\"", "\"unprovenType\"", 1),
            text.replacen(
                "\"kind\":\"utcTime\"",
                "\"kind\":\"utcTime\",\"kind\":\"boolean\"",
                1,
            ),
        ] {
            assert!(compile(changed.as_bytes(), &source, 8 * 1024 * 1024).is_err());
        }
        let mut other = source;
        let AssetSource::Mms { channel_id, .. } = &mut other else {
            return Err("source kind".into());
        };
        *channel_id = 2;
        assert!(compile(&bytes, &other, 8 * 1024 * 1024).is_err());
        Ok(())
    }
}
