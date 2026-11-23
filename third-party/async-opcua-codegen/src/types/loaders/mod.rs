//! Loaders for different type definition formats.
//! Currently we support NodeSet2 XML files and legacy Binary Schema (BSD) files.
//! The loaders convert the types into a common format that can then be used
//! for code generation.

pub mod binary_schema;
pub mod nodeset;
pub mod types;

use crate::types::loaders::types::EnumType;

use crate::types::loaders::types::StructuredType;

#[derive(Debug)]
pub enum LoadedType {
    Struct(StructuredType),
    Enum(EnumType),
}

impl LoadedType {
    pub fn name(&self) -> &str {
        match self {
            LoadedType::Struct(s) => &s.name,
            LoadedType::Enum(s) => &s.name,
        }
    }
}
