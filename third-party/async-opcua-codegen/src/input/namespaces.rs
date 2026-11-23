//! Original document wire slots and case-sensitive opaque namespace URI identities.
use crate::{
    error::{CodeGenError, CodeGenErrorKind},
    input::context::GenerationContext,
    utils::identity::IdentityValue,
    BASE_NAMESPACE,
};
use ng_gateway_runtime::admission::ByteLease;
use std::{
    alloc::Layout,
    fmt,
    hash::{Hash, Hasher},
    sync::Arc,
};

/// Namespace identity is its exact URI; standard namespace zero needs no heap allocation.
pub(crate) enum NamespaceUri {
    Standard,
    Shared(Arc<IdentityValue<String>>),
}
impl Clone for NamespaceUri {
    fn clone(&self) -> Self {
        match self {
            Self::Standard => Self::Standard,
            Self::Shared(value) => Self::Shared(Arc::clone(value)),
        }
    }
}
impl NamespaceUri {
    /// Borrow exact original URI bytes without URL/Unicode normalization.
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Standard => BASE_NAMESPACE,
            Self::Shared(value) => &value.value,
        }
    }
    /// Identify the allocation-free standard namespace by semantic URI identity.
    pub(crate) fn is_standard(&self) -> bool {
        matches!(self, Self::Standard)
    }
    fn capture(
        value: &str,
        context: &GenerationContext,
        maximum: usize,
    ) -> Result<Self, CodeGenError> {
        if value.len() > maximum {
            return Err(CodeGenError::new(CodeGenErrorKind::InputLimit(
                "namespace URI bytes",
            )));
        }
        iri_string::types::UriStr::new(value).map_err(|_| {
            CodeGenError::new(CodeGenErrorKind::InputContract(
                "namespace is not an absolute URI",
            ))
        })?;
        if value == BASE_NAMESPACE {
            Ok(Self::Standard)
        } else {
            Ok(Self::Shared(IdentityValue::text(value, context)?))
        }
    }
}
impl fmt::Debug for NamespaceUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(f)
    }
}
impl fmt::Display for NamespaceUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
impl PartialEq for NamespaceUri {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}
impl Eq for NamespaceUri {}
impl Hash for NamespaceUri {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state)
    }
}

