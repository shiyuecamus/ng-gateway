//! Association-owned IED declarations with immutable supporting-source references.

use super::engineering_publication::EngineeringPublicationRecord;
use crate::error::{engineering::EngineeringError, NGError, NGResult};
use ng_gateway_models::identity::ConfigurationRevision;
use ng_gateway_sdk::engineering::declarations::IedContract;
use serde::{Deserialize, Serialize};

/// Documentary claims captured at the same association configuration revision; no default edition.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum CapturedDeclarations {
    /// No same-revision documentary snapshot was recorded; no profile or default is inferred.
    Unrecorded {},
    /// Exact publication/declarations remain immutable after newer configuration changes.
    Published { snapshot: Box<CapturedContract> },
}

/// Original documentary references remain digest-bound; document roles are not certifications.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapturedContract {
    pub publication: EngineeringPublicationRecord,
    pub contract: IedContract,
}

impl CapturedDeclarations {
    /// Reject foreign revisions and corrupt declarations before accepting captured provenance.
    pub fn validate(&self, channel_id: i32, revision: ConfigurationRevision) -> NGResult<()> {
        if let Self::Published { snapshot } = self {
            let publication = &snapshot.publication;
            if publication.channel_id != channel_id
                || publication
                    .desired_revision
                    .parse::<ConfigurationRevision>()
                    .map_err(|reason| NGError::ConfigurationError(reason.into()))?
                    != revision
            {
                return Err(EngineeringError::Integrity(
                    "captured declarations belong to another channel or revision",
                )
                .into());
            }
            if let Some(base) = &publication.base_revision {
                if i64::from(
                    base.parse::<ConfigurationRevision>()
                        .map_err(|reason| NGError::ConfigurationError(reason.into()))?,
                ) >= i64::from(revision)
                {
                    return Err(EngineeringError::Integrity(
                        "captured publication base revision is not older",
                    )
                    .into());
                }
            }
            text(&publication.published_by, 256)?;
            snapshot.contract.validate()?;
        }
        Ok(())
    }
}

/// Bound the management publication actor without changing documentary value ownership.
fn text(value: &str, maximum: usize) -> NGResult<()> {
    if value.is_empty() || value.len() > maximum || value.chars().any(char::is_control) {
        return Err(
            EngineeringError::InvalidInput("captured publication actor is invalid".into()).into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{CapturedContract, CapturedDeclarations};
    use crate::domain::{
        commissioning::publication, engineering::AssetSource,
        engineering_publication::EngineeringPublicationRecord,
    };
    use chrono::Utc;
    use ng_gateway_sdk::engineering::{
        declarations::{
            DocumentReference, DocumentRole, Edition, IedContract, PartDeclaration, StandardPart,
        },
        AssetDigest, CapturedDeclarationProvenance,
    };
    use std::error::Error as StdError;
    use uuid::Uuid;

    fn declared() -> IedContract {
        let digest = AssetDigest::from([1; 32]);
        IedContract {
            substitution: vec![],
            manufacturer: Some("Laboratory vendor".into()),
            model: None,
            firmware: Some("declared-v1".into()),
            domains: vec!["IEDLD1".into()],
            documents: vec![DocumentReference {
                digest,
                roles: vec![DocumentRole::Pics, DocumentRole::Pixit],
                label: "Combined declarations".into(),
                locator: Some("pp 12-18".into()),
            }],
            parts: vec![PartDeclaration {
                part: StandardPart::Acsi72,
                edition: Edition {
                    major: 2,
                    amendment: 1,
                },
                publication: "IEC 61850-7-2:2010+A1:2020".into(),
                sources: vec![digest],
            }],
        }
    }

    #[test]
    fn captured_snapshot_rejects_foreign_revision_and_missing_provenance_shape(
    ) -> Result<(), Box<dyn StdError>> {
        let revision = "3".parse()?;
        let declarations = CapturedDeclarations::Published {
            snapshot: Box::new(CapturedContract {
                publication: EngineeringPublicationRecord {
                    channel_id: 7,
                    desired_revision: "3".into(),
                    base_revision: Some("2".into()),
                    source_digest: AssetDigest::from([2; 32]),
                    preview_digest: publication::ReviewDigest([3; 32]),
                    published_by: "user:1".into(),
                    created_at: Utc::now(),
                },
                contract: declared(),
            }),
        };
        declarations.validate(7, revision)?;
        assert!(declarations.validate(8, revision).is_err());
        assert!(declarations.validate(7, "4".parse()?).is_err());
        let now = Utc::now();
        let source = AssetSource::Mms {
            channel_id: 7,
            configuration_revision: revision,
            capture_id: Uuid::new_v4(),
            configuration_epoch: "3".into(),
            association_epoch: "1".into(),
            started_at: now,
            completed_at: now,
            declarations: CapturedDeclarationProvenance::Published {
                snapshot_digest: AssetDigest::from([6; 32]),
            },
        };
        source.validate()?;
        let mut wire = serde_json::to_value(&source)?;
        wire.as_object_mut()
            .ok_or("source object")?
            .remove("declarations");
        assert!(serde_json::from_value::<AssetSource>(wire).is_err());
        let unrecorded: CapturedDeclarations =
            serde_json::from_value(serde_json::json!({"kind":"unrecorded"}))?;
        unrecorded.validate(7, revision)?;
        assert!(serde_json::from_value::<CapturedDeclarations>(
            serde_json::json!({"kind":"unrecorded","edition":"2"})
        )
        .is_err());
        Ok(())
    }
}
