//! Stable engineering authority and complete physical exclusion footprints.
//!
//! Routes, editable point keys, configuration generations and association epochs are
//! authorization snapshots, never components of a physical exclusion identity.

use serde::{de::Error as DeserializeError, Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    io::{Error as IoError, Result as StdResult, Write},
    str::FromStr,
};
use thiserror::Error;
use uuid::Uuid;

/// Engineering-owned identity for one physical control authority.
/// Creating this identifier does not verify a device or its network routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "Uuid", into = "Uuid")]
pub struct PhysicalAuthorityId(Uuid);

impl TryFrom<Uuid> for PhysicalAuthorityId {
    type Error = ControlBindingError;
    fn try_from(value: Uuid) -> Result<Self, Self::Error> {
        if value.is_nil() {
            return Err(ControlBindingError::InvalidAuthority);
        }
        Ok(Self(value))
    }
}

impl From<PhysicalAuthorityId> for Uuid {
    fn from(value: PhysicalAuthorityId) -> Self {
        value.0
    }
}

impl FromStr for PhysicalAuthorityId {
    type Err = ControlBindingError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(Uuid::parse_str(value).map_err(|_| ControlBindingError::InvalidAuthority)?)
    }
}

impl Display for PhysicalAuthorityId {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        self.0.fmt(formatter)
    }
}

/// One protocol-declared resource or address interval in an engineering coordinate space.
/// Cross-protocol aliases must include a shared engineered object claim; different
/// spaces alone do not prove that physical side effects are independent.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum ControlFootprint {
    /// A complete opaque protocol object, such as a verified IEC 61850 control DO.
    Object { space: String, key: String },
    /// Half-open address interval. The coordinate space defines the address unit.
    Range {
        space: String,
        #[serde(
            serialize_with = "serialize_address",
            deserialize_with = "deserialize_address"
        )]
        start: u64,
        #[serde(
            rename = "endExclusive",
            serialize_with = "serialize_address",
            deserialize_with = "deserialize_address"
        )]
        end_exclusive: u64,
    },
    /// A known operation affecting the entire authority, such as device restart.
    /// This is never a fallback for a command with an unknown physical footprint.
    WholeAuthority,
}

impl ControlFootprint {
    /// Check the canonical coordinates of a physical claim.
    fn validate(&self) -> Result<(), ControlBindingError> {
        match self {
            Self::Object { space, key } => {
                validate_space(space)?;
                if key.trim().is_empty() || key.chars().any(char::is_control) {
                    return Err(ControlBindingError::InvalidObject);
                }
            }
            Self::Range {
                space,
                start,
                end_exclusive,
            } => {
                validate_space(space)?;
                if start >= end_exclusive || *end_exclusive > i64::MAX as u64 {
                    return Err(ControlBindingError::InvalidRange);
                }
            }
            Self::WholeAuthority => {}
        }
        Ok(())
    }

    /// Test exclusion overlap within the same physical authority.
    pub fn overlaps(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::WholeAuthority, _) | (_, Self::WholeAuthority) => true,
            (
                Self::Object {
                    space: left_space,
                    key: left,
                },
                Self::Object {
                    space: right_space,
                    key: right,
                },
            ) => left_space == right_space && left == right,
            (
                Self::Range {
                    space: left_space,
                    start: left_start,
                    end_exclusive: left_end,
                },
                Self::Range {
                    space: right_space,
                    start: right_start,
                    end_exclusive: right_end,
                },
            ) => left_space == right_space && left_start < right_end && right_start < left_end,
            _ => false,
        }
    }
}

/// The complete exclusion set for one prepared driver operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ControlBinding {
    pub authority_id: PhysicalAuthorityId,
    pub footprints: Vec<ControlFootprint>,
    /// Minimum completion guarantee, derived from the verified protocol model.
    pub requires_termination: bool,
    /// The verified control model retains a remote selection after Operate.
    /// Terminal evidence is withheld until a separately granted Cancel releases it.
    pub requires_release: bool,
}