/// A wire vector retains every declared slot, including repeated URIs, without dedup/reordering.
pub(crate) struct NamespaceTable {
    /// Index zero plus the exact original NamespaceUris sequence.
    pub(crate) entries: Vec<NamespaceUri>,
    /// Vector backing retires before its original aggregate credit.
    _lease: ByteLease,
    /// Original cancellation, deadline and allocation authority, never replaced during parsing.
    pub(crate) context: GenerationContext,
    /// Per-URI resource bound used for text selectors as well as declarations.
    maximum_uri_bytes: usize,
}
impl NamespaceTable {
    /// Capture original slots before any index can be used or converted to UInt16.
    pub(crate) fn capture(
        original: &[String],
        context: GenerationContext,
        maximum_slots: usize,
        maximum_uri_bytes: usize,
    ) -> Result<Self, CodeGenError> {
        context.check()?;
        if original.len() > maximum_slots || original.len() > usize::from(u16::MAX) {
            return Err(CodeGenError::new(CodeGenErrorKind::InputLimit(
                "namespace wire slots",
            )));
        }
        let count = original.len().checked_add(1).ok_or_else(|| {
            CodeGenError::new(CodeGenErrorKind::InputLimit("namespace slots overflow"))
        })?;
        let bytes = Layout::array::<NamespaceUri>(count)
            .map_err(|_| CodeGenError::new(CodeGenErrorKind::InputLimit("namespace index layout")))?
            .size();
        let lease = context
            .budget
            .reserve(bytes)
            .ok_or_else(|| CodeGenError::new(CodeGenErrorKind::Quota))?;
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(count)
            .map_err(|_| CodeGenError::new(CodeGenErrorKind::Quota))?;
        if entries.capacity() != count {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "unsupported namespace index capacity",
            )));
        }
        entries.push(NamespaceUri::Standard);
        for uri in original {
            context.check()?;
            let value = if let Some(existing) = entries.iter().find(|entry| entry.as_str() == uri) {
                existing.clone()
            } else {
                NamespaceUri::capture(uri, &context, maximum_uri_bytes)?
            };
            entries.push(value);
        }
        Ok(Self {
            entries,
            _lease: lease,
            context,
            maximum_uri_bytes,
        })
    }
    /// Resolve an original wire index; missing declarations never become standard namespace.
    pub(crate) fn indexed(&self, index: u16) -> Result<NamespaceUri, CodeGenError> {
        self.context.check()?;
        self.entries
            .get(usize::from(index))
            .cloned()
            .ok_or_else(|| {
                CodeGenError::new(CodeGenErrorKind::InputContract(
                    "namespace index is absent from the original wire table",
                ))
            })
    }
    /// Resolve one self-contained URI form by exact decoded bytes, without adding a wire slot.
    pub(crate) fn encoded_uri(&self, encoded: &str) -> Result<NamespaceUri, CodeGenError> {
        self.context.check()?;
        if encoded.len() > self.maximum_uri_bytes.saturating_mul(3) {
            return Err(CodeGenError::new(CodeGenErrorKind::InputLimit(
                "encoded namespace URI bytes",
            )));
        }
        iri_string::types::UriStr::new(encoded).map_err(|_| {
            CodeGenError::new(CodeGenErrorKind::InputContract(
                "invalid encoded namespace URI",
            ))
        })?;
        if percent_encoding::percent_decode_str(encoded).count() > self.maximum_uri_bytes {
            return Err(CodeGenError::new(CodeGenErrorKind::InputLimit(
                "decoded namespace URI bytes",
            )));
        }
        if let Some(uri) = self
            .entries
            .iter()
            .find(|uri| percent_encoding::percent_decode_str(encoded).eq(uri.as_str().bytes()))
        {
            return Ok(uri.clone());
        }
        Ok(NamespaceUri::Shared(IdentityValue::uri(
            encoded,
            &self.context,
        )?))
    }
    /// Bind a model namespace to an actual original slot, without choosing by insertion order.
    pub(crate) fn model_uri(&self, value: &str) -> Result<NamespaceUri, CodeGenError> {
        self.context.check()?;
        self.entries
            .iter()
            .find(|entry| entry.as_str() == value)
            .cloned()
            .ok_or_else(|| {
                CodeGenError::new(CodeGenErrorKind::InputContract(
                    "model URI is absent from original namespace declarations",
                ))
            })
    }

    /// Decode normative namespace-prefix forms and preserve the remaining identifier/name verbatim.
    pub(crate) fn node_prefix<'a>(
        &self,
        text: &'a str,
    ) -> Result<(NamespaceUri, &'a str), CodeGenError> {
        if let Some(rest) = text.strip_prefix("ns=") {
            let (index, value) = rest.split_once(';').ok_or_else(|| {
                CodeGenError::new(CodeGenErrorKind::InputContract(
                    "namespace index separator is missing",
                ))
            })?;
            if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                    "namespace index must be ASCII decimal",
                )));
            }
            let index = index.parse::<u16>().map_err(|_| {
                CodeGenError::new(CodeGenErrorKind::InputContract(
                    "namespace index overflows UInt16",
                ))
            })?;
            if index == 0 {
                return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                    "standard namespace must use the unprefixed canonical form",
                )));
            }
            return Ok((self.indexed(index)?, value));
        }
        if let Some(rest) = text.strip_prefix("nsu=") {
            let (uri, value) = rest.split_once(';').ok_or_else(|| {
                CodeGenError::new(CodeGenErrorKind::InputContract(
                    "namespace URI separator is missing",
                ))
            })?;
            let uri = self.encoded_uri(uri)?;
            if uri.is_standard() {
                return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                    "standard URI must use the unprefixed canonical form",
                )));
            }
            return Ok((uri, value));
        }
        Ok((NamespaceUri::Standard, text))
    }
}

