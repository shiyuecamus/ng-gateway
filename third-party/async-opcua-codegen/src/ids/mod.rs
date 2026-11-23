//! Codegen for generating enums for NodeIds defined in CSV files.
//! This is currently quite simple, we may want to extend it in the future,
//! and perhaps support generating node ID enums from NodeSet2 files as well.

use std::path::PathBuf;
use syn::parse::Parser;

use crate::error::CodeGenError;
use crate::ids::csv::IdTable;
use crate::ids::gen::render;

mod csv;
mod gen;

#[derive(serde::Serialize, serde::Deserialize, Debug)]
#[serde(deny_unknown_fields)]
/// Code generation target for generating node ID enums from
/// a node ID CSV.
pub struct NodeIdCodeGenTarget {
    /// Exact declared node-ids source ID.
    pub source: String,
    /// File to write the generated code to.
    pub output_file: PathBuf,
    /// Type name, used if the CSV file has only two columns.
    /// If the CSV file has three columns, this is not needed.
    pub type_name: Option<String>,
    #[serde(default)]
    /// Extra header to put after the global extra header in the
    /// generated file.
    pub extra_header: String,
    #[serde(default = "crate::types::defaults::types_path")]
    /// Actual runtime type crate or self owner used by generated conversions.
    pub types_path: String,
}

impl Default for NodeIdCodeGenTarget {
    fn default() -> Self {
        Self {
            source: String::new(),
            output_file: PathBuf::new(),
            type_name: None,
            extra_header: String::new(),
            types_path: crate::types::defaults::types_path(),
        }
    }
}

pub(crate) fn generate_node_ids(
    target: &NodeIdCodeGenTarget,
    inputs: &crate::input::snapshot::GenerationInputs,
) -> Result<syn::File, CodeGenError> {
    let types = syn::Path::parse_mod_style
        .parse_str(&target.types_path)
        .map_err(|error| {
            CodeGenError::from(error).with_context("Invalid types_path owner module path")
        })?;
    let (declaration, text) = inputs.source(&target.source)?;
    if declaration.format != crate::input::source::SourceFormat::NodeIds {
        return Err(CodeGenError::new(
            crate::error::CodeGenErrorKind::InputContract(
                "Ids target requires a declared node-ids source",
            ),
        ));
    }
    let data = IdTable::parse(
        text,
        target.type_name.as_deref(),
        &inputs.context,
        inputs.limits,
    )?;
    let items = render(&data, &types)?;
    Ok(syn::File {
        frontmatter: None,
        shebang: None,
        attrs: Vec::new(),
        items,
    })
}
