//! Canonical bounded documentary declarations shared by host and native source preparation.

use super::AssetDigest;
use ng_gateway_error::engineering::DeclarationError;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, mem::size_of};

/// A part-specific declaration cannot become a global device edition or runtime grant.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub enum StandardPart {
    /// Configuration description syntax and engineering files.
    Scl6,
    /// Namespace hierarchy, modelling principles and conceptual applicability.
    Semantics71,
    /// Abstract communication service semantics.
    Acsi72,
    /// Common data-class namespace.
    DataClasses73,
    /// Logical-node/data-object namespace.
    LogicalNodes74,
    /// MMS and Ethernet service mappings, including GOOSE.
    Mapping81,
}

/// Exact edition coordinates avoid floating-point and SCL-to-MMS inference.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Edition {
    /// Positive standard edition number.
    pub major: u16,
    /// Amendment coordinate, independent of a schema release.
    pub amendment: u16,
}

/// The role is attached by the operator, not inferred from arbitrary document bytes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub enum DocumentRole {
    /// Protocol implementation conformance statement.
    Pics,
    /// Protocol implementation extra information for testing.
    Pixit,
    /// Model implementation conformance statement, including private extensions.
    Mics,
    /// Technical issue implementation conformance statement.
    Tics,
    /// Device/vendor model, firmware or application documentation.
    VendorDocumentation,
    /// Applicable standards or namespace material, with its own provenance.
    StandardReference,
}

/// A declaration cites an existing immutable asset without changing its source role.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DocumentReference {
    /// Original-byte SHA-256 identifier.
    pub digest: AssetDigest,
    /// Explicit documentary purpose within this IED contract.
    pub roles: Vec<DocumentRole>,
    /// Operator label, never used as a filesystem path.
    pub label: String,
    /// Optional bounded page/clause locator; it is not machine verification.
    pub locator: Option<String>,
}

/// Vendor-declared applicability remains separate from observations and field validation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PartDeclaration {
    /// The exact IEC 61850 part owning this declaration.
    pub part: StandardPart,
    /// Declared edition/amendment, with no implied capability authorization.
    pub edition: Edition,
    /// Exact cited publication identification.
    pub publication: String,
    /// References into this contract's document list, by source digest.
    pub sources: Vec<AssetDigest>,
}

/// Exact documentary support is never an observed capability or a runtime authorization.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SupportDeclaration {
    /// The cited original explicitly claims support in the selected object scope.
    Supported,
    /// The cited original explicitly claims no support in the selected object scope.
    Unsupported,
}

/// One exact DO/SDO component preserves anonymous array indices without path aliases.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ObjectComponent {
    /// Exact original object name; dots or dollar signs are not interpreted as separators.
    pub name: String,
    /// Empty selects the whole declaration; supplied indices select exact anonymous axes.
    pub indices: Vec<u32>,
}

/// A PICS statement refers to an exact declared or explicitly indexed object scope.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ObjectScope {
    /// Exact captured MMS logical-device domain.
    pub domain: String,
    /// Exact LN instance within that domain.
    pub logical_node: String,
    /// Complete DO/SDO path, excluding the primitive service attributes.
    pub path: Vec<ObjectComponent>,
}

/// Substitution presence can use only an exact cited PICS original and object scope.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubstitutionDeclaration {
    /// Object-specific support statement; it is not a client-supplied certification flag.
    pub support: SupportDeclaration,
    /// Exact same-contract PICS original digest, retained through association capture.
    pub source: AssetDigest,
    /// Bounded original clause/page/table locator supporting this particular assertion.
    pub locator: String,
    /// Exact objects to which the cited assertion applies; no wildcard scope exists.
    pub objects: Vec<ObjectScope>,
}

/// One association's complete declaration set; empty parts means unknown, never Ed1.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IedContract {
    /// Optional declared manufacturer; absent is explicitly unknown.
    pub manufacturer: Option<String>,
    /// Optional declared device model.
    pub model: Option<String>,
    /// Optional declared firmware identifier, not an observed identity proof.
    pub firmware: Option<String>,
    /// Exact LD bindings owned by the published association.
    pub domains: Vec<String>,
    /// Immutable source references and operator-supplied documentary roles.
    pub documents: Vec<DocumentReference>,
    /// Independently declared parts; no global edition field exists.
    pub parts: Vec<PartDeclaration>,
    /// Explicit documentary substitution statements; an empty list means unknown support.
    pub substitution: Vec<SubstitutionDeclaration>,
}

