//! Immutable admitted type metadata and consuming construction under one original domain.

use crate::admission::{shared::SharedDecoded, DecodeScope};
use hashbrown::{HashMap, HashTable};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use std::{collections::hash_map::RandomState, hash::BuildHasher, ops::Deref};

mod builder;
mod info;
mod parents;
mod storage;

use crate::{
    EnumField, Error, NodeId, StatusCode, StructureField, StructureType, Variant,
    VariantScalarTypeId, VariantTypeId,
};

/// Parsed type information about an enum variant.
pub struct EnumTypeData {
    /// Enum fields.
    pub variants: HashMap<i64, EnumField>,
    /// Map entries retire before their measured table admission.
    _index_lease: ByteLease,
}
impl std::fmt::Debug for EnumTypeData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnumTypeData")
            .field("variants", &self.variants)
            .finish_non_exhaustive()
    }
}

/// Immutable enum metadata owns all variable backing through its final observer.
#[derive(Debug, Clone)]
pub struct EnumTypeInfo {
    /// Only this private owner can share the admitted native payload.
    data: SharedDecoded<EnumTypeData>,
}
impl Deref for EnumTypeInfo {
    type Target = EnumTypeData;
    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

#[derive(Debug)]
/// Parsed type information about a struct field.
pub struct ParsedStructureField {
    /// Field name.
    pub name: String,
    /// Field data type ID.
    pub type_id: NodeId,
    /// Field value rank.
    pub value_rank: i32,
    /// Field array dimensions.
    pub array_dimensions: Option<Vec<u32>>,
    /// Whether this field is optional.
    pub is_optional: bool,
    /// Variant type used to store this field.
    pub scalar_type: VariantScalarTypeId,
}

/// Parsed info about a structure type.
pub struct StructTypeData {
    /// Structure variant. Structure, StructureWithOptionalFields, or Union.
    pub structure_type: StructureType,
    /// List of structure fields. The order is significant.
    pub fields: Vec<ParsedStructureField>,
    /// Original Binary optional layout; another encoding may support a wider definition.
    pub(super) binary_optional_fields: Result<
        crate::encoding::optional_fields::OptionalFieldMask,
        crate::encoding::optional_fields::OptionalFieldMaskError,
    >,
    /// Safe arena indexes borrow their name keys from the immutable fields vector.
    index_by_name: HashTable<usize>,
    /// Keyed native name lookup.
    hash: RandomState,
    /// Actual field-index allocation credit; map backing retires before this lease.
    _index_lease: ByteLease,
    /// Collection of encoding IDs.
    pub encoding_ids: EncodingIds,
    /// Whether this type is abstract and cannot be instantiated.
    pub is_abstract: bool,
    /// Structure node ID.
    pub node_id: NodeId,
    /// Structure name.
    pub name: String,
}

impl std::fmt::Debug for StructTypeData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StructTypeData")
            .field("node_id", &self.node_id)
            .field("name", &self.name)
            .field("structure_type", &self.structure_type)
            .field("fields", &self.fields)
            .finish_non_exhaustive()
    }
}

