#![forbid(unsafe_code)]
//! Bounded original-backed documentary inputs for the pure source profile compiler.

use ng_gateway_sdk::{
    engineering::declarations::{
        IedContract, StandardPart, SupportDeclaration, MAX_CONTRACT_BYTES,
    },
    error::{DriverError, DriverResult},
};
use ng_proto_iec61850::{
    engineering::{mapping::Rules, PathComponent},
    nsd::profile::{Object, Substitution, Support},
};
use std::{
    error::Error,
    fmt::{Display, Formatter, Result as FmtResult},
    mem::size_of,
};

pub mod mms_capture;
pub mod mms_input;
pub mod mms_replay;
pub mod model;
pub mod nsd_input;
pub mod scl_input;
pub mod standard;

/// The immutable captured contract and its exact selected domain own part applicability.
pub struct Applicability<'contract> {
    contract: &'contract IedContract,
    mapping: Option<Rules>,
    work_used: usize,
    reserved_bytes: usize,
}

/// Complete validation executes only inside the caller's construction envelope.
pub struct ApplicabilityInput<'contract, 'checkpoint> {
    /// Exact immutable captured documentary contract.
    pub contract: &'contract IedContract,
    /// Available scratch bytes before any encoding or ordered-set validation allocation.
    pub maximum_bytes: usize,
    /// Available semantic work before traversing the complete documentary graph.
    pub maximum_work: usize,
    /// Original caller cancellation and deadline checkpoint.
    pub checkpoint: &'checkpoint mut dyn FnMut() -> DriverResult<()>,
}

/// Failure categories preserve the exact caller limit and interruption.
#[derive(Debug)]
pub enum ApplicabilityError {
    /// The semantic work allowance cannot validate the complete contract.
    Work,
    /// The byte allowance cannot hold complete validation scratch.
    ScratchBytes,
    /// The captured documentary contract failed validation.
    InvalidContract(String),
    /// The caller's existing authority, deadline or cancellation check failed.
    Checkpoint(DriverError),
}

impl Display for ApplicabilityError {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        match self {
            Self::Work => f.write_str("documentary applicability work"),
            Self::ScratchBytes => f.write_str("documentary applicability scratch"),
            Self::InvalidContract(message) => f.write_str(message),
            Self::Checkpoint(error) => Display::fmt(error, f),
        }
    }
}

impl Error for ApplicabilityError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Checkpoint(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ApplicabilityError> for DriverError {
    fn from(error: ApplicabilityError) -> Self {
        match error {
            ApplicabilityError::Work | ApplicabilityError::ScratchBytes => {
                Self::ResourceExhausted {
                    resource: error.to_string(),
                }
            }
            ApplicabilityError::InvalidContract(message) => Self::ValidationError(message),
            ApplicabilityError::Checkpoint(error) => error,
        }
    }
}

impl Applicability<'_> {
    /// Establish only the validated contract's exact domain; no IED/name fallback exists.
    pub fn mapping(&self, domain: &str) -> DriverResult<Option<Rules>> {
        if !self
            .contract
            .domains
            .iter()
            .any(|candidate| candidate == domain)
        {
            return Err(DriverError::ValidationError(
                "documentary domain is outside the captured contract".into(),
            ));
        }
        Ok(self.mapping)
    }
    /// Conservative complete validation and subsequent exact-domain lookup work.
    pub fn work_used(&self) -> usize {
        self.work_used
    }
    /// Conservative peak validation scratch retained in the joined caller allowance.
    pub fn reserved_bytes(&self) -> usize {
        self.reserved_bytes
    }
}

impl<'contract> TryFrom<ApplicabilityInput<'contract, '_>> for Applicability<'contract> {
    type Error = ApplicabilityError;

