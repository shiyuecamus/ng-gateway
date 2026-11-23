//! AnnexF source names retain their original table identity and borrowed name characters.
use crate::{
    error::{CodeGenError, CodeGenErrorKind},
    input::namespaces::{NamespaceTable, NamespaceUri},
    utils::render::RenderExpr,
};
use proc_macro2::TokenStream;
use quote::quote;

/// Resolved metadata name; the original source buffer outlives this borrowed view.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(crate) struct ModelQualifiedName<'a> {
    pub(crate) namespace: NamespaceUri,
    pub(crate) name: &'a str,
}
impl ModelQualifiedName<'_> {
    /// Emit the exact name only after original-domain UTF-8 backing admission.
    pub(crate) fn render_scoped(&self) -> Result<TokenStream, CodeGenError> {
        let namespace = if self.namespace.is_standard() {
            quote! {0u16}
        } else {
            let uri = self.namespace.as_str();
            quote! {ns_map.namespaces().get_index(#uri).ok_or_else(||opcua_types::Error::new(opcua_types::StatusCode::BadNodeIdUnknown,"Generated NodeSet namespace is not registered"))?}
        };
        let name = self.name;
        Ok(
            quote! {opcua_types::QualifiedName { namespace_index: #namespace, name: opcua_types::UAString::copy_from(#name,__scope)? }},
        )
    }
}

impl NamespaceTable {
    /// Resolve AnnexF source names, including zero index, without interpreting literal text as an nsu selector.
    pub(crate) fn nodeset_name<'a>(
        &self,
        text: &'a str,
    ) -> Result<ModelQualifiedName<'a>, CodeGenError> {
        self.context.check()?;
        let (namespace, name) = if let Some((prefix, name)) = text.split_once(':') {
            if !prefix.is_empty() && prefix.bytes().all(|byte| byte.is_ascii_digit()) {
                let index = prefix.parse::<u16>().map_err(|_| {
                    CodeGenError::new(CodeGenErrorKind::InputContract(
                        "QualifiedName index overflows UInt16",
                    ))
                })?;
                (self.indexed(index)?, name)
            } else {
                (NamespaceUri::Standard, text)
            }
        } else {
            (NamespaceUri::Standard, text)
        };
        if name.is_empty() || name.chars().count() > 512 || name.chars().any(char::is_control) {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "QualifiedName requires1..512 characters without controls",
            )));
        }
        if namespace.is_standard()
            && name.split_once(':').is_some_and(|(prefix, _)| {
                !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_digit())
            })
        {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "standard QualifiedName cannot start with a numeric namespace prefix",
            )));
        }
        self.context.check()?;
        Ok(ModelQualifiedName { namespace, name })
    }
}
impl RenderExpr for ModelQualifiedName<'_> {
    fn render(&self) -> Result<TokenStream, CodeGenError> {
        let namespace = if self.namespace.is_standard() {
            quote! {0u16}
        } else {
            let uri = self.namespace.as_str();
            quote! {ns_map.namespaces().get_index(#uri).ok_or_else(||opcua_types::Error::new(opcua_types::StatusCode::BadNodeIdUnknown,"Generated NodeSet namespace is not registered"))?}
        };
        let name = self.name;
        Ok(quote! {opcua_types::QualifiedName::new(#namespace,#name)})
    }
}
