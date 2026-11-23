//! Context-bound node identifiers use exact URI keys, not document-local wire indexes.
use crate::{
    error::{CodeGenError, CodeGenErrorKind},
    input::namespaces::{NamespaceTable, NamespaceUri},
    utils::{identity::IdentityValue, render::RenderExpr},
};
use base64::{display::Base64Display, Engine};
use proc_macro2::TokenStream;
use quote::quote;
use std::{fmt, sync::Arc};
use uuid::Uuid;

/// Variable backing is shared only through its actual original-domain owner.
#[derive(Debug, Hash, PartialEq, Eq)]
pub(crate) enum NodeIdVariant {
    Numeric(u32),
    String(Arc<IdentityValue<String>>),
    Guid(Uuid),
    ByteString(Arc<IdentityValue<Vec<u8>>>),
}
impl Clone for NodeIdVariant {
    fn clone(&self) -> Self {
        match self {
            Self::Numeric(value) => Self::Numeric(*value),
            Self::String(value) => Self::String(Arc::clone(value)),
            Self::Guid(value) => Self::Guid(*value),
            Self::ByteString(value) => Self::ByteString(Arc::clone(value)),
        }
    }
}
impl fmt::Display for NodeIdVariant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Numeric(value) => write!(f, "i={value}"),
            Self::String(value) => write!(f, "s={}", value.value),
            Self::Guid(value) => write!(f, "g={value}"),
            Self::ByteString(value) => write!(
                f,
                "b={}",
                Base64Display::new(&value.value, &base64::engine::general_purpose::STANDARD)
            ),
        }
    }
}