    /// Validate the complete captured contract once, retaining its original domain owner.
    fn try_from(input: ApplicabilityInput<'contract, '_>) -> Result<Self, Self::Error> {
        (input.checkpoint)().map_err(ApplicabilityError::Checkpoint)?;
        let contract = input.contract;
        let retained = contract
            .retained_bytes()
            .map_err(|error| ApplicabilityError::InvalidContract(error.to_string()))?;
        let work_used = retained
            .checked_add(1)
            .filter(|work| *work <= input.maximum_work)
            .ok_or(ApplicabilityError::Work)?;
        let reserved_bytes = retained
            .checked_mul(2)
            .and_then(|bytes| bytes.checked_add(MAX_CONTRACT_BYTES * 2 + size_of::<Self>()))
            .filter(|bytes| *bytes <= input.maximum_bytes)
            .ok_or(ApplicabilityError::ScratchBytes)?;
        contract
            .validate()
            .map_err(|error| ApplicabilityError::InvalidContract(error.to_string()))?;
        let mapping = contract
            .parts
            .iter()
            .find(|part| part.part == StandardPart::Mapping81)
            .filter(|part| part.edition.major == 2 && part.edition.amendment == 0)
            .map(|_| Rules::Iec81Edition2);
        (input.checkpoint)().map_err(ApplicabilityError::Checkpoint)?;
        Ok(Self {
            contract,
            mapping,
            work_used,
            reserved_bytes,
        })
    }
}

/// Owned compact path inputs borrow immutable contract identities without self-referential storage.
pub struct Documentary<'contract> {
    contract: &'contract IedContract,
    mapping: Option<Rules>,
    substitution: Vec<Substitution<'contract>>,
    reserved_bytes: usize,
    work_used: usize,
}