impl ControlBinding {
    /// Only native owners with a governed selection-release path support operator cancellation.
    /// Runtime state separately prohibits cancellation after an Operate or Cancel grant.
    pub fn supports_operator_cancellation(&self) -> bool {
        matches!(self.footprints.as_slice(), [ControlFootprint::Object { space, .. }] if space == "iec61850.mms.control")
            || (self.requires_termination
                && !self.requires_release
                && !self.footprints.is_empty()
                && self.footprints.iter().all(|footprint| {
                    matches!(footprint,
                    ControlFootprint::Object { space, .. } if space == "iec104.ca-ioa")
                }))
    }

    /// Recheck a fresh execution plan against the admitted scope without inventing limits.
    /// The completion profile must remain identical; a range union may contain no gaps.
    pub fn covers(&self, actual: &Self) -> bool {
        if self.authority_id != actual.authority_id
            || self.requires_termination != actual.requires_termination
            || self.requires_release != actual.requires_release
            || self.footprints.is_empty()
            || actual.footprints.is_empty()
            || self
                .footprints
                .iter()
                .chain(&actual.footprints)
                .any(|footprint| footprint.validate().is_err())
        {
            return false;
        }
        let whole = self.footprints.contains(&ControlFootprint::WholeAuthority);
        actual.footprints.iter().all(|footprint| {
            if whole {
                return true;
            }
            match footprint {
                ControlFootprint::WholeAuthority => false,
                ControlFootprint::Object { .. } => self.footprints.contains(footprint),
                ControlFootprint::Range {
                    space,
                    start,
                    end_exclusive,
                } => {
                    let mut covered = *start;
                    while covered < *end_exclusive {
                        let next = self
                            .footprints
                            .iter()
                            .filter_map(|grant| match grant {
                                ControlFootprint::Range {
                                    space: grant_space,
                                    start: grant_start,
                                    end_exclusive: grant_end,
                                } if grant_space == space
                                    && *grant_start <= covered
                                    && *grant_end > covered =>
                                {
                                    Some(*grant_end)
                                }
                                _ => None,
                            })
                            .max();
                        match next {
                            Some(next) => covered = next,
                            None => return false,
                        }
                    }
                    true
                }
            }
        })
    }

    /// Validate the original count, encoded-byte and coordinate rules without allocating a copy.
    pub fn validate(
        &self,
        max_footprints: usize,
        max_bytes: usize,
    ) -> Result<(), ControlBindingError> {
        if max_footprints == 0 || max_bytes == 0 {
            return Err(ControlBindingError::InvalidLimits);
        }
        if self.footprints.is_empty() {
            return Err(ControlBindingError::EmptyFootprint);
        }
        if self.footprints.len() > max_footprints {
            return Err(ControlBindingError::TooManyFootprints);
        }
        let mut counter = BindingSize {
            bytes: 0,
            limit: max_bytes,
        };
        serde_json::to_writer(&mut counter, &self)
            .map_err(|_| ControlBindingError::ByteLimitExceeded)?;
        for footprint in &self.footprints {
            footprint.validate()?;
        }
        Ok(())
    }