#[cfg(test)]
mod tests {
    use super::NamespaceTable;
    use crate::{test_support, utils::node_id::ModelNodeId};
    #[test]
    fn namespace_contract_uri_node_id_is_supported() -> Result<(), Box<dyn std::error::Error>> {
        let table = NamespaceTable::capture(
            &["urn:source".to_owned()],
            test_support::context()?,
            64,
            4096,
        )?;
        assert_eq!(
            table.node_id("nsu=urn:source;i=123")?,
            table.node_id("ns=1;i=123")?
        );
        Ok(())
    }
    #[test]
    fn namespace_contract_string_controls_are_rejected() -> Result<(), Box<dyn std::error::Error>> {
        let table = NamespaceTable::capture(&[], test_support::context()?, 64, 4096)?;
        assert!(table.node_id("s=A\tB").is_err());
        Ok(())
    }
    #[test]
    fn namespace_contract_empty_qualified_name_is_rejected(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let table = NamespaceTable::capture(&[], test_support::context()?, 64, 4096)?;
        assert!(table.nodeset_name("").is_err());
        Ok(())
    }
    #[test]
    fn context_uri_identity_keeps_wire_order_case_and_percent_layers_distinct(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let context = test_support::context()?;
        let a = NamespaceTable::capture(
            &[
                "urn:A".to_owned(),
                "urn:B".to_owned(),
                "tag:acme;model".to_owned(),
                "urn:encoded:%3B".to_owned(),
            ],
            context.clone(),
            64,
            4096,
        )?;
        let b =
            NamespaceTable::capture(&["urn:B".to_owned(), "urn:A".to_owned()], context, 64, 4096)?;
        assert_ne!(a.node_id("ns=1;i=100")?, b.node_id("ns=1;i=100")?);
        assert_eq!(a.node_id("ns=2;i=100")?, b.node_id("ns=1;i=100")?);
        assert_eq!(
            a.node_id("nsu=tag:acme%3Bmodel;i=1")?,
            a.node_id("ns=3;i=1")?
        );
        assert_eq!(
            a.node_id("nsu=urn:encoded:%253B;i=1")?,
            a.node_id("ns=4;i=1")?
        );
        assert_ne!(a.node_id("nsu=urn:A;i=1")?, a.node_id("nsu=urn:a;i=1")?);
        assert!(a.node_id("ns=0;i=1").is_err());
        assert!(a.node_id("ns=65536;i=1").is_err());
        assert!(a.node_id("ns=5;i=1").is_err());
        assert!(a.node_id("nsu=http://x/%ZZ;i=1").is_err());
        assert!(a.node_id("nsu=http://opcfoundation.org/UA/;i=1").is_err());
        assert_eq!(a.node_id("i=")?, ModelNodeId::standard_numeric(0));
        assert!(a.node_id("s=")?.is_null());
        assert!(a.node_id("b=")?.is_null());
        assert!(a.node_id("i=+1").is_err());
        assert!(a.node_id("i=4294967296").is_err());
        let name = a.nodeset_name("1:hello;world")?;
        assert_eq!(name.namespace.as_str(), "urn:A");
        assert_eq!(name.name, "hello;world");
        let explicit = a.nodeset_name("0:hello")?;
        assert!(explicit.namespace.is_standard());
        assert_eq!(explicit.name, "hello");
        assert!(a.nodeset_name("0:").is_err());
        assert!(a.nodeset_name("0:hello\tworld").is_err());
        assert!(a.nodeset_name("65536:hello").is_err());
        assert!(a.nodeset_name(&"水".repeat(513)).is_err());
        Ok(())
    }
    #[test]
    fn nodeid_qname_character_byte_guid_and_null_boundaries_are_exact(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let table = NamespaceTable::capture(
            &["urn:source".to_owned()],
            test_support::context()?,
            64,
            4096,
        )?;
        let full = "水".repeat(4096);
        assert!(table.node_id(&format!("s={full}")).is_ok());
        assert!(table.node_id(&format!("s={full}水")).is_err());
        assert!(table.node_id("s=A\u{85}B").is_err());
        let opaque =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [42u8; 4096]);
        assert!(table.node_id(&format!("b={opaque}")).is_ok());
        let over = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [42u8; 4097]);
        assert!(table.node_id(&format!("b={over}")).is_err());
        assert!(table.node_id("b=!!!!").is_err());
        assert!(table
            .node_id("g=09087e75-8e5e-499b-954f-f2a9603db28a")
            .is_ok());
        assert!(table.node_id("g=09087e758e5e499b954ff2a9603db28a").is_err());
        assert!(table.nodeset_name(&"水".repeat(512)).is_ok());
        assert!(table.nodeset_name(&"水".repeat(513)).is_err());
        assert!(table.nodeset_name("hello\u{85}world").is_err());
        assert!(!table.node_id("ns=1;i=0")?.is_null());
        assert!(table
            .node_id("g=00000000-0000-0000-0000-000000000000")?
            .is_null());
        let uri = table.node_id("nsu=tag:acme.com,2023:schemas:data%23off%3B;i=7")?;
        let text = uri.to_string();
        assert_eq!(uri, table.node_id(&text)?);
        Ok(())
    }
    #[test]
    fn identifier_clones_retain_real_uri_text_bytes_and_original_aggregate_until_last_owner(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(1024 * 1024).expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let cancellation =
            ng_gateway_runtime::cancellation::Cancellation::scope(None, budget.clone())?;
        let base = budget.used_bytes();
        let context = crate::input::context::GenerationContext::new(
            budget.clone(),
            cancellation,
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        )?;
        let table = NamespaceTable::capture(&["urn:source".to_owned()], context.clone(), 64, 4096)?;
        let after_table = budget.used_bytes();
        let value = table.node_id("ns=1;s=shared")?;
        let clone = value.clone();
        let held = budget.used_bytes();
        assert!(held > after_table);
        drop(value);
        assert_eq!(budget.used_bytes(), held);
        drop(table);
        assert!(budget.used_bytes() > base);
        drop(clone);
        assert_eq!(budget.used_bytes(), base);
        drop(context);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    #[test]
    fn namespace_index_and_variable_identity_quota_refusal_recovers_without_replacing_original_values(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(1024 * 1024).expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let cancellation =
            ng_gateway_runtime::cancellation::Cancellation::scope(None, budget.clone())?;
        let context = crate::input::context::GenerationContext::new(
            budget.clone(),
            cancellation,
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        )?;
        let table = NamespaceTable::capture(&[], context, 0, 4096)?;
        let before = budget.used_bytes();
        let mut held = budget
            .reserve(budget.limit() - before)
            .ok_or("reserve remaining test quota")?;
        assert!(table.node_id("i=123").is_ok());
        assert!(matches!(
            table
                .node_id("s=blocked")
                .err()
                .ok_or("unadmitted string")?
                .kind(),
            crate::error::CodeGenErrorKind::Quota
        ));
        assert_eq!(budget.used_bytes(), budget.limit());
        assert!(held.shrink_to(0));
        assert!(table.node_id("s=recovered").is_ok());
        assert_eq!(budget.used_bytes(), before);
        drop(table);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    #[test]
    fn official_nodeset_explicit_zero_browse_name_keeps_its_original_text(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let table = NamespaceTable::capture(&[], test_support::context()?, 64, 4096)?;
        let explicit = table.nodeset_name("0:http://opcfoundation.org/UA/")?;
        let unprefixed = table.nodeset_name("http://opcfoundation.org/UA/")?;
        assert!(explicit.namespace.is_standard());
        assert_eq!(explicit.namespace, unprefixed.namespace);
        assert_eq!(explicit.name, unprefixed.name);
        Ok(())
    }
    #[test]
    fn nodeset_name_grammar_does_not_reinterpret_literal_name_as_a_uri_selector(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let table = NamespaceTable::capture(
            &["urn:source".to_owned()],
            test_support::context()?,
            64,
            4096,
        )?;
        let literal = "nsu=urn:source;Name";
        let name = table.nodeset_name(literal)?;
        assert!(name.namespace.is_standard());
        assert_eq!(name.name, literal);
        let indexed = table.nodeset_name("1:nsu=urn:source;Name")?;
        assert_eq!(indexed.namespace.as_str(), "urn:source");
        assert_eq!(indexed.name, literal);
        assert!(table.nodeset_name("0:1:Ambiguous").is_err());
        assert_eq!(table.nodeset_name("1:1:Unambiguous")?.name, "1:Unambiguous");
        Ok(())
    }
}
