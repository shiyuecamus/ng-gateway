//! Canonical exact original namespace selections shared by Core and native preparation.

use super::AssetDigest;
use serde::{Deserialize, Serialize};

/// Explicit original namespace basis; empty selection grants no namespace qualification.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NamespaceBasis {
    /// Explicit inspected declaration rules; this is separate from every device publication edition.
    pub rules: NamespaceRules,
    /// Independently selected inspected presence publication; omission is never defaulted.
    pub presence_rules: PresenceRules,
    /// Exact immutable data namespace originals; no latest-release or role sniffing exists.
    pub data: Vec<AssetDigest>,
    /// Exact service/applicability/data combinations, never all available service candidates.
    pub services: Vec<NamespaceService>,
}

impl NamespaceBasis {
    /// Validate exact independent originals without assigning runtime qualification to an empty basis.
    pub fn validate(
        &self,
        declaration: AssetDigest,
        observation: AssetDigest,
    ) -> Result<(), &'static str> {
        if self
            .data
            .len()
            .saturating_add(self.services.len().saturating_mul(2))
            > 64
        {
            return Err("namespace basis exceeds its complete original count");
        }
        let mut seen = std::collections::BTreeMap::new();
        for digest in &self.data {
            if seen.insert(*digest, super::NsdRole::Data).is_some()
                || [declaration, observation].contains(digest)
            {
                return Err("namespace data originals must be independent and unique");
            }
        }
        for binding in &self.services {
            if !self.data.contains(&binding.data)
                || seen
                    .insert(binding.service, super::NsdRole::Service)
                    .is_some()
                || seen
                    .insert(binding.applicability, super::NsdRole::Applicability)
                    .is_some_and(|role| role != super::NsdRole::Applicability)
                || [declaration, observation].contains(&binding.service)
                || [declaration, observation].contains(&binding.applicability)
                || binding.primitives.len() > 2
            {
                return Err("namespace service/applicability binding is ambiguous or unpinned");
            }
            if binding
                .primitives
                .iter()
                .enumerate()
                .any(|(index, value)| binding.primitives[..index].contains(value))
            {
                return Err("namespace mapping primitives are repeated");
            }
        }
        Ok(())
    }
}

/// Original publication basis for declaration-only namespace and presence assessment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NamespaceRules {
    /// IEC 61850-7-1:2011 clauses 13.3 and 13.4, independently of presence conditions.
    Iec71Edition2,
}

/// Inspected condition publications do not claim complete device or standard qualification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PresenceRules {
    /// Informative IEC TR 61850-90-10:2017 Annex B Table B.1.
    Tr9010Edition1,
    /// Inspected IEC 61850-7-1:2011/AMD1:2020 conditions and the published Part 7-2 MO rule.
    Iec71Amendment2020,
}

/// Original mapping profile facts are independent of native capability and source edition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MappingPrimitive {
    /// Six-octet L2 destination address representation.
    Octet6,
    /// Sixteen-octet explicitly selected IP address representation.
    Octet16,
}

/// One explicitly selected service mapping retains its own original applicability file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NamespaceService {
    /// Actual immutable ServiceNS original digest.
    pub service: AssetDigest,
    /// Actual immutable ApplicableServiceNS original digest.
    pub applicability: AssetDigest,
    /// Exact selected data original whose import chain supplies ACSI definitions.
    pub data: AssetDigest,
    /// Explicit mapping representations, not inferred from a SCL bType or namespace filename.
    pub primitives: Vec<MappingPrimitive>,
}

#[cfg(test)]
mod tests {
    use super::{NamespaceBasis, NamespaceRules, NamespaceService, PresenceRules};
    use crate::engineering::AssetDigest;

    /// One applicability original may cover distinct services; cross-role or duplicate service owners cannot.
    #[test]
    fn shared_applicability_retains_one_role_without_permitting_owner_substitution() {
        let digest = |value| AssetDigest::from([value; 32]);
        let basis = NamespaceBasis {
            rules: NamespaceRules::Iec71Edition2,
            presence_rules: PresenceRules::Tr9010Edition1,
            data: vec![digest(3)],
            services: vec![
                NamespaceService {
                    service: digest(4),
                    applicability: digest(6),
                    data: digest(3),
                    primitives: vec![],
                },
                NamespaceService {
                    service: digest(5),
                    applicability: digest(6),
                    data: digest(3),
                    primitives: vec![],
                },
            ],
        };
        assert_eq!(basis.validate(digest(1), digest(2)), Ok(()));
        for (service, applicability) in [
            (digest(4), digest(6)),
            (digest(6), digest(7)),
            (digest(7), digest(4)),
            (digest(7), digest(3)),
        ] {
            let mut changed = basis.clone();
            changed.services[1].service = service;
            changed.services[1].applicability = applicability;
            assert!(changed.validate(digest(1), digest(2)).is_err());
        }
    }
}