    /// Validate before allocation, then normalize the union into stable, bounded claims.
    pub fn normalize(
        mut self,
        max_footprints: usize,
        max_bytes: usize,
    ) -> Result<Self, ControlBindingError> {
        self.validate(max_footprints, max_bytes)?;
        if self.footprints.contains(&ControlFootprint::WholeAuthority) {
            self.footprints = vec![ControlFootprint::WholeAuthority];
            return Ok(self);
        }
        self.footprints.sort_unstable();
        self.footprints.dedup();
        let mut normalized = Vec::with_capacity(self.footprints.len());
        for footprint in self.footprints {
            if let (
                Some(ControlFootprint::Range {
                    space: previous_space,
                    end_exclusive: previous_end,
                    ..
                }),
                ControlFootprint::Range {
                    space,
                    start,
                    end_exclusive,
                },
            ) = (normalized.last_mut(), &footprint)
            {
                if previous_space == space && *start <= *previous_end {
                    *previous_end = (*previous_end).max(*end_exclusive);
                    continue;
                }
            }
            normalized.push(footprint);
        }
        self.footprints = normalized;
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ControlBindingError {
    #[error("physical authority must be a non-nil UUID")]
    InvalidAuthority,
    #[error("physical coordinate space is empty or noncanonical")]
    InvalidSpace,
    #[error("physical object key is empty or contains control characters")]
    InvalidObject,
    #[error("physical range requires 0 <= start < endExclusive <= i64::MAX")]
    InvalidRange,
    #[error("a control operation must declare its complete physical footprint")]
    EmptyFootprint,
    #[error("control footprint count exceeds its configured limit")]
    TooManyFootprints,
    #[error("control binding exceeds its encoded byte budget")]
    ByteLimitExceeded,
    #[error("control binding limits must be positive")]
    InvalidLimits,
}

fn validate_space(space: &str) -> Result<(), ControlBindingError> {
    if space.is_empty() || space.trim() != space || space.chars().any(char::is_control) {
        return Err(ControlBindingError::InvalidSpace);
    }
    Ok(())
}

fn serialize_address<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

fn deserialize_address<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let value = String::deserialize(deserializer)?;
    let parsed = value.parse::<u64>().map_err(DeserializeError::custom)?;
    if parsed.to_string() != value {
        return Err(DeserializeError::custom(
            "address must be canonical unsigned decimal text",
        ));
    }
    Ok(parsed)
}

struct BindingSize {
    bytes: usize,
    limit: usize,
}
impl Write for BindingSize {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.bytes = self
            .bytes
            .checked_add(bytes.len())
            .filter(|count| *count <= self.limit)
            .ok_or_else(|| IoError::other("control binding bytes exceeded"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    /// Cancellation support follows the complete physical scope and native completion profile.
    #[test]
    fn cancellation_admits_iec104_object_batches_without_widening_other_profiles(
    ) -> Result<(), Box<dyn Error>> {
        let object = |space: &str, key: &str| ControlFootprint::Object {
            space: space.into(),
            key: key.into(),
        };
        let mut binding = ControlBinding {
            authority_id: Uuid::new_v4().try_into()?,
            footprints: vec![
                object("iec104.ca-ioa", "[1,7]"),
                object("iec104.ca-ioa", "[1,8]"),
            ],
            requires_termination: true,
            requires_release: false,
        };
        assert!(binding.supports_operator_cancellation());
        binding.requires_release = true;
        assert!(!binding.supports_operator_cancellation());
        binding.requires_release = false;
        binding.requires_termination = false;
        assert!(!binding.supports_operator_cancellation());
        binding.requires_termination = true;
        binding.footprints.push(object("another.protocol", "7"));
        assert!(!binding.supports_operator_cancellation());
        binding.footprints = vec![ControlFootprint::WholeAuthority];
        assert!(!binding.supports_operator_cancellation());
        binding.footprints.clear();
        assert!(!binding.supports_operator_cancellation());
        binding.footprints = vec![object("iec61850.mms.control", "Plant/GGIO1$CO$SPCSO1")];
        assert!(binding.supports_operator_cancellation());
        binding
            .footprints
            .push(object("iec61850.mms.control", "Plant/GGIO1$CO$SPCSO2"));
        assert!(!binding.supports_operator_cancellation());
        Ok(())
    }

    #[test]
    fn overlapping_ranges_are_normalized_without_changing_exclusion_semantics(
    ) -> Result<(), Box<dyn Error>> {
        let binding = ControlBinding {
            authority_id: Uuid::new_v4().try_into()?,
            requires_termination: false,
            requires_release: false,
            footprints: vec![range(11, 14), range(10, 12), range(14, 15), range(10, 12)],
        }
        .normalize(4, 4096)?;
        assert_eq!(binding.footprints, vec![range(10, 15)]);
        assert!(binding.footprints[0].overlaps(&range(14, 16)));
        assert!(!binding.footprints[0].overlaps(&range(15, 16)));
        assert!(ControlFootprint::WholeAuthority.overlaps(&range(0, 1)));
        Ok(())
    }

    #[test]
    fn footprints_are_strict_and_addresses_remain_exact() -> Result<(), Box<dyn Error>> {
        assert!(PhysicalAuthorityId::try_from(Uuid::nil()).is_err());
        let footprint = range(9_007_199_254_740_993, 9_007_199_254_740_994);
        let encoded = serde_json::to_value(&footprint)?;
        assert_eq!(encoded["start"], "9007199254740993");
        assert_eq!(
            serde_json::from_value::<ControlFootprint>(encoded)?,
            footprint
        );
        assert!(serde_json::from_value::<ControlFootprint>(
            serde_json::json!({"kind":"range","space":"register","start":1,"endExclusive":"2"})
        )
        .is_err());
        Ok(())
    }

    fn range(start: u64, end_exclusive: u64) -> ControlFootprint {
        ControlFootprint::Range {
            space: "register".into(),
            start,
            end_exclusive,
        }
    }

    #[test]
    fn invalid_footprints_keep_precedence() -> Result<(), Box<dyn Error>> {
        let grant = ControlBinding {
            authority_id: Uuid::new_v4().try_into()?,
            footprints: vec![ControlFootprint::WholeAuthority],
            requires_termination: false,
            requires_release: false,
        };
        for (footprint, expected) in [
            (
                ControlFootprint::Object {
                    space: String::new(),
                    key: String::new(),
                },
                ControlBindingError::InvalidSpace,
            ),
            (
                ControlFootprint::Object {
                    space: "register".into(),
                    key: " \n".into(),
                },
                ControlBindingError::InvalidObject,
            ),
            (
                ControlFootprint::Range {
                    space: " register".into(),
                    start: 8,
                    end_exclusive: 2,
                },
                ControlBindingError::InvalidSpace,
            ),
            (range(9, 9), ControlBindingError::InvalidRange),
            (
                range(i64::MAX as u64, i64::MAX as u64 + 1),
                ControlBindingError::InvalidRange,
            ),
        ] {
            let invalid = ControlBinding {
                footprints: vec![footprint],
                ..grant.clone()
            };
            assert_eq!(invalid.validate(1, 4096), Err(expected));
            assert_eq!(
                invalid.validate(1, 8),
                Err(ControlBindingError::ByteLimitExceeded)
            );
            assert!(!grant.covers(&invalid));
            assert!(!invalid.covers(&grant));
        }
        Ok(())
    }

    #[test]
    fn execution_coverage_rejects_gaps_profile_changes_and_unreserved_targets(
    ) -> Result<(), Box<dyn Error>> {
        let mut grant = ControlBinding {
            authority_id: Uuid::new_v4().try_into()?,
            requires_termination: false,
            requires_release: false,
            footprints: vec![range(0, 8), range(8, 16)],
        };
        let mut actual = ControlBinding {
            footprints: vec![range(2, 14)],
            ..grant.clone()
        };
        assert!(grant.covers(&actual));
        grant.footprints = vec![range(0, 8), range(9, 16)];
        assert!(!grant.covers(&actual));
        grant.footprints = vec![ControlFootprint::WholeAuthority];
        assert!(grant.covers(&actual));
        actual.requires_termination = true;
        assert!(!grant.covers(&actual));
        actual.requires_termination = false;
        actual.authority_id = Uuid::new_v4().try_into()?;
        assert!(!grant.covers(&actual));
        Ok(())
    }
}
