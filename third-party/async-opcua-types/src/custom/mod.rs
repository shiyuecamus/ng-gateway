//! Tools for working with structs whose structure is not known at compile time,
//! using [`crate::DataTypeDefinition`] to encode and decode values.

mod custom_struct;
#[cfg(any(feature = "json", feature = "xml"))]
mod decode_fields;
#[cfg(feature = "json")]
mod json;
mod type_tree;
#[cfg(feature = "xml")]
mod xml;

pub use custom_struct::{DynamicStructure, DynamicTypeLoader};
pub use type_tree::{
    DataTypeTree, DataTypeVariant, EncodingIds, EnumTypeData, EnumTypeInfo, GenericTypeInfo,
    ParentIds, ParsedStructureField, StructTypeData, StructTypeInfo, TypeInfo, TypeInfoRef,
    TypeTreeBuilder,
};