impl IedContract {
    /// Complete retained allocation capacities, including every unselected part and document.
    pub fn retained_bytes(&self) -> Result<usize, DeclarationError> {
        let mut bytes = size_of::<Self>();
        let mut add = |value: usize| -> Result<(), DeclarationError> {
            bytes = bytes.checked_add(value).ok_or(DeclarationError::Invalid(
                "IED declaration retention capacity overflow",
            ))?;
            Ok(())
        };
        for value in [&self.manufacturer, &self.model, &self.firmware]
            .into_iter()
            .flatten()
        {
            add(value.capacity())?;
        }
        add(self
            .domains
            .capacity()
            .checked_mul(size_of::<String>())
            .ok_or(DeclarationError::Invalid(
                "IED domain retention capacity overflow",
            ))?)?;
        for value in &self.domains {
            add(value.capacity())?;
        }
        add(self
            .documents
            .capacity()
            .checked_mul(size_of::<DocumentReference>())
            .ok_or(DeclarationError::Invalid(
                "IED document retention capacity overflow",
            ))?)?;
        for value in &self.documents {
            add(value
                .roles
                .capacity()
                .checked_mul(size_of::<DocumentRole>())
                .ok_or(DeclarationError::Invalid(
                    "IED role retention capacity overflow",
                ))?)?;
            add(value.label.capacity())?;
            if let Some(locator) = &value.locator {
                add(locator.capacity())?;
            }
        }
        add(self
            .parts
            .capacity()
            .checked_mul(size_of::<PartDeclaration>())
            .ok_or(DeclarationError::Invalid(
                "IED part retention capacity overflow",
            ))?)?;
        for value in &self.parts {
            add(value.publication.capacity())?;
            add(value
                .sources
                .capacity()
                .checked_mul(size_of::<AssetDigest>())
                .ok_or(DeclarationError::Invalid(
                    "IED source retention capacity overflow",
                ))?)?;
        }
        add(self
            .substitution
            .capacity()
            .checked_mul(size_of::<SubstitutionDeclaration>())
            .ok_or(DeclarationError::Invalid("substitution retention overflow"))?)?;
        for declaration in &self.substitution {
            add(declaration.locator.capacity())?;
            add(declaration
                .objects
                .capacity()
                .checked_mul(size_of::<ObjectScope>())
                .ok_or(DeclarationError::Invalid(
                    "substitution scope retention overflow",
                ))?)?;
            for object in &declaration.objects {
                add(object.domain.capacity())?;
                add(object.logical_node.capacity())?;
                add(object
                    .path
                    .capacity()
                    .checked_mul(size_of::<ObjectComponent>())
                    .ok_or(DeclarationError::Invalid(
                        "substitution path retention overflow",
                    ))?)?;
                for component in &object.path {
                    add(component.name.capacity())?;
                    add(component
                        .indices
                        .capacity()
                        .checked_mul(size_of::<u32>())
                        .ok_or(DeclarationError::Invalid(
                            "substitution index retention overflow",
                        ))?)?;
                }
            }
        }
        Ok(bytes)
    }

