use syn::parse_quote;
use syn::Expr;
use syn::Path;

use crate::error::CodeGenError;
use crate::input::namespaces::NamespaceTable;
use crate::input::nodeset::RawEncodingIds;
use crate::utils::identifier::Identifier;
use crate::utils::render::RenderExpr;

use crate::types::ExternalType;

#[derive(Clone)]
pub struct EncodingIds {
    pub data_type: Expr,
    pub xml: Expr,
    pub json: Expr,
    pub binary: Expr,
}

impl EncodingIds {
    pub fn new(id_path: Path, root: &str) -> Result<Self, CodeGenError> {
        let data_type = Identifier::from_numeric_symbol(root)?.ident;
        let xml = Identifier::from_numeric_symbol(&format!("{root}_Encoding_DefaultXml"))?.ident;
        let json = Identifier::from_numeric_symbol(&format!("{root}_Encoding_DefaultJson"))?.ident;
        let bin = Identifier::from_numeric_symbol(&format!("{root}_Encoding_DefaultBinary"))?.ident;
        Ok(Self {
            data_type: parse_quote! { #id_path::DataTypeId::#data_type as u32 },
            xml: parse_quote! { #id_path::ObjectId::#xml as u32 },
            json: parse_quote! { #id_path::ObjectId::#json as u32 },
            binary: parse_quote! { #id_path::ObjectId::#bin as u32 },
        })
    }

    pub fn new_external(
        id_path: &Path,
        name: &str,
        ty: &ExternalType,
        namespaces: &NamespaceTable,
        target_namespace: &str,
    ) -> Result<Self, CodeGenError> {
        if let Some(ids) = &ty.ids {
            let data_type = ids
                .data_type
                .as_ref()
                .ok_or_else(|| CodeGenError::other("Missing data type ID in external type"))?;
            let binary = ids.binary.as_ref().unwrap_or(data_type);
            let xml = ids.xml.as_ref().unwrap_or(data_type);
            let json = ids.json.as_ref().unwrap_or(data_type);

            let resolve = |text: &str| -> Result<proc_macro2::TokenStream, CodeGenError> {
                let id = namespaces.node_id(text)?;
                if id.namespace.as_str() != target_namespace {
                    return Err(CodeGenError::other(
                        "external encoding ID namespace cannot be discarded by this target loader",
                    ));
                }
                id.value.render()
            };
            let data_type = resolve(data_type)?;
            let binary = resolve(binary)?;
            let xml = resolve(xml)?;
            let json = resolve(json)?;

            Ok(Self {
                data_type: parse_quote!( #data_type ),
                xml: parse_quote!( #xml ),
                json: parse_quote!( #json ),
                binary: parse_quote!( #binary ),
            })
        } else {
            Self::new(id_path.clone(), name)
        }
    }

    pub fn new_raw(raw: &RawEncodingIds) -> Result<Self, CodeGenError> {
        let data_type = raw
            .data_type
            .as_ref()
            .ok_or_else(|| CodeGenError::other("Missing data type ID"))?;
        let binary = raw.binary.as_ref().unwrap_or(data_type).value.render()?;
        let xml = raw.xml.as_ref().unwrap_or(data_type).value.render()?;
        let json = raw.json.as_ref().unwrap_or(data_type).value.render()?;
        let data_type = data_type.value.render()?;
        Ok(Self {
            data_type: parse_quote!( #data_type ),
            xml: parse_quote!( #xml ),
            json: parse_quote!( #json ),
            binary: parse_quote!( #binary ),
        })
    }
}
