//! Codegen for generating event types, which all implement the `Event` trait,
//! making it possible to publish them in a server.

use std::path::PathBuf;

use crate::events::collector::NodeToCollect;
use crate::events::collector::TypeCollector;
use crate::events::gen::EventGenerator;
use crate::events::gen::EventItem;
use crate::input::nodeset::NodeSetInput;
use serde::Deserialize;
use serde::Serialize;
use syn::Item;

use crate::error::CodeGenError;
use crate::nodeset::DependentNodeset;
use crate::nodeset::XmlSchemaTypes;
use crate::nodeset::XsdTypeCatalog;
use crate::types::base_constants::base_native_type_mappings;
use crate::utils::GeneratedOutput;

mod collector;
mod gen;

#[derive(Serialize, Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
/// Target for generating events from a NodeSet2 XML file.
pub struct EventsCodeGenTarget {
    /// A reference to the input schema, which must be defined in the `inputs` list.
    pub source: String,
    /// The root directory to place the generated event types in.
    pub output_dir: PathBuf,
    #[serde(default)]
    /// Extra header to add to the events target.
    pub extra_header: String,
    #[serde(default)]
    /// List of dependent nodesets to load events and event fields from.
    /// This usually needs to include the core namespace.
    pub dependent_nodesets: Vec<DependentNodeset>,
    /// List of XML schema files to load types from.
    pub types: Vec<XmlSchemaTypes>,
}

pub(crate) fn generate_events(
    nodesets: &[(&NodeSetInput, &str)],
    types: &XsdTypeCatalog<'_>,
) -> Result<Vec<EventItem>, CodeGenError> {
    let last = nodesets
        .len()
        .checked_sub(1)
        .ok_or_else(|| CodeGenError::other("event generation requires a source"))?;
    let nodes = nodesets
        .iter()
        .enumerate()
        .flat_map(|(index, (source, import_path))| {
            source.xml().nodes.iter().map(move |node| NodeToCollect {
                node,
                source,
                nodeset_index: index,
                import_path,
            })
        });
    let collected =
        TypeCollector::new(nodes, nodesets[last].0.namespaces.context.clone())?.collect_types()?;
    EventGenerator::new(collected, types, base_native_type_mappings(), last).render()
}

impl GeneratedOutput for EventItem {
    fn module(&self) -> &str {
        "generated"
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn to_file(self) -> syn::File {
        syn::File {
            frontmatter: None,
            shebang: None,
            attrs: Vec::new(),
            items: vec![Item::Struct(self.def)],
        }
    }
}
