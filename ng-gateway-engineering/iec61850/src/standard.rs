//! Captured part citations bind only exact admitted standard modelling originals.

use crate::Documentary;
use ng_gateway_sdk::{
    engineering::{
        declarations::{DocumentRole, StandardPart},
        AssetDigest,
    },
    error::{DriverError, DriverResult},
};
use ng_proto_iec61850::nsd::{
    profile::{Assessment, Edition, Originals},
    qualification::Qualification,
    set::{Limits, NamespaceSet},
    Document, NamespaceType, PublicationStage,
};
use std::mem::size_of;

/// One host-retained immutable namespace original; its digest is verified by the host boundary.
pub struct StandardOriginal<'original> {
    /// Original-byte identity, never a namespace-name substitute.
    pub digest: AssetDigest,
    /// Canonical admitted graph with its independent publication coordinates.
    pub document: &'original Document,
}

/// Exact standard owner selection runs inside the caller's remaining construction allowance.
pub struct StandardOwnerInput<'input, 'contract, 'original, 'checkpoint> {
    /// Already validated captured contract and exact selected domain.
    pub documentary: &'input Documentary<'contract>,
    /// Only the explicitly selected data namespace originals participate.
    pub originals: &'input [StandardOriginal<'original>],
    /// Remaining scratch bytes after earlier documentary and source stages.
    pub maximum_bytes: usize,
    /// Remaining semantic work after earlier documentary and source stages.
    pub maximum_work: usize,
    /// The original caller's absolute authority remains in force.
    pub checkpoint: &'checkpoint mut dyn FnMut() -> DriverResult<()>,
}

/// Borrowed standard modelling owners retain exact captured part applicability.
pub struct StandardOwners<'original> {
    originals: Originals<'original>,
    work_used: usize,
    reserved_bytes: usize,
}

/// Original ownership assessment and its complete adapter-plus-protocol construction charge.
pub struct StandardAssessment<'original> {
    /// Immutable semantic witnesses remain owned by the pure protocol result.
    pub assessment: Assessment<'original>,
    /// Combined selection and assessment work, excluding earlier source qualification stages.
    pub work_used: usize,
    /// Combined reservation includes this result and the original set exactly once.
    pub reserved_bytes: usize,
}

impl<'original> StandardOwners<'original> {
    /// Assess the exact original set under the remaining work and joined retained scratch allowance.
    pub fn assess(
        self,
        set: &NamespaceSet<'original>,
        qualification: &Qualification<'_, 'original>,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), ng_proto_iec61850::nsd::Error>,
    ) -> Result<StandardAssessment<'original>, ng_proto_iec61850::nsd::Error> {
        checkpoint()?;
        let max_work = limits.max_work.checked_sub(self.work_used).ok_or(
            ng_proto_iec61850::nsd::Error::Capacity {
                resource: "joined standard owner work",
                limit: limits.max_work,
            },
        )?;
        let max_bytes = limits.max_bytes.checked_sub(self.reserved_bytes).ok_or(
            ng_proto_iec61850::nsd::Error::Capacity {
                resource: "joined standard owner bytes",
                limit: limits.max_bytes,
            },
        )?;
        let assessment = set.assess_standard_owners(
            qualification,
            self.originals,
            Limits {
                max_work,
                max_bytes,
                ..limits
            },
            checkpoint,
        )?;
        let work_used = self.work_used.checked_add(assessment.work_used()).ok_or(
            ng_proto_iec61850::nsd::Error::Capacity {
                resource: "joined standard owner work",
                limit: limits.max_work,
            },
        )?;
        let reserved_bytes = self
            .reserved_bytes
            .checked_add(assessment.reserved_bytes())
            .ok_or(ng_proto_iec61850::nsd::Error::Capacity {
                resource: "joined standard owner bytes",
                limit: limits.max_bytes,
            })?;
        checkpoint()?;
        Ok(StandardAssessment {
            assessment,
            work_used,
            reserved_bytes,
        })
    }
    /// Complete owner-selection work joins the source compiler's allowance.
    pub fn work_used(&self) -> usize {
        self.work_used
    }
    /// Scratch and returned references are charged before allocation or selection.
    pub fn reserved_bytes(&self) -> usize {
        self.reserved_bytes
    }
}

