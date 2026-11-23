use quote::quote;
use std::collections::HashSet;
use syn::parse_quote;
use syn::Item;

use crate::error::CodeGenError;
use crate::ids::csv::{IdTable, NodeClass};
use crate::utils::identifier::{Identifier, NameRole};

/// Render a node ID enum from an IdItem.
pub fn render(table: &IdTable<'_>, types: &syn::Path) -> Result<Vec<Item>, CodeGenError> {
    let mut output = Vec::new();
    for class in NodeClass::ALL {
        if table.rows(class).next().is_none() {
            continue;
        }
        let group = table.group_name(class)?;
        let mut items = Vec::new();
        let mut vs = quote! {};
        let mut symbols = HashSet::new();
        let mut from_arms = quote! {};
        for row in table.rows(class) {
            let val = row.id;
            let key = &row.symbol;
            let idt = Identifier::from_numeric_symbol(key)?.ident;
            if !symbols.insert(idt.to_string()) {
                return Err(CodeGenError::other(
                    "generated numeric identifier collision",
                ));
            }
            vs.extend(quote! { #[doc = #key] #idt = #val, });
            from_arms.extend(quote! { #val => Self::#idt, });
        }

        let name = Identifier::from_schema(&format!("{group}Id"), NameRole::Item)?.ident;
        let documentation = format!("Known numeric node identifiers in the {group} group.");

        items.push(Item::Enum(parse_quote! {
            #[doc = #documentation]
            #[derive(Debug, PartialEq, Eq, Copy, Clone, Hash)]
            #[repr(u32)]
            pub enum #name {
                #vs
            }
        }));

        items.push(Item::Impl(parse_quote! {
            impl<'a> From<&'a #name> for #types::NodeId {
                fn from(r: &'a #name) -> Self {
                    #types::NodeId::new(0, *r as u32)
                }
            }
        }));

        items.push(Item::Impl(parse_quote! {
            impl From<#name> for #types::NodeId {
                fn from(r: #name) -> Self {
                    #types::NodeId::new(0, r as u32)
                }
            }
        }));

        items.push(Item::Impl(parse_quote! {
            impl From<#name> for #types::ExpandedNodeId {
                fn from(r: #name) -> Self {
                    Self {
                        node_id: #types::NodeId::new(0, r as u32),
                        namespace_uri: Default::default(),
                        server_index: 0,
                    }
                }
            }
        }));

        items.push(Item::Impl(parse_quote! {
            impl TryFrom<u32> for #name {
                type Error = ();

                fn try_from(value: u32) -> Result<Self, Self::Error> {
                    Ok(match value {
                        #from_arms
                        _ => return Err(()),
                    })
                }
            }
        }));

        output.extend(items);
    }
    Ok(output)
}