impl<'contract> Documentary<'contract> {
    /// Validate and convert only exact scopes in the selected domain under one caller allowance.
    pub fn compile(
        contract: &'contract IedContract,
        domain: &str,
        maximum_bytes: usize,
        maximum_work: usize,
        checkpoint: &mut dyn FnMut() -> DriverResult<()>,
    ) -> DriverResult<Self> {
        checkpoint()?;
        let applicability = Applicability::try_from(ApplicabilityInput {
            contract,
            maximum_bytes,
            maximum_work,
            checkpoint,
        })?;
        let mapping = applicability.mapping(domain)?;
        let assertion_bytes = contract
            .substitution
            .len()
            .checked_mul(size_of::<Substitution<'contract>>())
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "documentary assertion bytes".into(),
            })?;
        let mut reserved_bytes = applicability
            .reserved_bytes()
            .checked_add(size_of::<Self>())
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "documentary input bytes".into(),
            })?
            .checked_add(assertion_bytes)
            .filter(|bytes| *bytes <= maximum_bytes)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "documentary input bytes".into(),
            })?;
        let mut work_used = applicability.work_used();
        let mut substitution = Vec::new();
        substitution
            .try_reserve_exact(contract.substitution.len())
            .map_err(|_| DriverError::ResourceExhausted {
                resource: "documentary assertion allocation".into(),
            })?;
        for declaration in &contract.substitution {
            checkpoint()?;
            work_used = work_used
                .checked_add(1 + declaration.locator.len() + declaration.objects.len())
                .filter(|work| *work <= maximum_work)
                .ok_or_else(|| DriverError::ResourceExhausted {
                    resource: "documentary conversion work".into(),
                })?;
            let count = declaration
                .objects
                .iter()
                .filter(|object| object.domain == domain)
                .count();
            if count == 0 {
                continue;
            }
            reserved_bytes = reserved_bytes
                .checked_add(count * size_of::<Object<'contract>>())
                .filter(|bytes| *bytes <= maximum_bytes)
                .ok_or_else(|| DriverError::ResourceExhausted {
                    resource: "documentary scope references".into(),
                })?;
            let mut objects = Vec::new();
            objects
                .try_reserve_exact(count)
                .map_err(|_| DriverError::ResourceExhausted {
                    resource: "documentary object allocation".into(),
                })?;
            for object in declaration
                .objects
                .iter()
                .filter(|object| object.domain == domain)
            {
                checkpoint()?;
                work_used = work_used
                    .checked_add(
                        1 + object.path.len() + object.logical_node.len() + object.domain.len(),
                    )
                    .filter(|work| *work <= maximum_work)
                    .ok_or_else(|| DriverError::ResourceExhausted {
                        resource: "documentary path work".into(),
                    })?;
                let path_bytes = object.path.len() * size_of::<PathComponent>()
                    + object
                        .path
                        .iter()
                        .map(|part| part.name.len() + part.indices.len() * size_of::<u32>())
                        .sum::<usize>();
                reserved_bytes = reserved_bytes
                    .checked_add(path_bytes)
                    .filter(|bytes| *bytes <= maximum_bytes)
                    .ok_or_else(|| DriverError::ResourceExhausted {
                        resource: "documentary path retention".into(),
                    })?;
                let mut path = Vec::new();
                path.try_reserve_exact(object.path.len()).map_err(|_| {
                    DriverError::ResourceExhausted {
                        resource: "documentary path allocation".into(),
                    }
                })?;
                for part in &object.path {
                    checkpoint()?;
                    work_used = work_used
                        .checked_add(1 + part.name.len() + part.indices.len())
                        .filter(|work| *work <= maximum_work)
                        .ok_or_else(|| DriverError::ResourceExhausted {
                            resource: "documentary component work".into(),
                        })?;
                    let mut name = String::new();
                    name.try_reserve_exact(part.name.len()).map_err(|_| {
                        DriverError::ResourceExhausted {
                            resource: "documentary component name".into(),
                        }
                    })?;
                    name.push_str(&part.name);
                    let mut indices = Vec::new();
                    indices.try_reserve_exact(part.indices.len()).map_err(|_| {
                        DriverError::ResourceExhausted {
                            resource: "documentary component indices".into(),
                        }
                    })?;
                    indices.extend_from_slice(&part.indices);
                    path.push(PathComponent {
                        name: name.into_boxed_str(),
                        indices,
                    });
                }
                objects.push(Object {
                    domain: &object.domain,
                    logical_node: &object.logical_node,
                    path: path.into_boxed_slice(),
                });
            }
            substitution.push(Substitution {
                support: match declaration.support {
                    SupportDeclaration::Supported => Support::Supported,
                    SupportDeclaration::Unsupported => Support::Unsupported,
                },
                source: declaration.source.into(),
                locator: &declaration.locator,
                objects: objects.into_boxed_slice(),
            });
        }
        let actual_bytes = size_of::<Self>()
            + substitution.capacity() * size_of::<Substitution<'contract>>()
            + substitution
                .iter()
                .map(|claim| {
                    claim.objects.len() * size_of::<Object<'contract>>()
                        + claim
                            .objects
                            .iter()
                            .map(|object| {
                                object.path.len() * size_of::<PathComponent>()
                                    + object
                                        .path
                                        .iter()
                                        .map(|part| {
                                            part.name.len()
                                                + part.indices.capacity() * size_of::<u32>()
                                        })
                                        .sum::<usize>()
                            })
                            .sum::<usize>()
                })
                .sum::<usize>();
        reserved_bytes = reserved_bytes.max(actual_bytes);
        if reserved_bytes > maximum_bytes {
            return Err(DriverError::ResourceExhausted {
                resource: "documentary retained capacities".into(),
            });
        }
        checkpoint()?;
        Ok(Self {
            contract,
            mapping,
            substitution,
            reserved_bytes,
            work_used,
        })
    }

    /// Immutable complete declarations, independently assessed against actual models.
    pub fn substitution(&self) -> &[Substitution<'contract>] {
        &self.substitution
    }
    /// A missing or unsupported declared mapping edition remains unestablished.
    pub fn mapping(&self) -> Option<Rules> {
        self.mapping
    }
    /// Complete retained input reservation for the outer source compilation allowance.
    pub fn reserved_bytes(&self) -> usize {
        self.reserved_bytes
    }
    /// Work spent beyond the retained captured source catalogue.
    pub fn work_used(&self) -> usize {
        self.work_used
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_sdk::engineering::{
        declarations::{
            DocumentReference, DocumentRole, Edition, ObjectComponent, ObjectScope,
            PartDeclaration, SubstitutionDeclaration,
        },
        AssetDigest,
    };
    use std::error::Error as StdError;
    /// Exact immutable source and scope conversion keeps absence, resource denial and cancellation explicit.
    #[test]
    fn documentary_scope_conversion_retains_sources_and_one_complete_budget(
    ) -> Result<(), Box<dyn StdError>> {
        let source = AssetDigest::from([7; 32]);
        let contract = IedContract {
            manufacturer: None,
            model: None,
            firmware: None,
            domains: vec!["LD".into(), "OtherLD".into()],
            documents: vec![DocumentReference {
                digest: source,
                roles: vec![DocumentRole::Pics],
                label: "PICS original".into(),
                locator: None,
            }],
            parts: vec![],
            substitution: vec![SubstitutionDeclaration {
                support: SupportDeclaration::Unsupported,
                source,
                locator: "S17/server".into(),
                objects: vec![
                    ObjectScope {
                        domain: "LD".into(),
                        logical_node: "GGIO1".into(),
                        path: vec![ObjectComponent {
                            name: "Ind".into(),
                            indices: vec![0, 1],
                        }],
                    },
                    ObjectScope {
                        domain: "OtherLD".into(),
                        logical_node: "GGIO1".into(),
                        path: vec![ObjectComponent {
                            name: "Ind".into(),
                            indices: vec![],
                        }],
                    },
                ],
            }],
        };
        let value = Documentary::compile(&contract, "LD", 1024 * 1024, 16384, &mut || Ok(()))?;
        let applicability = Applicability::try_from(ApplicabilityInput {
            contract: &contract,
            maximum_bytes: 1024 * 1024,
            maximum_work: 16384,
            checkpoint: &mut || Ok(()),
        })?;
        assert!(matches!(
            applicability.mapping("Foreign"),
            Err(DriverError::ValidationError(_))
        ));
        for (bytes, work, expected_bytes) in [
            (applicability.reserved_bytes() - 1, 16384, true),
            (1024 * 1024, applicability.work_used() - 1, false),
        ] {
            let result = Applicability::try_from(ApplicabilityInput {
                contract: &contract,
                maximum_bytes: bytes,
                maximum_work: work,
                checkpoint: &mut || Ok(()),
            });
            assert!(matches!(
                (result, expected_bytes),
                (Err(ApplicabilityError::ScratchBytes), true)
                    | (Err(ApplicabilityError::Work), false)
            ));
        }
        let mut checkpoint_count = 0;
        assert!(matches!(
            Applicability::try_from(ApplicabilityInput {
                contract: &contract,
                maximum_bytes: 1024 * 1024,
                maximum_work: 16384,
                checkpoint: &mut || {
                    checkpoint_count += 1;
                    if checkpoint_count == 2 {
                        Err(DriverError::ServiceUnavailable)
                    } else {
                        Ok(())
                    }
                },
            }),
            Err(ApplicabilityError::Checkpoint(
                DriverError::ServiceUnavailable
            ))
        ));
        assert_eq!(value.mapping(), None);
        assert_eq!(value.substitution().len(), 1);
        let declaration = &value.substitution()[0];
        assert_eq!(declaration.source, [7; 32]);
        assert_eq!(declaration.objects.len(), 1);
        assert_eq!(declaration.objects[0].path[0].indices, [0, 1]);
        assert_eq!(declaration.locator, "S17/server");
        for (edition, expected) in [
            (
                Edition {
                    major: 2,
                    amendment: 0,
                },
                Some(Rules::Iec81Edition2),
            ),
            (
                Edition {
                    major: 2,
                    amendment: 1,
                },
                None,
            ),
            (
                Edition {
                    major: 1,
                    amendment: 0,
                },
                None,
            ),
        ] {
            let mut declared = contract.clone();
            declared.parts.push(PartDeclaration {
                part: StandardPart::Mapping81,
                edition,
                publication: "Explicit laboratory source-part applicability".into(),
                sources: vec![source],
            });
            let scoped = Documentary::compile(&declared, "LD", 1024 * 1024, 16384, &mut || Ok(()))?;
            assert_eq!(scoped.mapping(), expected);
        }
        assert!(matches!(
            Documentary::compile(&contract, "Foreign", 1024 * 1024, 16384, &mut || Ok(())),
            Err(DriverError::ValidationError(_))
        ));
        assert!(matches!(
            Documentary::compile(
                &contract,
                "LD",
                value.reserved_bytes() - 1,
                16384,
                &mut || Ok(())
            ),
            Err(DriverError::ResourceExhausted { .. })
        ));
        assert!(matches!(
            Documentary::compile(
                &contract,
                "LD",
                1024 * 1024,
                value.work_used() - 1,
                &mut || Ok(())
            ),
            Err(DriverError::ResourceExhausted { .. })
        ));
        let mut count = 0;
        Documentary::compile(&contract, "LD", 1024 * 1024, 16384, &mut || {
            count += 1;
            Ok(())
        })?;
        let mut current = 0;
        assert!(matches!(
            Documentary::compile(&contract, "LD", 1024 * 1024, 16384, &mut || {
                current += 1;
                if current == count {
                    Err(DriverError::ValidationError(
                        "expired caller authority".into(),
                    ))
                } else {
                    Ok(())
                }
            }),
            Err(DriverError::ValidationError(_))
        ));
        Ok(())
    }
}
