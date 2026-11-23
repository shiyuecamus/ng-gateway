//! Code generation for nodesets.
//!
//! This generates rust code that can create nodes in an OPC UA server
//! from NodeSet2 XML files. Each node becomes a function that takes some
//! general server context and returns a node. These are chained together
//! into a large static iterator that can be used as a node set source.

pub(crate) mod gen;
mod literal;
mod value;

use opcua_xml::name::XmlName;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use crate::nodeset::gen::NodeGenMethod;
use crate::nodeset::gen::NodeSetCodeGenerator;
use opcua_xml::schema::xml_schema::XsdFileItem;
use quote::quote;
use serde::Deserialize;
use serde::Serialize;
use syn::parse_quote;
use syn::parse_str;
use syn::File;
use syn::Item;
use syn::Path;
use syn::{
    parse::Parser,
    visit_mut::{self, VisitMut},
    ItemConst, ItemFn,
};
use tracing::info;

use crate::error::CodeGenError;
use crate::input::nodeset::NodeSetInput;
use crate::input::SchemaCache;
use crate::utils::identifier::Identifier;
use crate::utils::GeneratedOutput;

/// A borrowed source type with one shared immutable Rust import path.
pub(crate) struct XsdTypeWithPath<'a> {
    /// Original parsed declaration; the type catalog never deep-clones its DTO tree.
    pub ty: &'a XsdFileItem,
    /// Shared parsed path for this exact configured source owner.
    pub path: Rc<Path>,
}

/// Full namespace/local type identity with allocation-free borrowed queries.
#[derive(Default)]
pub(crate) struct XsdTypeCatalog<'a> {
    namespaces: HashMap<&'a str, HashMap<&'a str, XsdTypeWithPath<'a>>>,
    elements: HashMap<&'a str, HashMap<&'a str, XsdTypeWithPath<'a>>>,
}