impl<'original> TryFrom<StandardOwnerInput<'_, '_, 'original, '_>> for StandardOwners<'original> {
    type Error = DriverError;

    /// Require all six captured parts and bind modelling parts to exact cited standard originals.
    /// An edition is read from the captured declaration, never inferred from the namespace year.
    fn try_from(input: StandardOwnerInput<'_, '_, 'original, '_>) -> DriverResult<Self> {
        (input.checkpoint)()?;
        let reserved_bytes = size_of::<StandardOwners<'_>>()
            .checked_add(size_of::<StandardOwnerInput<'_, '_, '_, '_>>())
            .and_then(|bytes| bytes.checked_add(size_of::<StandardAssessment<'_>>()))
            .filter(|bytes| *bytes <= input.maximum_bytes)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "standard owner selection scratch".into(),
            })?;
        if input.originals.len() > 64 {
            return Err(DriverError::ValidationError(
                "standard owner selection exceeds original count".into(),
            ));
        }
        let mut work_used = 0usize;
        let mut spend = |amount: usize| -> DriverResult<()> {
            (input.checkpoint)()?;
            work_used = work_used
                .checked_add(amount)
                .filter(|work| *work <= input.maximum_work)
                .ok_or_else(|| DriverError::ResourceExhausted {
                    resource: "standard owner selection work".into(),
                })?;
            Ok(())
        };
        for required in [
            StandardPart::Scl6,
            StandardPart::Semantics71,
            StandardPart::Acsi72,
            StandardPart::DataClasses73,
            StandardPart::LogicalNodes74,
            StandardPart::Mapping81,
        ] {
            spend(1 + input.documentary.contract.parts.len())?;
            if !input
                .documentary
                .contract
                .parts
                .iter()
                .any(|part| part.part == required)
            {
                return Err(DriverError::ConfigurationError(format!(
                    "source qualification lacks captured {required:?}"
                )));
            }
        }
        let mut select = |required: StandardPart,
                          name: &str|
         -> DriverResult<(&Document, Edition)> {
            spend(1 + input.documentary.contract.parts.len())?;
            let part = input
                .documentary
                .contract
                .parts
                .iter()
                .find(|part| part.part == required)
                .ok_or_else(|| {
                    DriverError::ConfigurationError("captured modelling part disappeared".into())
                })?;
            let edition = match (part.edition.major, part.edition.amendment) {
                (2, 0) => Edition::Two,
                (2, 1) => Edition::TwoAmended,
                _ => {
                    return Err(DriverError::ConfigurationError(format!(
                    "standard modelling ownership is unestablished for {required:?} edition {}.{}",
                    part.edition.major, part.edition.amendment
                )))
                }
            };
            let mut selected = None;
            for original in input.originals {
                spend(
                    1 + input.documentary.contract.documents.len()
                        + part.sources.len()
                        + name.len(),
                )?;
                let Some(identity) = original.document.identity().data() else {
                    continue;
                };
                if identity.component.namespace.id.as_ref() != name {
                    continue;
                }
                if selected.is_some() {
                    return Err(DriverError::ConfigurationError(format!(
                        "multiple selected originals claim {name}"
                    )));
                }
                if identity.component.publication_stage != PublicationStage::Is
                    || identity
                        .purpose
                        .is_some_and(|purpose| purpose != NamespaceType::Basic)
                    || identity.component.namespace.version != 2007
                    || identity.component.namespace.revision
                        != match edition {
                            Edition::Two => 'A',
                            Edition::TwoAmended => 'B',
                        }
                    || !part.sources.contains(&original.digest)
                    || !input.documentary.contract.documents.iter().any(|document| {
                        document.digest == original.digest
                            && document.roles.contains(&DocumentRole::StandardReference)
                    })
                {
                    return Err(DriverError::ConfigurationError(format!(
                        "captured {required:?} and exact standard original disagree"
                    )));
                }
                selected = Some(original.document);
            }
            Ok((
                selected.ok_or_else(|| {
                    DriverError::ConfigurationError(format!(
                        "captured {required:?} has no exact cited standard owner"
                    ))
                })?,
                edition,
            ))
        };
        let (acsi, acsi_edition) = select(StandardPart::Acsi72, "IEC 61850-7-2")?;
        let (data_classes, data_edition) = select(StandardPart::DataClasses73, "IEC 61850-7-3")?;
        let (logical_nodes, ln_edition) = select(StandardPart::LogicalNodes74, "IEC 61850-7-4")?;
        spend(1)?;
        Ok(StandardOwners {
            originals: Originals {
                acsi,
                data_classes,
                logical_nodes,
                editions: [acsi_edition, data_edition, ln_edition],
            },
            work_used,
            reserved_bytes,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_sdk::engineering::declarations::{
        DocumentReference, Edition, IedContract, PartDeclaration,
    };
    use ng_proto_iec61850::{
        engineering::{
            directory::{Page, Stream},
            observation::{Fcd, Input, Limits as ObservationLimits, Variables},
            work::Work,
            FunctionalConstraint, Model,
        },
        mms::{
            codec::{TypeComponent, TypeSpecification},
            data::{AccessResult, Data},
        },
        nsd::{namespace::Rules as NamespaceRules, presence::RuleSet, qualification::DeviceInput},
        scl::{Document as Scl, Limits as SclLimits},
    };
    use std::borrow::Cow;

    /// Synthetic complete models exercise adapter accounting, never standard-device certification.
    #[test]
    fn standard_owner_assessment_joins_complete_qualification_and_adapter_budgets(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let parse = |part: &str, contents: &str| {
            Document::parse(format!(r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="IEC 61850-{part}" version="2007" revision="B">{contents}</NS>"#).as_bytes(),
                ng_proto_iec61850::nsd::Role::Data, ng_proto_iec61850::nsd::Limits::default(), &mut || Ok(()))
        };
        let acsi = parse(
            "7-2",
            r#"<BasicTypes><BasicType name="VisString255"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="EX"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/></PresenceConditions>"#,
        )?;
        let data = parse(
            "7-3",
            r#"<DependsOn id="IEC 61850-7-2" version="2007" revision="B"/><CDCs><CDC name="LPL"><DataAttribute name="ldNs" type="VisString255" fc="EX"/></CDC></CDCs>"#,
        )?;
        let nodes = parse(
            "7-4",
            r#"<DependsOn id="IEC 61850-7-3" version="2007" revision="B"/><LNClasses><LNClass name="LLN0"><DataObject name="NamPlt" type="LPL"/></LNClass></LNClasses>"#,
        )?;
        let set = NamespaceSet::resolve(
            [&acsi, &data, &nodes],
            [],
            Limits::default(),
            &mut || Ok(()),
        )?;
        let xml = br#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="owner"/><IED name="I"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>IEC 61850-7-4:2007B</Val></DA></DOType></DataTypeTemplates></SCL>"#;
        let declaration = Scl::parse(xml, SclLimits::default())?.compile()?;
        let specification = TypeSpecification::Structure {
            packed: false,
            components: vec![TypeComponent {
                name: Some(Cow::Borrowed("ldNs")),
                specification: TypeSpecification::VisibleString(-255),
            }],
        };
        let read = AccessResult::Success(Data::Structure(vec![Data::VisibleString(
            Cow::Borrowed("IEC 61850-7-4:2007B"),
        )]));
        let mut directory = Stream::new(32, 4096)?;
        let mut check = || Ok(());
        let mut work = Work::new(4096, &mut check)?;
        directory.accept(
            Page {
                requested_after: None,
                names: &["LLN0$EX$NamPlt"],
                more_follows: false,
                continue_after: None,
            },
            &mut work,
        )?;
        directory.finish(&mut work)?;
        let observation = Model::from_observations(
            Input {
                domains: &["ILD"],
                named_types: &[],
                data_sets: &[],
                reports: &[],
                variable_directories: &[Variables {
                    domain: "ILD",
                    stream: &directory,
                }],
                fcds: &[Fcd {
                    domain: "ILD",
                    logical_node: "LLN0",
                    object: "NamPlt",
                    functional_constraint: FunctionalConstraint::Ex,
                    specification: &specification,
                    read: Some(&read),
                }],
            },
            ObservationLimits::default(),
        )?;
        let qualified = set.qualify_logical_device(
            DeviceInput {
                declaration: &declaration.servers()[0],
                observation: &observation.servers()[0],
                domain: "ILD",
                rules: NamespaceRules::Iec71Edition2,
                actual_rules: Some(NamespaceRules::Iec71Edition2),
                presence_rules: RuleSet::Tr9010Edition1,
                substitution: &[],
                mapping: None,
            },
            Limits::default(),
            &mut || Ok(()),
        )?;
        assert!(qualified.complete());
        let selected = [
            StandardOriginal {
                digest: AssetDigest::from([2; 32]),
                document: &acsi,
            },
            StandardOriginal {
                digest: AssetDigest::from([3; 32]),
                document: &data,
            },
            StandardOriginal {
                digest: AssetDigest::from([4; 32]),
                document: &nodes,
            },
        ];
        let contract = IedContract {
            manufacturer: None,
            model: None,
            firmware: None,
            domains: vec!["ILD".into()],
            substitution: vec![],
            documents: [2u8, 3, 4]
                .into_iter()
                .map(|part| DocumentReference {
                    digest: AssetDigest::from([part; 32]),
                    roles: vec![DocumentRole::StandardReference],
                    label: "Synthetic original for accounting".into(),
                    locator: None,
                })
                .collect(),
            parts: [
                StandardPart::Scl6,
                StandardPart::Semantics71,
                StandardPart::Acsi72,
                StandardPart::DataClasses73,
                StandardPart::LogicalNodes74,
                StandardPart::Mapping81,
            ]
            .into_iter()
            .map(|part| {
                let source = match part {
                    StandardPart::DataClasses73 => 3,
                    StandardPart::LogicalNodes74 => 4,
                    _ => 2,
                };
                PartDeclaration {
                    part,
                    edition: Edition {
                        major: 2,
                        amendment: 1,
                    },
                    publication: "Synthetic explicit applicability".into(),
                    sources: vec![AssetDigest::from([source; 32])],
                }
            })
            .collect(),
        };
        let documentary =
            Documentary::compile(&contract, "ILD", 1024 * 1024, 16384, &mut || Ok(()))?;
        let select = || {
            StandardOwners::try_from(StandardOwnerInput {
                documentary: &documentary,
                originals: &selected,
                maximum_bytes: 16384,
                maximum_work: 16384,
                checkpoint: &mut || Ok(()),
            })
        };
        let result = select()?.assess(&set, &qualified, Limits::default(), &mut || Ok(()))?;
        assert!(result.assessment.complete());
        assert!(result.work_used > result.assessment.work_used());
        assert!(result.reserved_bytes > result.assessment.reserved_bytes());
        for limits in [
            Limits {
                max_work: result.work_used - 1,
                ..Limits::default()
            },
            Limits {
                max_bytes: result.reserved_bytes - 1,
                ..Limits::default()
            },
        ] {
            assert!(matches!(
                select()?.assess(&set, &qualified, limits, &mut || Ok(())),
                Err(ng_proto_iec61850::nsd::Error::Capacity { .. })
            ));
        }
        let mut checkpoints = 0;
        select()?.assess(&set, &qualified, Limits::default(), &mut || {
            checkpoints += 1;
            Ok(())
        })?;
        let mut current = 0;
        assert!(matches!(
            select()?.assess(&set, &qualified, Limits::default(), &mut || {
                current += 1;
                if current == checkpoints {
                    Err(ng_proto_iec61850::nsd::Error::Cancelled)
                } else {
                    Ok(())
                }
            }),
            Err(ng_proto_iec61850::nsd::Error::Cancelled)
        ));
        let foreign_nodes = parse(
            "7-4",
            r#"<DependsOn id="IEC 61850-7-3" version="2007" revision="B"/><LNClasses><LNClass name="LLN0"><DataObject name="NamPlt" type="LPL"/></LNClass></LNClasses>"#,
        )?;
        let foreign = NamespaceSet::resolve(
            [&acsi, &data, &foreign_nodes],
            [],
            Limits::default(),
            &mut || Ok(()),
        )?;
        assert!(matches!(
            select()?.assess(&foreign, &qualified, Limits::default(), &mut || Ok(())),
            Err(ng_proto_iec61850::nsd::Error::Reference { .. })
        ));
        Ok(())
    }

    /// Exact part citations and independent editions cannot borrow a similarly named owner.
    #[test]
    fn standard_owner_selection_requires_all_parts_exact_citations_and_one_budget(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let parse = |part: &str, revision: char, extra: &str| {
            Document::parse(
                format!(r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="IEC 61850-{part}" version="2007" revision="{revision}" {extra}/>"#).as_bytes(),
                ng_proto_iec61850::nsd::Role::Data,
                ng_proto_iec61850::nsd::Limits::default(),
                &mut || Ok(()),
            )
        };
        let acsi = parse("7-2", 'B', "")?;
        let data_classes = parse("7-3", 'B', "")?;
        let logical_nodes = parse("7-4", 'A', "")?;
        let selected = [
            StandardOriginal {
                digest: AssetDigest::from([2; 32]),
                document: &acsi,
            },
            StandardOriginal {
                digest: AssetDigest::from([3; 32]),
                document: &data_classes,
            },
            StandardOriginal {
                digest: AssetDigest::from([4; 32]),
                document: &logical_nodes,
            },
        ];
        let contract = IedContract {
            manufacturer: None,
            model: None,
            firmware: None,
            domains: vec!["LD".into()],
            documents: [2u8, 3, 4]
                .into_iter()
                .map(|value| DocumentReference {
                    digest: AssetDigest::from([value; 32]),
                    roles: vec![DocumentRole::StandardReference],
                    label: "Explicit standard original".into(),
                    locator: None,
                })
                .collect(),
            parts: [
                StandardPart::Scl6,
                StandardPart::Semantics71,
                StandardPart::Acsi72,
                StandardPart::DataClasses73,
                StandardPart::LogicalNodes74,
                StandardPart::Mapping81,
            ]
            .into_iter()
            .map(|part| {
                let (source, amendment) = match part {
                    StandardPart::Acsi72 => (2, 1),
                    StandardPart::DataClasses73 => (3, 1),
                    StandardPart::LogicalNodes74 => (4, 0),
                    _ => (2, 0),
                };
                PartDeclaration {
                    part,
                    edition: Edition {
                        major: 2,
                        amendment,
                    },
                    publication: "Independent captured applicability".into(),
                    sources: vec![AssetDigest::from([source; 32])],
                }
            })
            .collect(),
            substitution: vec![],
        };
        let select = |contract: &IedContract, originals: &[StandardOriginal<'_>], bytes, work| {
            let documentary =
                Documentary::compile(contract, "LD", 1024 * 1024, 16384, &mut || Ok(()))?;
            StandardOwners::try_from(StandardOwnerInput {
                documentary: &documentary,
                originals,
                maximum_bytes: bytes,
                maximum_work: work,
                checkpoint: &mut || Ok(()),
            })
            .map(|owners| {
                (
                    owners.work_used(),
                    owners.reserved_bytes(),
                    owners.originals.editions,
                )
            })
        };
        let (work, bytes, editions) = select(&contract, &selected, 16384, 16384)?;
        assert_eq!(
            editions,
            [
                ng_proto_iec61850::nsd::profile::Edition::TwoAmended,
                ng_proto_iec61850::nsd::profile::Edition::TwoAmended,
                ng_proto_iec61850::nsd::profile::Edition::Two
            ]
        );
        for (bytes, work) in [(bytes - 1, 16384), (16384, work - 1)] {
            assert!(matches!(
                select(&contract, &selected, bytes, work),
                Err(DriverError::ResourceExhausted { .. })
            ));
        }
        for index in 0..contract.parts.len() {
            let mut missing = contract.clone();
            missing.parts.remove(index);
            assert!(matches!(
                select(&missing, &selected, 16384, 16384),
                Err(DriverError::ConfigurationError(_))
            ));
        }
        for mutation in 0..4 {
            let mut invalid = contract.clone();
            let part = invalid
                .parts
                .iter_mut()
                .find(|part| part.part == StandardPart::DataClasses73)
                .ok_or("part missing")?;
            match mutation {
                0 => part.sources = vec![selected[0].digest],
                1 => part.edition.amendment = 0,
                2 => part.edition.major = 3,
                _ => invalid.documents[1].roles = vec![DocumentRole::VendorDocumentation],
            }
            assert!(matches!(
                select(&invalid, &selected, 16384, 16384),
                Err(DriverError::ConfigurationError(_))
            ));
        }
        assert!(matches!(
            select(&contract, &selected[..2], 16384, 16384),
            Err(DriverError::ConfigurationError(_))
        ));
        for extra in ["namespaceType=\"private\"", "publicationStage=\"CDV\""] {
            let foreign = parse("7-3", 'B', extra)?;
            let bad = [
                StandardOriginal {
                    digest: selected[0].digest,
                    document: &acsi,
                },
                StandardOriginal {
                    digest: selected[1].digest,
                    document: &foreign,
                },
                StandardOriginal {
                    digest: selected[2].digest,
                    document: &logical_nodes,
                },
            ];
            assert!(matches!(
                select(&contract, &bad, 16384, 16384),
                Err(DriverError::ConfigurationError(_))
            ));
        }
        let duplicate = [
            StandardOriginal {
                digest: selected[0].digest,
                document: &acsi,
            },
            StandardOriginal {
                digest: selected[1].digest,
                document: &data_classes,
            },
            StandardOriginal {
                digest: selected[2].digest,
                document: &logical_nodes,
            },
            StandardOriginal {
                digest: selected[1].digest,
                document: &data_classes,
            },
        ];
        assert!(matches!(
            select(&contract, &duplicate, 16384, 16384),
            Err(DriverError::ConfigurationError(_))
        ));
        let documentary =
            Documentary::compile(&contract, "LD", 1024 * 1024, 16384, &mut || Ok(()))?;
        let mut checkpoints = 0;
        StandardOwners::try_from(StandardOwnerInput {
            documentary: &documentary,
            originals: &selected,
            maximum_bytes: 16384,
            maximum_work: 16384,
            checkpoint: &mut || {
                checkpoints += 1;
                Ok(())
            },
        })?;
        let mut current = 0;
        assert!(matches!(
            StandardOwners::try_from(StandardOwnerInput {
                documentary: &documentary,
                originals: &selected,
                maximum_bytes: 16384,
                maximum_work: 16384,
                checkpoint: &mut || {
                    current += 1;
                    if current == checkpoints {
                        Err(DriverError::ServiceUnavailable)
                    } else {
                        Ok(())
                    }
                }
            }),
            Err(DriverError::ServiceUnavailable)
        ));
        Ok(())
    }
}
