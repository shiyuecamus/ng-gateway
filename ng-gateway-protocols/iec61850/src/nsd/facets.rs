//! Original XSD whitespace facets apply after XML character-reference normalization.
//! Semantic values may change; the caller retains unchanged original bytes and digests.

use super::{charge, spend, Error, Kind, Limits};
use crate::xml::Attribute;

/// Only XML Schema whitespace participates in replacement or collapsing.
pub(super) fn whitespace(character: char) -> bool {
    matches!(character, '\t' | '\n' | '\r' | ' ')
}

/// Attribute facets follow the published NSD/IECCopyright schema ancestry.
/// Unknown attributes retain their XML value; the actual XSD rejects them at host admission.
fn collapses(kind: Kind, name: &str) -> bool {
    match name {
        "name" => !matches!(
            kind,
            Kind::Literal | Kind::PresenceCondition | Kind::Abbreviation
        ),
        "abbreviation"
        | "base"
        | "cdc"
        | "date"
        | "dependencyType"
        | "fc"
        | "inheritedFrom"
        | "kind"
        | "lang"
        | "literalVal"
        | "maxIndexAttribute"
        | "maxValue"
        | "minIndex"
        | "minValue"
        | "namespaceType"
        | "nsdRelease"
        | "nsdRevision"
        | "nsdVersion"
        | "publicationStage"
        | "realize"
        | "release"
        | "revision"
        | "sizeAttribute"
        | "type"
        | "typeKind"
        | "umlDate"
        | "umlVersion"
        | "underlyingControlType"
        | "underlyingType"
        | "underlyingTypeKind"
        | "variant"
        | "version"
        | "canHaveLOG"
        | "dchg"
        | "deprecated"
        | "dupd"
        | "enumParameterized"
        | "informative"
        | "isArray"
        | "isExtension"
        | "qchg"
        | "statistics"
        | "transient"
        | "typeKindParameterized" => true,
        _ => false,
    }
}

/// Only schema-declared normalizedString attributes have the replace facet.
fn replaces(name: &str) -> bool {
    matches!(
        name,
        "appVersion"
            | "argument"
            | "cb"
            | "changesID"
            | "defaultValue"
            | "descID"
            | "dsPresCond"
            | "dsPresCondArgs"
            | "dsPresCondArgsID"
            | "id"
            | "mergedNamespaces"
            | "name"
            | "presCond"
            | "presCondArgs"
            | "presCondArgsID"
            | "titleID"
            | "uri"
    )
}

/// Canonicalization accounts for the complete scan and simultaneous allocation before mutation.
pub(super) fn normalize(
    kind: Kind,
    offset: usize,
    attributes: &mut [Attribute],
    charged: &mut usize,
    work: &mut usize,
    limits: Limits,
    checkpoint: &mut dyn FnMut() -> Result<(), Error>,
) -> Result<(), Error> {
    for attribute in attributes {
        spend(
            work,
            1 + attribute.name.len() + attribute.value.len().saturating_mul(2),
            limits.max_work,
            checkpoint,
        )?;
        let collapse = collapses(kind, &attribute.name);
        if !collapse && !replaces(&attribute.name) {
            continue;
        }
        let bytes = attribute.value.as_bytes();
        let mut previous_space = false;
        let mut changed = false;
        for (index, byte) in bytes.iter().enumerate() {
            let space = matches!(byte, b' ' | b'\t' | b'\n' | b'\r');
            changed |= matches!(byte, b'\t' | b'\n' | b'\r')
                || collapse && space && (index == 0 || index + 1 == bytes.len() || previous_space);
            previous_space = space;
        }
        if changed {
            charge(charged, attribute.value.len(), limits.max_bytes)?;
            let mut value = String::new();
            value
                .try_reserve_exact(attribute.value.len())
                .map_err(|_| Error::Capacity {
                    resource: "NSD facet allocation",
                    limit: limits.max_bytes,
                })?;
            if value.capacity() > attribute.value.len() {
                charge(
                    charged,
                    value.capacity() - attribute.value.len(),
                    limits.max_bytes,
                )?;
            }
            let mut pending_space = false;
            for character in attribute.value.chars() {
                if collapse && whitespace(character) {
                    pending_space = !value.is_empty();
                    continue;
                }
                if pending_space {
                    value.push(' ');
                    pending_space = false;
                }
                value.push(if matches!(character, '\t' | '\n' | '\r') {
                    ' '
                } else {
                    character
                });
            }
            // Shrinking into a box may allocate while the string and old attribute are still live.
            charge(charged, value.len(), limits.max_bytes)?;
            attribute.value = value.into_boxed_str();
        }
        // XSD unsigned types require decimal digits; Rust integer parsing also accepts '+'.
        if matches!(
            attribute.name.as_ref(),
            "version" | "release" | "nsdVersion" | "nsdRelease" | "minIndex"
        ) && (attribute.value.is_empty()
            || !attribute.value.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return Err(Error::Invalid {
                offset,
                reason: "NSD unsigned integer lexical value",
            });
        }
    }
    Ok(())
}