impl<'a> XsdTypeCatalog<'a> {
    /// Resolve exactly one expanded name; no local-name fallback is permitted.
    pub(crate) fn get(&self, name: XmlName<'_>) -> Option<&XsdTypeWithPath<'a>> {
        self.namespaces
            .get(name.namespace?)
            .and_then(|types| types.get(name.local))
    }
    /// Event data may use an exact global element alias when no named type exists.
    /// Type and element declarations have distinct XML symbol spaces.
    pub(crate) fn event_owner(&self, name: XmlName<'_>) -> Option<&XsdTypeWithPath<'a>> {
        self.get(name).or_else(|| {
            self.elements
                .get(name.namespace?)
                .and_then(|items| items.get(name.local))
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
/// A nodeset XML file to load types from.
pub struct XmlSchemaTypes {
    /// Reference to the schema in the inputs list.
    pub source: String,
    /// Rust path to import these types from.
    pub root_path: String,
}

#[derive(Serialize, Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
/// Configuration for generating nodes from a NodeSet2 XML file.
pub struct NodeSetCodeGenTarget {
    /// A reference to the input schema, which must be defined in the `inputs` list.
    pub source: String,
    /// Native types owner in the generated consumer, including Cargo-renamed paths.
    pub types_path: String,
    /// Native node owner in the generated consumer.
    pub nodes_path: String,
    /// The root path to output generated code to.
    pub output_dir: PathBuf,
    /// Maximum number of nodes per generated file.
    /// Setting this too high or low can impact compile times.
    pub max_nodes_per_file: usize,
    /// List of XML schema files to load types from.
    pub types: Vec<XmlSchemaTypes>,
    /// The name of the generated module.
    pub name: String,
    #[serde(default)]
    /// Extra header to add to each generated file.
    pub extra_header: String,
}

#[derive(Serialize, Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
/// A nodeset that the events target depends on.
pub struct DependentNodeset {
    /// Reference to the schema in the inputs list.
    pub source: String,
    /// Path to import these events from.
    pub import_path: String,
}

/// Build exact QName identities from each configured source's original schema authority.
pub(crate) fn make_type_dict<'a>(
    types: &[XmlSchemaTypes],
    cache: &'a SchemaCache<'_>,
) -> Result<XsdTypeCatalog<'a>, CodeGenError> {
    let mut result = XsdTypeCatalog::default();
    for file in types {
        let source = cache.xml_schema_by_source(&file.source)?;
        let path: Path = parse_str(&file.root_path)
            .map_err(|error| CodeGenError::from(error).in_file(source.path().to_string_lossy()))?;
        let path = Rc::new(path);
        for item in &source.xml().items {
            let name = match item {
                XsdFileItem::SimpleType(ty) => ty.name.as_deref(),
                XsdFileItem::ComplexType(ty) => ty.name.as_deref(),
                XsdFileItem::Element(element) => element.name.as_ref().map(|name| name.local()),
            };
            let Some(name) = name else {
                continue;
            };
            opcua_xml::name::QName::new(Some(source.namespace()), name)
                .map_err(|_| CodeGenError::other("invalid XSD type declaration NCName"))?;
            let owner_path = if name == "Argument"
                && source.namespace() == "http://opcfoundation.org/UA/2008/02/Types.xsd"
            {
                Rc::new(parse_str("opcua_types::argument").map_err(CodeGenError::from)?)
            } else {
                Rc::clone(&path)
            };
            let declarations = if matches!(item, XsdFileItem::Element(_)) {
                &mut result.elements
            } else {
                &mut result.namespaces
            };
            let namespace = declarations.entry(source.namespace()).or_default();
            match namespace.entry(name) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(XsdTypeWithPath {
                        ty: item,
                        path: owner_path,
                    });
                }
                std::collections::hash_map::Entry::Occupied(_) => {
                    let kind = if matches!(item, XsdFileItem::Element(_)) {
                        "element"
                    } else {
                        "type"
                    };
                    return Err(CodeGenError::other(format!(
                        "duplicate XSD {kind} declaration {{{}}}{name}",
                        source.namespace()
                    ))
                    .in_file(source.path().to_string_lossy()));
                }
            }
        }
    }
    Ok(result)
}

struct NodeOwners {
    types: Path,
    nodes: Path,
}
impl NodeOwners {
    fn new(target: &NodeSetCodeGenTarget) -> Result<Self, CodeGenError> {
        let parse = |value: &str| {
            Path::parse_mod_style
                .parse_str(value)
                .map_err(CodeGenError::from)
        };
        Ok(Self {
            types: parse(&target.types_path)?,
            nodes: parse(&target.nodes_path)?,
        })
    }
}
impl VisitMut for NodeOwners {
    fn visit_path_mut(&mut self, path: &mut Path) {
        visit_mut::visit_path_mut(self, path);
        let replacement = match path
            .segments
            .first()
            .map(|segment| segment.ident.to_string())
            .as_deref()
        {
            Some("opcua_types") => Some(&self.types),
            Some("opcua_nodes") => Some(&self.nodes),
            _ => None,
        };
        if let Some(replacement) = replacement {
            let mut mapped = replacement.clone();
            mapped
                .segments
                .extend(path.segments.iter().skip(1).cloned());
            *path = mapped;
        }
    }
}

/// A chunk of generated node creation functions, to be output as a single file.
pub(crate) struct NodeSetChunk {
    pub root_table: ItemConst,
    pub items: Vec<ItemFn>,
    pub name: String,
}

impl GeneratedOutput for NodeSetChunk {
    fn to_file(self) -> syn::File {
        let mut items = vec![Item::Const(self.root_table)];
        items.extend(self.items.into_iter().map(Item::Fn));
        syn::File {
            frontmatter: None,
            shebang: None,
            attrs: Vec::new(),
            items,
        }
    }

    fn module(&self) -> &str {
        &self.name
    }

    fn name(&self) -> &str {
        &self.name
    }
}

/// Static function slices allocate no per-chunk iterator headers during materialization.
fn make_factory_table(
    chunk: &[NodeGenMethod],
    owners: &mut NodeOwners,
) -> Result<ItemConst, CodeGenError> {
    let names = chunk
        .iter()
        .map(|method| Identifier::from_rust(&method.name).map(|name| name.ident))
        .collect::<Result<Vec<_>, _>>()?;
    if names.is_empty() {
        return Err(CodeGenError::other(
            "cannot render an empty node factory chunk",
        ));
    }
    let mut table: ItemConst = parse_quote! {
        pub(super) const NODE_FACTORIES: &[for<'mapping,'model> fn(&'mapping opcua_types::namespaces::mapper::NodeSetNamespaceMapper<'model>) -> opcua_types::EncodingResult<opcua_nodes::import::ImportedItem>] = &[#(#names),*];
    };
    owners.visit_item_const_mut(&mut table);
    Ok(table)
}

/// Generate the target code for a nodeset codegen target.
pub(crate) fn generate_target(
    config: &NodeSetCodeGenTarget,
    input: &NodeSetInput,
    preferred_locale: &str,
    types: &XsdTypeCatalog<'_>,
    cache: &SchemaCache<'_>,
) -> Result<Vec<NodeSetChunk>, CodeGenError> {
    let mut owners = NodeOwners::new(config)?;
    let type_info = input.get_type_info()?;

    let mut generator =
        NodeSetCodeGenerator::new(preferred_locale, input, types, type_info, cache)?;

    let mut fns = Vec::with_capacity(input.xml().nodes.len());
    for node in &input.xml().nodes {
        let mut method = generator
            .generate_item(node)
            .map_err(|error| error.in_file(&config.source))?;
        owners.visit_item_fn_mut(&mut method.func);
        fns.push(method);
    }
    // We sort output functions by name to get a stable output.
    fns.sort_by(|a, b| a.name.cmp(&b.name));
    info!("Generated {} node creation methods", fns.len());

    let iter = fns.into_iter();

    let mut outputs = Vec::new();
    let mut chunk = Vec::new();
    for it in iter {
        chunk.push(it);
        if chunk.len() == config.max_nodes_per_file {
            outputs.push(NodeSetChunk {
                root_table: make_factory_table(&chunk, &mut owners)?,
                items: chunk.into_iter().map(|c| c.func).collect(),
                name: format!("nodeset_{}", outputs.len() + 1),
            });
            chunk = Vec::new();
        }
    }

    if !chunk.is_empty() {
        outputs.push(NodeSetChunk {
            root_table: make_factory_table(&chunk, &mut owners)?,
            items: chunk.into_iter().map(|c| c.func).collect(),
            name: format!("nodeset_{}", outputs.len() + 1),
        });
    }

    Ok(outputs)
}

/// Create the top level root module that creates a flattened iterator
/// incorporating all the chunk-level iterators from before.
pub(crate) fn make_root_module(
    chunks: &[NodeSetChunk],
    config: &NodeSetCodeGenTarget,
    input: &NodeSetInput,
) -> Result<File, CodeGenError> {
    let mut items: Vec<Item> = Vec::new();
    let mut names = Vec::new();
    for chunk in chunks {
        let ident = Identifier::from_rust(&chunk.name)?.ident;
        names.push(ident.clone());
        items.push(parse_quote! {
            mod #ident;
        });
    }

    let name_ident = Identifier::from_rust(&config.name)?.ident;

    items.push(parse_quote! {
        pub struct #name_ident;
    });

    let mut namespace_adds = quote! {};
    for (idx, ns) in input.namespaces.entries.iter().enumerate() {
        let idx = u16::try_from(idx)
            .map_err(|_| CodeGenError::other("source namespace index overflows UInt16"))?;
        let ns = ns.as_str();
        namespace_adds.extend(quote! {
            map.add_namespace(#ns, #idx)?;
        });
    }

    let own_ns = input.uri();

    items.push(parse_quote! {
        impl opcua_nodes::import::NodeSetImport for #name_ident {
            fn load<'a>(&'a self,map:&'a opcua_types::namespaces::mapper::NodeSetNamespaceMapper<'_>) -> opcua_types::EncodingResult<opcua_nodes::import::NodeSetItems<'a>> {
                Ok(opcua_nodes::import::NodeSetItems::new(map.namespaces().allocation_budget(), [#(#names::NODE_FACTORIES),*].into_iter().flat_map(|chunk|chunk.iter()).map(move|factory|factory(map))))
            }
            fn register_namespaces(&self,map:&mut opcua_types::namespaces::mapper::NodeSetNamespaceMapper<'_>)->opcua_types::EncodingResult<()> {
                #namespace_adds
                Ok(())
            }
            fn owned_namespaces(&self)->opcua_nodes::import::NodeSetNamespaces<'_> {
                opcua_nodes::import::NodeSetNamespaces::from(&[#own_ns] as &[&'static str])
            }
        }
    });
    let mut owners = NodeOwners::new(config)?;
    for item in &mut items {
        owners.visit_item_mut(item);
    }

    Ok(File {
        frontmatter: None,
        attrs: Vec::new(),
        shebang: None,
        items,
    })
}

#[cfg(test)]
mod symbol_space_tests {
    use super::{make_type_dict, XmlSchemaTypes};
    use crate::{
        input::{
            source::{SourceDeclaration, SourceDigest, SourceFormat},
            SchemaCache,
        },
        test_support, CodeGenConfig,
    };
    use opcua_xml::name::XmlName;
    use std::{error::Error, fs};

    #[test]
    fn qualified_event_element_alias_does_not_replace_a_type_or_enable_basename_lookup(
    ) -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let source = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:t="urn:types" targetNamespace="urn:types">
          <xs:simpleType name="Declared"><xs:restriction base="xs:int"/></xs:simpleType>
          <xs:element name="Declared" type="t:Declared"/>
          <xs:element name="Alias" type="xs:dateTime"/>
        </xs:schema>"#;
        fs::write(root.path().join("types.xsd"), source)?;
        let config = CodeGenConfig {
            sources: vec![SourceDeclaration {
                id: "types".into(),
                format: SourceFormat::XmlSchema,
                path: "types.xsd".into(),
                sha256: SourceDigest::of(source.as_bytes()),
            }],
            ..CodeGenConfig::default()
        };
        let inputs = test_support::capture(root.path(), &config)?;
        let cache = SchemaCache::load(&inputs)?;
        let catalog = make_type_dict(
            &[XmlSchemaTypes {
                source: "types".into(),
                root_path: "native_types".into(),
            }],
            &cache,
        )?;
        let declared = XmlName {
            namespace: Some("urn:types"),
            local: "Declared",
        };
        let type_owner = catalog
            .get(declared)
            .ok_or("missing real type declaration")?;
        let event_owner = catalog.event_owner(declared).ok_or("missing event owner")?;
        assert!(std::ptr::eq(type_owner, event_owner));
        let alias = XmlName {
            namespace: Some("urn:types"),
            local: "Alias",
        };
        assert!(
            catalog.get(alias).is_none(),
            "global element cannot become a value type declaration"
        );
        assert!(catalog.event_owner(alias).is_some());
        assert!(catalog
            .event_owner(XmlName {
                namespace: Some("urn:other"),
                local: "Alias"
            })
            .is_none());
        Ok(())
    }
}