    /// Bound every field and relationship before database access or source lookup.
    pub fn validate(&self) -> Result<(), DeclarationError> {
        if self.domains.is_empty()
            || self.domains.len() > 256
            || self.documents.len() > 32
            || self.parts.len() > 6
            || self.substitution.len() > 32
        {
            return Err(DeclarationError::Invalid(
                "IED contract exceeds its domain/document/part count bounds",
            ));
        }
        for value in [&self.manufacturer, &self.model, &self.firmware]
            .into_iter()
            .flatten()
        {
            text(value, 256)?;
        }
        let mut domains = BTreeSet::new();
        for domain in &self.domains {
            if domain.is_empty()
                || domain.len() > 255
                || !domain
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                || !domains.insert(domain)
            {
                return Err(DeclarationError::Invalid(
                    "IED contract requires unique exact native domains",
                ));
            }
        }
        let mut sources = BTreeSet::new();
        for document in &self.documents {
            if !sources.insert(document.digest) {
                return Err(DeclarationError::Invalid(
                    "IED contract document digest is duplicated",
                ));
            }
            if document.roles.is_empty()
                || document.roles.len() > 6
                || document.roles.iter().collect::<BTreeSet<_>>().len() != document.roles.len()
            {
                return Err(DeclarationError::Invalid(
                    "IED document requires unique explicit documentary roles",
                ));
            }
            text(&document.label, 256)?;
            if let Some(locator) = &document.locator {
                text(locator, 256)?;
            }
        }
        let mut parts = BTreeSet::new();
        for declaration in &self.parts {
            if !parts.insert(&declaration.part)
                || declaration.edition.major == 0
                || declaration.edition.major > 99
                || declaration.edition.amendment > 99
                || declaration.sources.is_empty()
                || declaration.sources.len() > 32
            {
                return Err(DeclarationError::Invalid(
                    "IED part declaration is duplicated, unbounded or unsupported by sources",
                ));
            }
            text(&declaration.publication, 256)?;
            let mut used = BTreeSet::new();
            for source in &declaration.sources {
                if !sources.contains(source) || !used.insert(source) {
                    return Err(DeclarationError::Invalid(
                        "IED part source must name a unique attached immutable document",
                    ));
                }
            }
        }
        let mut selected = BTreeSet::new();
        let mut scope_count = 0usize;
        for declaration in &self.substitution {
            text(&declaration.locator, 256)?;
            if declaration.objects.is_empty()
                || declaration.objects.len() > 256
                || !self.documents.iter().any(|document| {
                    document.digest == declaration.source
                        && document.roles.contains(&DocumentRole::Pics)
                })
            {
                return Err(DeclarationError::Invalid("substitution assertion requires an exact attached PICS original and nonempty scopes"));
            }
            for object in &declaration.objects {
                scope_count = scope_count.checked_add(1).ok_or(DeclarationError::Invalid(
                    "substitution scope count overflow",
                ))?;
                if scope_count > 256
                    || !domains.contains(&object.domain)
                    || object.path.is_empty()
                    || object.path.len() > 64
                    || !selected.insert(object)
                {
                    return Err(DeclarationError::Invalid(
                        "substitution object scopes are duplicated, unbounded or foreign",
                    ));
                }
                identifier(&object.logical_node)?;
                for component in &object.path {
                    identifier(&component.name)?;
                    if component.indices.len() > 64 {
                        return Err(DeclarationError::Invalid(
                            "substitution component exceeds its index count",
                        ));
                    }
                }
            }
        }
        // This bound also applies to durable projections, independent of historical mappings.
        if serde_json::to_vec(self)?.len() > MAX_CONTRACT_BYTES {
            return Err(DeclarationError::Invalid(
                "IED contract exceeds its encoded byte bound",
            ));
        }
        Ok(())
    }
}

/// One complete association contract has a bounded independent detail projection.
pub const MAX_CONTRACT_BYTES: usize = 128 * 1024;

/// One bounded declaration text; controls are never accepted into labels or locators.
fn text(value: &str, maximum: usize) -> Result<(), DeclarationError> {
    if value.is_empty() || value.len() > maximum || value.chars().any(char::is_control) {
        return Err(DeclarationError::Invalid(
            "IED declaration text is empty, too long or contains controls",
        ));
    }
    Ok(())
}

