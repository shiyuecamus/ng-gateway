//! Checked Rust syntax and deterministic schema-name projection have distinct contracts.
use crate::error::{CodeGenError, CodeGenErrorKind};
use convert_case::{Case, Casing};
use sha2::{Digest, Sha256};
use syn::Ident;

/// The namespace/style of a projected schema symbol.
#[derive(Clone, Copy, Debug)]
pub(crate) enum NameRole {
    /// Type, enum value or associated identifier.
    Item,
    /// Field, function or filesystem-loaded module.
    Member,
}

/// A validated Rust identifier with an explicit original-name preservation obligation.
pub(crate) struct Identifier {
    /// Parsed syntax; never constructed with a panic-capable untrusted constructor.
    pub(crate) ident: Ident,
    /// Generated wire metadata must preserve the exact original schema spelling.
    pub(crate) renamed: bool,
}
impl Identifier {
    /// Numeric protocol symbols retain their exact source spelling in metadata,
    /// while the generated Rust enum variant follows the native type naming convention.
    pub(crate) fn from_numeric_symbol(value: &str) -> Result<Self, CodeGenError> {
        let original = Self::from_schema(value, NameRole::Item)?;
        if original.renamed {
            return Ok(original);
        }
        let projected = value.to_case(Case::Pascal);
        if projected.is_empty() {
            return Self::encoded(value, NameRole::Item);
        }
        let mut identifier = Self::from_schema(&projected, NameRole::Item)?;
        if identifier.renamed {
            // Hash the original spelling, never a lossy or otherwise invalid projection.
            return Self::encoded(value, NameRole::Item);
        }
        identifier.renamed = projected != value;
        Ok(identifier)
    }

    /// Validate explicit Rust syntax without treating it as a schema name or repairing it.
    pub(crate) fn from_rust(value: &str) -> Result<Self, CodeGenError> {
        if value.starts_with("r#") || value.is_empty() {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "expected an explicit non-raw Rust identifier",
            )));
        }
        Ok(Self {
            ident: syn::parse_str(value)?,
            renamed: false,
        })
    }
    /// Project an ambiguous/reserved event member from its complete, length-framed QName.
    pub(crate) fn from_qualified_member(namespace: &str, name: &str) -> Result<Self, CodeGenError> {
        let length = |n: usize| {
            u64::try_from(n).map_err(|_| {
                CodeGenError::new(CodeGenErrorKind::InputLimit("qualified member length"))
            })
        };
        let mut hash = Sha256::new();
        hash.update(b"ng-gateway:event-qualified-member:v1\0");
        hash.update(length(namespace.len())?.to_be_bytes());
        hash.update(namespace.as_bytes());
        hash.update(length(name.len())?.to_be_bytes());
        hash.update(name.as_bytes());
        let digest = hex::encode(hash.finalize());
        let encoded = format!("ua_encoded_{digest}");
        Ok(Self {
            ident: syn::parse_str(&encoded)?,
            renamed: true,
        })
    }
    /// Preserve ordinary ASCII names; encode unsafe/NFC-sensitive names in a reserved namespace.
    ///
    /// Reserving both encoded prefixes prevents a literal source name from impersonating
    /// another name's encoding. Non-ASCII bytes are hashed without Unicode normalization.
    pub(crate) fn from_schema(value: &str, role: NameRole) -> Result<Self, CodeGenError> {
        if value.is_empty() {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "schema identifier is empty",
            )));
        }
        if !matches!(value, "_" | "self" | "Self" | "super" | "crate")
            && value.is_ascii()
            && !value.starts_with("r#")
            && !value.starts_with("UaEncoded")
            && !value.starts_with("ua_encoded_")
        {
            if let Ok(ident) = syn::parse_str::<Ident>(value) {
                return Ok(Self {
                    ident,
                    renamed: false,
                });
            }
        }
        Self::encoded(value, role)
    }

    fn encoded(value: &str, role: NameRole) -> Result<Self, CodeGenError> {
        let digest = hex::encode(Sha256::digest(value.as_bytes()));
        let name = match role {
            NameRole::Item => format!("UaEncoded{digest}"),
            NameRole::Member => format!("ua_encoded_{digest}"),
        };
        Ok(Self {
            ident: syn::parse_str(&name)?,
            renamed: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Identifier, NameRole};
    #[test]
    fn schema_projection_preserves_distinct_wire_names_and_never_interprets_raw_syntax(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let names = [
            "1", "__1", "a/b", "__a_b", "type", "self", "Self", "crate", "super", "r#type", "_",
            "東京", "é", "e\u{301}",
        ];
        let mut projected = std::collections::HashSet::new();
        for name in names {
            let symbol = Identifier::from_schema(name, NameRole::Item)?;
            assert!(projected.insert(symbol.ident.to_string()), "{name}");
            syn::parse_str::<syn::ItemStruct>(&format!("struct {};", symbol.ident))?;
        }
        let first = Identifier::from_schema("type", NameRole::Item)?;
        let literal = Identifier::from_schema(&first.ident.to_string(), NameRole::Item)?;
        assert_ne!(first.ident, literal.ident);
        assert!(Identifier::from_rust("r#type").is_err());
        assert!(Identifier::from_schema("", NameRole::Member).is_err());
        Ok(())
    }
    #[test]
    fn qualified_member_projection_frames_uri_name_and_preserves_distinct_spelling(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut members = std::collections::HashSet::new();
        for (namespace, name) in [
            ("urn:A;B", "C"),
            ("urn:A", "B;C"),
            ("urn:A", "Shared"),
            ("urn:a", "Shared"),
            ("urn:A", "é"),
            ("urn:A", "e\u{301}"),
        ] {
            let projected = Identifier::from_qualified_member(namespace, name)?;
            assert!(members.insert(projected.ident.to_string()));
            assert!(projected.renamed);
            assert_ne!(
                projected.ident,
                Identifier::from_schema(&projected.ident.to_string(), NameRole::Member)?.ident
            );
        }
        Ok(())
    }
}