/// Immutable structure metadata; cloning retains the original aggregate admission.
#[derive(Debug, Clone)]
pub struct StructTypeInfo {
    /// Raw Arc and weak observers remain private to this canonical owner.
    data: SharedDecoded<StructTypeData>,
}
impl Deref for StructTypeInfo {
    type Target = StructTypeData;
    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

#[derive(Debug, Default)]
/// Encoding IDs for a structure type.
pub struct EncodingIds {
    /// Binary encoding ID.
    pub binary_id: NodeId,
    /// Json encoding ID.
    pub json_id: NodeId,
    /// XML encoding ID.
    pub xml_id: NodeId,
}

impl crate::admission::cloning::AdmittedClone for EncodingIds {
    fn try_clone(&self, scope: &DecodeScope) -> crate::EncodingResult<Self> {
        Ok(Self {
            binary_id: self.binary_id.try_clone(scope)?,
            xml_id: self.xml_id.try_clone(scope)?,
            json_id: self.json_id.try_clone(scope)?,
        })
    }
}

/// Inline primitive metadata carries no separately allocated backing.
#[derive(Debug, Clone, Copy)]
pub struct GenericTypeInfo {
    /// Whether the primitive type can be instantiated directly.
    pub is_abstract: bool,
}

impl GenericTypeInfo {
    /// Construct inline primitive metadata.
    pub fn new(is_abstract: bool) -> Self {
        Self { is_abstract }
    }
}

#[derive(Debug)]
/// Structure describing a data type on the server.
pub enum TypeInfo {
    /// Description of an enum data type.
    Enum(EnumTypeInfo),
    /// Description of a structure data type.
    Struct(StructTypeInfo),
    /// Description of a primitive data type.
    Primitive(GenericTypeInfo),
}

#[derive(Debug)]
/// Reference to a `TypeInfo`.
pub enum TypeInfoRef<'a> {
    /// Description of an enum data type.
    Enum(&'a EnumTypeInfo),
    /// Description of a structure data type.
    Struct(&'a StructTypeInfo),
    /// Description of a primitive data type.
    Primitive(&'a GenericTypeInfo),
}

impl From<StructTypeInfo> for TypeInfo {
    fn from(value: StructTypeInfo) -> Self {
        Self::Struct(value)
    }
}

impl From<EnumTypeInfo> for TypeInfo {
    fn from(value: EnumTypeInfo) -> Self {
        Self::Enum(value)
    }
}

impl From<GenericTypeInfo> for TypeInfo {
    fn from(value: GenericTypeInfo) -> Self {
        Self::Primitive(value)
    }
}

/// Mutable parent hierarchy owns its cloned native IDs and exact backing admission.
pub struct ParentIds {
    /// Native child-to-parent relation; conflicting parents are rejected before mutation.
    parent_ids: HashMap<NodeId, NodeId>,
    /// Table backing retires after the relation entries.
    backing: ByteLease,
    /// Variable cloned fields retire before the final aggregate credit.
    scope: DecodeScope,
}
impl std::fmt::Debug for ParentIds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParentIds")
            .field("len", &self.parent_ids.len())
            .finish_non_exhaustive()
    }
}

/// Variant of a data type.
pub enum DataTypeVariant {
    /// Data type is an enumeration.
    Enumeration,
    /// Data type is a structure.
    Structure,
    /// Data type is some primitive.
    Primitive,
}

/// Immutable original-domain type cache; no raw Arc or weak observer can escape its admission.
#[derive(Debug, Clone)]
pub struct DataTypeTree {
    /// Snapshot lookup and native field owners remain live through every loader/value observer.
    data: SharedDecoded<TypeTreeData>,
}

/// Actual lookup stores drop before their measured table backing and cloned key admission.
struct TypeTreeData {
    struct_types: HashMap<NodeId, StructTypeInfo>,
    enum_types: HashMap<NodeId, EnumTypeInfo>,
    other_types: HashMap<NodeId, GenericTypeInfo>,
    parent_ids: ParentIds,
    encoding_to_structure: HashMap<NodeId, StructTypeInfo>,
    struct_backing: ByteLease,
    enum_backing: ByteLease,
    other_backing: ByteLease,
    encoding_backing: ByteLease,
}
impl std::fmt::Debug for TypeTreeData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TypeTreeData")
            .field("structures", &self.struct_types.len())
            .field("enums", &self.enum_types.len())
            .field("primitives", &self.other_types.len())
            .finish_non_exhaustive()
    }
}

/// Unpublished construction owns every new key and backing allocation before it can be shared.
pub struct TypeTreeBuilder {
    /// Native stores retire before the admission for their cloned variable fields.
    data: TypeTreeData,
    /// Last: failed construction releases fields before returning aggregate credit.
    scope: DecodeScope,
}

#[cfg(test)]
mod ownership_tests;