/// Exact documentary object grammar excludes wildcard and path separator aliases.
fn identifier(value: &str) -> Result<(), DeclarationError> {
    if value.is_empty()
        || value.len() > 255
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(DeclarationError::Invalid(
            "documentary object identifier is empty, unbounded or contains separators",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as StdError;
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
    fn substitution_claims_require_pics_originals_unique_exact_scope_and_complete_retention(
    ) -> Result<(), Box<dyn StdError>> {
        let mut contract = declared();
        let source = contract.documents[0].digest;
        contract.substitution = vec![SubstitutionDeclaration {
            support: SupportDeclaration::Unsupported,
            source,
            locator: "Table S17; server column".into(),
            objects: vec![ObjectScope {
                domain: "IEDLD1".into(),
                logical_node: "GGIO1".into(),
                path: vec![ObjectComponent {
                    name: "Ind1".into(),
                    indices: vec![0],
                }],
            }],
        }];
        contract.validate()?;
        let bytes = contract.retained_bytes()?;
        let roundtrip = serde_json::from_slice::<IedContract>(&serde_json::to_vec(&contract)?)?;
        assert_eq!(roundtrip, contract);
        for case in 0..8 {
            let mut invalid = contract.clone();
            match case {
                0 => invalid.documents[0].roles = vec![DocumentRole::VendorDocumentation],
                1 => invalid.substitution[0].source = AssetDigest::from([99; 32]),
                2 => invalid.substitution[0].locator.clear(),
                3 => invalid.substitution[0].objects[0].domain = "ForeignLD".into(),
                4 => invalid.substitution[0].objects[0].path[0].name = "Ind.*".into(),
                5 => invalid.substitution[0].objects[0].path.clear(),
                6 => invalid.substitution[0]
                    .objects
                    .push(contract.substitution[0].objects[0].clone()),
                _ => invalid.substitution[0].objects[0].path[0].indices = vec![0; 65],
            }
            assert!(invalid.validate().is_err(), "case{case}");
        }
        contract.substitution[0].locator.reserve(4096);
        contract.substitution[0].objects[0].path[0]
            .indices
            .reserve(32);
        assert!(contract.retained_bytes()? > bytes + 4096);
        let mut old_shape = serde_json::to_value(contract)?;
        old_shape
            .as_object_mut()
            .ok_or("object missing")?
            .remove("substitution");
        assert!(
            serde_json::from_value::<IedContract>(old_shape).is_err(),
            "the canonical wire contract has no legacy default path"
        );
        Ok(())
    }

    #[test]
    fn incomplete_parts_remain_unknown_and_combined_original_has_multiple_roles(
    ) -> Result<(), Box<dyn StdError>> {
        let contract = declared();
        contract.validate()?;
        let bytes = serde_json::to_vec(&contract)?;
        assert_eq!(serde_json::from_slice::<IedContract>(&bytes)?, contract);
        assert_eq!(contract.parts.len(), 1);
        let mut unknown = contract;
        unknown.parts.clear();
        unknown.validate()?;
        assert!(unknown.parts.is_empty());
        Ok(())
    }

    #[test]
    fn all_six_parts_are_independent_and_71_never_fills_other_editions(
    ) -> Result<(), Box<dyn StdError>> {
        let mut contract = declared();
        let source = contract.documents[0].digest;
        contract.parts = [
            StandardPart::Scl6,
            StandardPart::Semantics71,
            StandardPart::Acsi72,
            StandardPart::DataClasses73,
            StandardPart::LogicalNodes74,
            StandardPart::Mapping81,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, part)| PartDeclaration {
            part,
            edition: Edition {
                major: 2,
                amendment: if index % 2 == 0 { 0 } else { 1 },
            },
            publication: format!("Explicit independent part {index}"),
            sources: vec![source],
        })
        .collect();
        contract.validate()?;
        assert_eq!(
            serde_json::from_slice::<IedContract>(&serde_json::to_vec(&contract)?)?,
            contract
        );
        contract
            .parts
            .retain(|part| part.part == StandardPart::Semantics71);
        contract.validate()?;
        assert_eq!(contract.parts.len(), 1);
        assert!(contract
            .parts
            .iter()
            .all(|part| part.part != StandardPart::Acsi72 && part.part != StandardPart::Mapping81));
        Ok(())
    }

    #[test]
    fn invalid_relations_and_duplicate_declarations_fail_closed() {
        let mut changed = declared();
        let mut duplicate = changed.documents[0].clone();
        duplicate.label = "Same original under a different title".into();
        changed.documents.push(duplicate);
        assert!(matches!(
            changed.validate(),
            Err(DeclarationError::Invalid(
                "IED contract document digest is duplicated"
            ))
        ));

        for case in 0..9 {
            let mut contract = declared();
            match case {
                0 => contract.domains.push("IEDLD1".into()),
                1 => contract.domains.clear(),
                2 => contract.documents[0].roles.clear(),
                3 => contract.documents[0].roles.push(DocumentRole::Pics),
                4 => contract.parts[0].sources = vec![AssetDigest::from([2; 32])],
                5 => {
                    let source = contract.parts[0].sources[0];
                    contract.parts[0].sources.push(source);
                }
                6 => contract.parts.push(contract.parts[0].clone()),
                7 => contract.parts[0].edition.major = 0,
                _ => contract.documents[0].label = "label\nforged".into(),
            }
            assert!(contract.validate().is_err(), "case {case}");
        }
    }

    #[test]
    fn retained_capacities_include_unselected_fields_and_vector_spare(
    ) -> Result<(), Box<dyn StdError>> {
        let mut contract = declared();
        let first = contract.retained_bytes()?;
        contract.documents[0].label.reserve(4096);
        contract.parts[0].sources.reserve(32);
        contract.domains.reserve(16);
        contract.validate()?;
        assert!(contract.retained_bytes()? > first + 4096);
        Ok(())
    }

    #[test]
    fn clients_cannot_submit_verification_or_global_edition_authority(
    ) -> Result<(), Box<dyn StdError>> {
        for field in [
            "verified",
            "serverEdition",
            "capabilities",
            "associationEpoch",
        ] {
            let mut json = serde_json::to_value(declared())?;
            json[field] = serde_json::json!(true);
            assert!(
                serde_json::from_value::<IedContract>(json).is_err(),
                "{field}"
            );
        }
        let mut json = serde_json::to_value(declared())?;
        json["parts"][0]["verified"] = serde_json::json!(true);
        assert!(serde_json::from_value::<IedContract>(json).is_err());
        Ok(())
    }
}