/// One logical model key; URI equality is case-sensitive and independent of source wire ordering.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(crate) struct ModelNodeId {
    /// Exact logical namespace identity, retaining its actual owner when variable.
    pub(crate) namespace: NamespaceUri,
    /// Original identifier type and bounded value; null representations remain distinguishable.
    pub(crate) value: NodeIdVariant,
}
impl ModelNodeId {
    /// Allocation-free canonical standard numeric identity for known specification anchors.
    pub(crate) const fn standard_numeric(value: u32) -> Self {
        Self {
            namespace: NamespaceUri::Standard,
            value: NodeIdVariant::Numeric(value),
        }
    }
    /// Compare a standard anchor without converting through text or a foreign wire index.
    pub(crate) fn is_standard_numeric(&self, value: u32) -> bool {
        self.namespace.is_standard() && self.value == NodeIdVariant::Numeric(value)
    }
    /// Emit identifier backing inside the actual generated native construction scope.
    pub(crate) fn render_scoped(&self) -> Result<TokenStream, CodeGenError> {
        let value = match &self.value {
            NodeIdVariant::Numeric(value) => quote! {#value},
            NodeIdVariant::String(value) => {
                let value = &value.value;
                quote! {opcua_types::UAString::copy_from(#value, __scope)?}
            }
            NodeIdVariant::Guid(value) => {
                let bytes = value.as_bytes();
                quote! {opcua_types::guid::Guid::from([#(#bytes),*])}
            }
            NodeIdVariant::ByteString(value) => {
                let bytes = &value.value;
                let count = bytes.len();
                quote! {{ let mut bytes = __scope.vector::<u8>(#count)?; bytes.extend_from_slice(&[#(#bytes),*]); opcua_types::ByteString::from(bytes) }}
            }
        };
        let namespace = if self.namespace.is_standard() {
            quote! {0u16}
        } else {
            let uri = self.namespace.as_str();
            quote! {ns_map.namespaces().get_index(#uri).ok_or_else(||opcua_types::Error::new(opcua_types::StatusCode::BadNodeIdUnknown,"Generated NodeSet namespace is not registered"))?}
        };
        Ok(quote! {opcua_types::NodeId::new(#namespace,#value)})
    }

    /// Alternative null representations are values, not valid address-space node declarations.
    pub(crate) fn is_null(&self) -> bool {
        self.namespace.is_standard()
            && match &self.value {
                NodeIdVariant::Numeric(value) => *value == 0,
                NodeIdVariant::String(value) => value.value.is_empty(),
                NodeIdVariant::Guid(value) => value.is_nil(),
                NodeIdVariant::ByteString(value) => value.value.is_empty(),
            }
    }
}
const URI_ESCAPE: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS.add(b';').add(b'%');
impl fmt::Display for ModelNodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.namespace.is_standard() {
            write!(
                f,
                "nsu={};",
                percent_encoding::utf8_percent_encode(self.namespace.as_str(), URI_ESCAPE)
            )?;
        }
        self.value.fmt(f)
    }
}
impl NamespaceTable {
    /// Parse normative text under this exact source authority; self-contained URI forms add no wire slot.
    pub(crate) fn node_id(&self, text: &str) -> Result<ModelNodeId, CodeGenError> {
        self.context.check()?;
        let (namespace, identifier) = self.node_prefix(text)?;
        let (kind, value) = identifier.split_once('=').ok_or_else(|| {
            CodeGenError::new(CodeGenErrorKind::InputContract(
                "NodeId identifier separator is missing",
            ))
        })?;
        let value = match kind {
            "i" => {
                if !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                        "numeric NodeId must be ASCII decimal",
                    )));
                }
                // Part6 5.1.12 uses *DIGIT for numeric values; the empty numeric value is null zero.
                let number = if value.is_empty() {
                    0
                } else {
                    value.parse::<u32>().map_err(|_| {
                        CodeGenError::new(CodeGenErrorKind::InputContract(
                            "numeric NodeId overflows UInt32",
                        ))
                    })?
                };
                NodeIdVariant::Numeric(number)
            }
            "s" => {
                if value.chars().count() > 4096 || value.chars().any(char::is_control) {
                    return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                        "String NodeId exceeds4096 characters or contains controls",
                    )));
                }
                NodeIdVariant::String(IdentityValue::text(value, &self.context)?)
            }
            "g" => {
                if value.len() != 36
                    || !value.bytes().enumerate().all(|(index, byte)| {
                        if matches!(index, 8 | 13 | 18 | 23) {
                            byte == b'-'
                        } else {
                            byte.is_ascii_hexdigit()
                        }
                    })
                {
                    return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                        "GUID NodeId requires canonical8-4-4-4-12 hex",
                    )));
                }
                NodeIdVariant::Guid(Uuid::parse_str(value).map_err(|_| {
                    CodeGenError::new(CodeGenErrorKind::InputContract("invalid GUID NodeId"))
                })?)
            }
            "b" => {
                const MAXIMUM: usize = 4096;
                if value.len() > MAXIMUM.div_ceil(3) * 4 {
                    return Err(CodeGenError::new(CodeGenErrorKind::InputLimit(
                        "Opaque NodeId encoded bytes",
                    )));
                }
                let mut decoded = [0u8; MAXIMUM + 2];
                let size = base64::engine::general_purpose::STANDARD
                    .decode_slice(value, &mut decoded)
                    .map_err(|_| {
                        CodeGenError::new(CodeGenErrorKind::InputContract(
                            "invalid Opaque NodeId base64",
                        ))
                    })?;
                if size > MAXIMUM {
                    return Err(CodeGenError::new(CodeGenErrorKind::InputLimit(
                        "Opaque NodeId4096 bytes",
                    )));
                }
                NodeIdVariant::ByteString(IdentityValue::bytes(&decoded[..size], &self.context)?)
            }
            _ => {
                return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                    "unknown NodeId identifier type",
                )))
            }
        };
        self.context.check()?;
        Ok(ModelNodeId { namespace, value })
    }
}
impl RenderExpr for ModelNodeId {
    fn render(&self) -> Result<TokenStream, CodeGenError> {
        let value = self.value.render()?;
        let namespace = if self.namespace.is_standard() {
            quote! {0u16}
        } else {
            let uri = self.namespace.as_str();
            quote! {ns_map.namespaces().get_index(#uri).ok_or_else(||opcua_types::Error::new(opcua_types::StatusCode::BadNodeIdUnknown,"Generated NodeSet namespace is not registered"))?}
        };
        Ok(quote! {opcua_types::NodeId::new(#namespace,#value)})
    }
}
impl RenderExpr for NodeIdVariant {
    fn render(&self) -> Result<TokenStream, CodeGenError> {
        Ok(match self {
            Self::Numeric(value) => quote! {#value},
            Self::String(value) => {
                let value = &value.value;
                quote! {#value}
            }
            Self::Guid(value) => {
                let bytes = value.as_bytes();
                quote! {::opcua_types::guid::Guid::from([#(#bytes),*])}
            }
            Self::ByteString(value) => {
                let bytes = &value.value;
                quote! {opcua_types::ByteString::from(vec![#(#bytes),*])}
            }
        })
    }
}
