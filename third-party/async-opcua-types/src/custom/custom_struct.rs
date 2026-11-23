use crate::array::values::Values;
use std::io::Write;

use crate::extension_object::ExtensionObject;
use crate::{
    write_i32, write_u32, Array, BinaryDecodable, BinaryEncodable, ByteString, Context, DataValue,
    DateTime, DiagnosticInfo, EncodingResult, Error, ExpandedMessageInfo, ExpandedNodeId, Guid,
    LocalizedText, NodeId, QualifiedName, StatusCode, StructureType, TypeLoader, UAString,
    UaNullable, Variant, XmlElement,
};

use super::type_tree::{DataTypeTree, ParsedStructureField, StructTypeInfo};

#[derive(Debug, Clone)]
/// A type representing an OPC-UA structure decoded dynamically.
/// This can use runtime information to properly encode and decode
/// binary information. In order to make the type encodable, it
/// contains references to a [StructTypeInfo] describing the type it contains,
/// as well as the [DataTypeTree] containing any types it references.
///
/// This type can be used to reason about data on a server without explicitly
/// defining the server types in code, which is useful if you want to create
/// a generic client that can work with data from any server.
///
/// Internally it is simply an array of [Variant].
///
/// Note that this type is intended to support all encoding/decoding types
/// in the OPC-UA standard, which is more than what the encoding macros
/// currently do. This includes structurs with optional fields, unions,
/// and multi-dimensional arrays, none of which are used in the core types.
pub struct DynamicStructure {
    pub(super) type_def: StructTypeInfo,
    pub(super) discriminant: u32,
    pub(super) type_tree: DataTypeTree,
    pub(super) data: Vec<Variant>,
}

impl PartialEq for DynamicStructure {
    fn eq(&self, other: &Self) -> bool {
        self.type_def.node_id == other.type_def.node_id
            && self.discriminant == other.discriminant
            && self.data == other.data
    }
}

impl ExpandedMessageInfo for DynamicStructure {
    fn full_json_type_id(&self) -> ExpandedNodeId {
        ExpandedNodeId::new(self.type_def.encoding_ids.json_id.clone())
    }

    fn full_type_id(&self) -> ExpandedNodeId {
        ExpandedNodeId::new(self.type_def.encoding_ids.binary_id.clone())
    }

    fn full_xml_type_id(&self) -> ExpandedNodeId {
        ExpandedNodeId::new(self.type_def.encoding_ids.xml_id.clone())
    }

    fn full_data_type_id(&self) -> ExpandedNodeId {
        ExpandedNodeId::new(self.type_def.node_id.clone())
    }
}

impl DynamicStructure {
    /// Create a new struct, validating that it matches the provided type definition.
    pub fn new_struct(
        type_def: StructTypeInfo,
        type_tree: DataTypeTree,
        data: Vec<Variant>,
    ) -> Result<Self, Error> {
        Self::validate_schema(&type_def, &type_tree)?;
        if data.len() != type_def.fields.len() {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                format!(
                    "Invalid number of fields, got {}, expected {}",
                    data.len(),
                    type_def.fields.len()
                ),
            ));
        }
        if matches!(type_def.structure_type, StructureType::Union) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Cannot construct a union using new_struct, call new_union instead",
            ));
        }

        for (value, field) in data.iter().zip(type_def.fields.iter()) {
            field.validate(value)?;
        }
        Ok(Self {
            type_def,
            discriminant: 0,
            type_tree,
            data,
        })
    }

    /// Create a new union, validating that it matches the provided type definition.
    pub fn new_union(
        type_def: StructTypeInfo,
        type_tree: DataTypeTree,
        data: Variant,
        discriminant: u32,
    ) -> Result<Self, Error> {
        Self::validate_schema(&type_def, &type_tree)?;
        if discriminant == 0 {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Discriminant must be non-zero.",
            ));
        }

        if !matches!(type_def.structure_type, StructureType::Union) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Cannot construct a struct using new_union, call new_struct instead",
            ));
        }
        let Some(field) = type_def.fields.get(discriminant as usize - 1) else {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                format!("Invalid discriminant {discriminant}"),
            ));
        };
        field.validate(&data)?;
        Ok(Self {
            type_def,
            discriminant,
            type_tree,
            data: vec![data],
        })
    }

    /// Create a new union, with value null.
    pub fn new_null_union(
        type_def: StructTypeInfo,
        type_tree: DataTypeTree,
    ) -> Result<Self, Error> {
        Self::validate_schema(&type_def, &type_tree)?;
        if type_def.structure_type != StructureType::Union {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Null union requires a union schema",
            ));
        }
        Ok(Self {
            type_def,
            type_tree,
            discriminant: 0,
            data: Vec::new(),
        })
    }

    /// Construction accepts only supported concrete metadata registered by the exact supplied snapshot.
    fn validate_schema(type_def: &StructTypeInfo, type_tree: &DataTypeTree) -> Result<(), Error> {
        if !type_tree.owns_structure(type_def) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Structure metadata belongs to a different snapshot",
            ));
        }
        if type_def.is_abstract || !type_def.is_supported() {
            return Err(Error::new(
                StatusCode::BadNotSupported,
                "Structure schema cannot be instantiated",
            ));
        }
        Ok(())
    }

    /// Get a reference to the fields in order.
    pub fn values(&self) -> &[Variant] {
        &self.data
    }

    /// Get a reference to the field at `index`
    pub fn get_field(&self, index: usize) -> Option<&Variant> {
        self.data.get(index)
    }

    /// Get a reference to the field with the given name.
    pub fn get_field_by_name(&self, name: &str) -> Option<&Variant> {
        self.type_def
            .field_index(name)
            .and_then(|index| self.data.get(index))
    }

    fn field_variant_len(
        &self,
        f: &Variant,
        field: &ParsedStructureField,
        ctx: &Context<'_>,
    ) -> usize {
        if field.scalar_type == crate::VariantScalarTypeId::Variant && field.value_rank <= 0 {
            return f.byte_len(ctx);
        }
        match f {
            Variant::ExtensionObject(object) => self.field_object_len(object, field, ctx),
            Variant::Array(array) => {
                let prefix = if field.value_rank > 1 {
                    4 + array
                        .dimensions()
                        .map_or(0, |dimensions| dimensions.len() * 4)
                } else {
                    4
                };
                let elements = match array.values() {
                    Values::ExtensionObject(objects) => objects
                        .iter()
                        .map(|object| self.field_object_len(object, field, ctx))
                        .sum(),
                    values => values.byte_len(ctx),
                };
                prefix + elements
            }
            r => r.value_byte_len(ctx),
        }
    }

    fn field_object_len(
        &self,
        object: &ExtensionObject,
        field: &ParsedStructureField,
        ctx: &Context<'_>,
    ) -> usize {
        match self.type_tree.get_struct_type(&field.type_id) {
            Some(definition) if !definition.is_abstract => {
                object.body().map_or(0, |body| body.byte_len_dyn(ctx))
            }
            _ => object.byte_len(ctx),
        }
    }

    fn encode_field<S: Write + ?Sized>(
        &self,
        mut stream: &mut S,
        f: &Variant,
        field: &ParsedStructureField,
        ctx: &Context<'_>,
    ) -> EncodingResult<()> {
        if field.scalar_type == crate::VariantScalarTypeId::Variant && field.value_rank <= 0 {
            return f.encode(stream, ctx);
        }
        match f {
            Variant::ExtensionObject(o) => {
                let Some(field_ty) = self.type_tree.get_struct_type(&field.type_id) else {
                    return Err(Error::encoding(format!(
                        "Dynamic type field missing from type tree: {}",
                        field.type_id
                    )));
                };

                if field_ty.is_abstract {
                    o.encode(stream, ctx)
                } else {
                    let Some(body) = o.body() else {
                        return Err(Error::encoding(
                            "Dynamic type field is missing extension object body",
                        ));
                    };
                    body.encode_binary(&mut stream, ctx)
                }
            }
            Variant::Array(a) => {
                if field.value_rank > 1 {
                    let Some(dims) = a.dimensions() else {
                        return Err(Error::encoding(
                            "ArrayDimensions are required for fields with value rank > 1",
                        ));
                    };
                    // Note array dimensions are encoded as Int32 even though they are presented
                    // as UInt32 through attribute.

                    // Encode dimensions
                    write_i32(stream, i32::try_from(dims.len()).map_err(Error::encoding)?)?;
                    for dimension in dims {
                        write_i32(stream, i32::try_from(*dimension).map_err(Error::encoding)?)?;
                    }
                } else {
                    write_i32(stream, i32::try_from(a.len()).map_err(Error::encoding)?)?;
                }

                if let Values::ExtensionObject(objects) = a.values() {
                    let definition = self
                        .type_tree
                        .get_struct_type(&field.type_id)
                        .ok_or_else(|| Error::encoding("Missing dynamic array element type"))?;
                    if !definition.is_abstract {
                        for object in objects {
                            let body = object.body().ok_or_else(|| {
                                Error::encoding("Missing concrete array element body")
                            })?;
                            body.encode_binary(&mut stream, ctx)?;
                        }
                        return Ok(());
                    }
                }
                a.values().encode(stream, ctx)
            }
            Variant::Empty => Err(Error::encoding("Empty variant value in structure")),
            r => r.encode_value(stream, ctx),
        }
    }
}

impl UaNullable for DynamicStructure {
    fn is_ua_null(&self) -> bool {
        if self.type_def.structure_type == StructureType::Union {
            self.discriminant == 0
        } else {
            false
        }
    }
}

impl BinaryEncodable for DynamicStructure {
    fn byte_len(&self, ctx: &crate::Context<'_>) -> usize {
        // Byte length is the sum of the individual structure fields
        let mut size = 0;
        let s = &self.type_def;

        match s.structure_type {
            StructureType::Structure => {
                for (value, field) in self.data.iter().zip(s.fields.iter()) {
                    size += self.field_variant_len(value, field, ctx);
                }
            }
            StructureType::StructureWithOptionalFields => {
                // encoding mask.
                size += 4;
                for (value, field) in self.data.iter().zip(s.fields.iter()) {
                    if !field.is_optional || !matches!(value, Variant::Empty) {
                        size += self.field_variant_len(value, field, ctx);
                    }
                }
            }
            StructureType::Union => {
                // discriminant
                size += 4;
                if self.discriminant != 0 {
                    let (Some(value), Some(field)) = (
                        self.data.first(),
                        s.fields.get(self.discriminant as usize - 1),
                    ) else {
                        return 0;
                    };
                    size += self.field_variant_len(value, field, ctx);
                }
            }
            StructureType::StructureWithSubtypedValues => {
                return 0;
            }
            StructureType::UnionWithSubtypedValues => {
                return 0;
            }
        }

        size
    }

    fn encode<S: std::io::Write + ?Sized>(
        &self,
        stream: &mut S,
        ctx: &crate::Context<'_>,
    ) -> crate::EncodingResult<()> {
        if !self.type_def.is_supported() {
            return Err(Error::encoding("unsupported dynamic structure type"));
        }
        let s = &self.type_def;
        match s.structure_type {
            StructureType::Structure => {
                // Invariant used here: The data list must contain the correct fields with the correct values.
                for (value, field) in self.data.iter().zip(s.fields.iter()) {
                    self.encode_field(stream, value, field, ctx)?;
                }
            }
            StructureType::StructureWithOptionalFields => {
                let mut encoding_mask = s.binary_optional_fields.map_err(Error::encoding)?;
                let mut optional_idx = 0;
                for (value, field) in self.data.iter().zip(s.fields.iter()) {
                    if field.is_optional {
                        if !matches!(value, Variant::Empty) {
                            encoding_mask
                                .insert(optional_idx)
                                .map_err(Error::encoding)?;
                        }
                        optional_idx += 1;
                    }
                }
                write_u32(stream, u32::from(encoding_mask))?;
                for (value, field) in self.data.iter().zip(s.fields.iter()) {
                    if !field.is_optional || !matches!(value, Variant::Empty) {
                        self.encode_field(stream, value, field, ctx)?;
                    }
                }
            }
            StructureType::Union => {
                write_u32(stream, self.discriminant)?;
                if self.discriminant != 0 {
                    let (Some(value), Some(field)) = (
                        self.data.first(),
                        s.fields.get(self.discriminant as usize - 1),
                    ) else {
                        return Err(Error::encoding(
                            "Discriminant was out of range of known fields",
                        ));
                    };

                    self.encode_field(stream, value, field, ctx)?;
                }
            }
            StructureType::StructureWithSubtypedValues => {
                return Err(Error::encoding(
                    "StructureWithSubtypedValues is unsupported",
                ));
            }
            StructureType::UnionWithSubtypedValues => {
                return Err(Error::encoding("UnionWithSubtypedValues is unsupported"));
            }
        }

        Ok(())
    }
}

/// Type loader that can load types dynamically using data type definitions loaded at
/// runtime.
#[derive(Clone)]
pub struct DynamicTypeLoader {
    pub(super) type_tree: DataTypeTree,
}

impl DynamicTypeLoader {
    /// Create a new type loader that loads types from the given type tree.
    pub fn new(type_tree: DataTypeTree) -> Self {
        Self { type_tree }
    }

    fn decode_field_value(
        &self,
        field: &ParsedStructureField,
        stream: &mut dyn std::io::Read,
        ctx: &Context<'_>,
    ) -> EncodingResult<Variant> {
        match field.scalar_type {
            crate::VariantScalarTypeId::Boolean => Ok(Variant::from(
                <bool as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::SByte => {
                Ok(Variant::from(<i8 as BinaryDecodable>::decode(stream, ctx)?))
            }
            crate::VariantScalarTypeId::Byte => {
                Ok(Variant::from(<u8 as BinaryDecodable>::decode(stream, ctx)?))
            }
            crate::VariantScalarTypeId::Int16 => Ok(Variant::from(
                <i16 as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::UInt16 => Ok(Variant::from(
                <u16 as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::Int32 => Ok(Variant::from(
                <i32 as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::UInt32 => Ok(Variant::from(
                <u32 as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::Int64 => Ok(Variant::from(
                <i64 as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::UInt64 => Ok(Variant::from(
                <u64 as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::Float => Ok(Variant::from(
                <f32 as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::Double => Ok(Variant::from(
                <f64 as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::String => Ok(Variant::from(
                <UAString as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::DateTime => Ok(Variant::from(
                <DateTime as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::Guid => Ok(Variant::from(
                <Guid as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::ByteString => Ok(Variant::from(
                <ByteString as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::XmlElement => Ok(Variant::from(
                <XmlElement as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::NodeId => Ok(Variant::from(
                <NodeId as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::ExpandedNodeId => Ok(Variant::from(
                <ExpandedNodeId as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::StatusCode => Ok(Variant::from(
                <StatusCode as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::QualifiedName => Ok(Variant::from(
                <QualifiedName as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::LocalizedText => Ok(Variant::from(
                <LocalizedText as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::ExtensionObject => {
                let Some(field_ty) = self.type_tree.get_struct_type(&field.type_id) else {
                    return Err(Error::decoding(format!(
                        "Dynamic type field missing from type tree: {}",
                        field.type_id
                    )));
                };

                // If the field is abstract, it's encoded as an extension object,
                // or so we assume.
                if field_ty.is_abstract {
                    Ok(Variant::from(<ExtensionObject as BinaryDecodable>::decode(
                        stream, ctx,
                    )?))
                } else {
                    // Else, load the extension object body directly.
                    Ok(Variant::from(ctx.load_from_binary(
                        &field_ty.node_id,
                        stream,
                        None,
                    )?))
                }
            }
            crate::VariantScalarTypeId::DataValue => Ok(Variant::from(
                <DataValue as BinaryDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::Variant => {
                <Variant as BinaryDecodable>::decode(stream, ctx)
            }
            crate::VariantScalarTypeId::DiagnosticInfo => Ok(Variant::from(
                <DiagnosticInfo as BinaryDecodable>::decode(stream, ctx)?,
            )),
        }
    }

    fn decode_field(
        &self,
        field: &ParsedStructureField,
        stream: &mut dyn std::io::Read,
        ctx: &Context<'_>,
    ) -> EncodingResult<Variant> {
        if field.value_rank > 0 {
            let (len, array_dims) = if field.value_rank > 1 {
                let Some(array_dims) = <Option<Vec<i32>> as BinaryDecodable>::decode(stream, ctx)?
                else {
                    return Err(Error::decoding("Array has invalid ArrayDimensions"));
                };
                if array_dims.len() != field.value_rank as usize {
                    return Err(Error::decoding(
                        "Array has incorrect ArrayDimensions, must match value rank",
                    ));
                }
                let mut len = if array_dims.iter().any(|dimension| *dimension <= 0) {
                    0_usize
                } else {
                    1_usize
                };
                ctx.options().admit_array::<u32>(array_dims.len())?;
                let mut final_dims = Vec::new();
                final_dims
                    .try_reserve_exact(array_dims.len())
                    .map_err(|_| {
                        Error::new(
                            crate::StatusCode::BadOutOfMemory,
                            "cannot allocate admitted matrix dimensions",
                        )
                    })?;
                for dim in &array_dims {
                    let dimension = u32::try_from(*dim).unwrap_or(0);
                    len = len
                        .checked_mul(dimension as usize)
                        .ok_or_else(|| Error::decoding("Inline matrix element count overflow"))?;
                    final_dims.push(dimension);
                }
                (len, Some(final_dims))
            } else {
                let length = <i32 as BinaryDecodable>::decode(stream, ctx)?;
                if length < -1 {
                    return Err(Error::decoding("Invalid negative array count"));
                }
                (
                    usize::try_from(length.max(0)).map_err(Error::decoding)?,
                    None,
                )
            };

            if len > ctx.options().max_array_length {
                return Err(Error::decoding(format!(
                    "Array length {} exceeds decoding limit {}",
                    len,
                    ctx.options().max_array_length
                )));
            }

            let values = if field.scalar_type == crate::VariantScalarTypeId::ExtensionObject {
                let definition = self
                    .type_tree
                    .get_struct_type(&field.type_id)
                    .ok_or_else(|| Error::decoding("Missing dynamic array element type"))?;
                if definition.is_abstract {
                    Values::decode(field.scalar_type, len, stream, ctx)?
                } else {
                    ctx.options().admit_array::<ExtensionObject>(len)?;
                    let mut values = Values::empty(field.scalar_type);
                    values.try_reserve_exact(len)?;
                    for _ in 0..len {
                        values
                            .push_variant(self.decode_field_value(field, stream, ctx)?)
                            .map_err(Error::decoding)?;
                    }
                    values
                }
            } else {
                Values::decode(field.scalar_type, len, stream, ctx)?
            };
            Array::try_from((values, array_dims))
                .map(Variant::from)
                .map_err(Error::decoding)
        } else {
            self.decode_field_value(field, stream, ctx)
        }
    }

    fn decode_type_inner(
        &self,
        stream: &mut dyn std::io::Read,
        ctx: &Context<'_>,
        t: &StructTypeInfo,
    ) -> crate::EncodingResult<DynamicStructure> {
        if !t.is_supported() {
            return Err(Error::decoding("unsupported dynamic structure type"));
        }
        let _depth = ctx.options().depth_lock()?;
        match t.structure_type {
            StructureType::Structure => {
                ctx.options().admit_array::<Variant>(t.fields.len())?;
                let mut values = Vec::new();
                values.try_reserve_exact(t.fields.len()).map_err(|_| {
                    Error::new(
                        crate::StatusCode::BadOutOfMemory,
                        "cannot allocate admitted dynamic fields",
                    )
                })?;
                for field in &t.fields {
                    values.push(self.decode_field(field, stream, ctx)?);
                }
                Ok(DynamicStructure {
                    type_def: t.clone(),
                    discriminant: 0,
                    type_tree: self.type_tree.clone(),
                    data: values,
                })
            }
            StructureType::StructureWithOptionalFields => {
                let original = t.binary_optional_fields.map_err(Error::decoding)?;
                let mask = original
                    .with_bits(<u32 as BinaryDecodable>::decode(stream, ctx)?)
                    .map_err(Error::decoding)?;
                ctx.options().admit_array::<Variant>(t.fields.len())?;
                let mut values = Vec::new();
                values.try_reserve_exact(t.fields.len()).map_err(|_| {
                    Error::new(
                        crate::StatusCode::BadOutOfMemory,
                        "cannot allocate admitted dynamic fields",
                    )
                })?;
                let mut optional_idx = 0;
                for field in t.fields.iter() {
                    if field.is_optional {
                        if mask.contains(optional_idx).map_err(Error::decoding)? {
                            values.push(self.decode_field(field, stream, ctx)?);
                        } else {
                            values.push(Variant::Empty);
                        }
                        optional_idx += 1;
                    } else {
                        values.push(self.decode_field(field, stream, ctx)?);
                    }
                }
                Ok(DynamicStructure {
                    type_def: t.clone(),
                    discriminant: 0,
                    type_tree: self.type_tree.clone(),
                    data: values,
                })
            }
            StructureType::Union => {
                let discriminant = <u32 as BinaryDecodable>::decode(stream, ctx)?;
                if discriminant == 0 {
                    return DynamicStructure::new_null_union(t.clone(), self.type_tree.clone());
                }
                let Some(field) = t.fields.get(discriminant as usize - 1) else {
                    return Err(Error::decoding(format!(
                        "Invalid discriminant: {discriminant}"
                    )));
                };
                ctx.options().admit_array::<Variant>(1)?;
                let mut values = Vec::new();
                values.try_reserve_exact(1).map_err(|_| {
                    Error::new(
                        crate::StatusCode::BadOutOfMemory,
                        "cannot allocate admitted union field",
                    )
                })?;
                values.push(self.decode_field(field, stream, ctx)?);
                Ok(DynamicStructure {
                    type_def: t.clone(),
                    discriminant,
                    type_tree: self.type_tree.clone(),
                    data: values,
                })
            }
            StructureType::StructureWithSubtypedValues => Err(Error::decoding(
                "StructureWithSubtypedValues is unsupported",
            )),
            StructureType::UnionWithSubtypedValues => {
                Err(Error::decoding("UnionWithSubtypedValues is unsupported"))
            }
        }
    }
}

impl TypeLoader for DynamicTypeLoader {
    fn load_from_binary(
        &self,
        node_id: &NodeId,
        stream: &mut dyn std::io::Read,
        ctx: &Context<'_>,
        _length: Option<usize>,
    ) -> Option<crate::EncodingResult<ExtensionObject>> {
        let t = self
            .type_tree
            .get_struct_type_for_encoding(node_id)
            .or_else(|| self.type_tree.get_struct_type(node_id))?;

        if !t.is_supported() {
            return Some(Err(Error::decoding("unsupported dynamic structure type")));
        }

        Some(ctx.allocation_scope().and_then(|scope| {
            ExtensionObject::build(scope, |scope| {
                self.decode_type_inner(stream, &ctx.with_decode_scope(scope), t)
            })
        }))
    }

    fn priority(&self) -> crate::TypeLoaderPriority {
        crate::TypeLoaderPriority::Dynamic(50)
    }

    #[cfg(feature = "xml")]
    fn load_from_xml(
        &self,
        node_id: &crate::NodeId,
        stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn std::io::Read>,
        ctx: &Context<'_>,
        _name: &str,
    ) -> Option<crate::EncodingResult<ExtensionObject>> {
        let t = self
            .type_tree
            .get_struct_type_for_encoding(node_id)
            .or_else(|| self.type_tree.get_struct_type(node_id))?;

        if !t.is_supported() {
            return Some(Err(Error::decoding("unsupported dynamic structure type")));
        }

        Some(ctx.allocation_scope().and_then(|scope| {
            ExtensionObject::build(scope, |scope| {
                self.xml_decode_type_inner(stream, &ctx.with_decode_scope(scope), t)
            })
        }))
    }

    #[cfg(feature = "json")]
    fn load_from_json(
        &self,
        node_id: &crate::NodeId,
        stream: &mut crate::json::JsonStreamReader<&mut dyn std::io::Read>,
        ctx: &Context<'_>,
    ) -> Option<crate::EncodingResult<ExtensionObject>> {
        let t = self
            .type_tree
            .get_struct_type_for_encoding(node_id)
            .or_else(|| self.type_tree.get_struct_type(node_id))?;

        if !t.is_supported() {
            return Some(Err(Error::decoding("unsupported dynamic structure type")));
        }

        Some(ctx.allocation_scope().and_then(|scope| {
            ExtensionObject::build(scope, |scope| {
                self.json_decode_type_inner(stream, &ctx.with_decode_scope(scope), t)
            })
        }))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        io::{Cursor, Seek},
        sync::LazyLock,
    };

    use crate::extension_object::ExtensionObject;
    use crate::namespaces::NamespaceMap;
    use crate::{
        BinaryDecodable, BinaryEncodable, ContextOwned, DataTypeId, DecodingOptions, EUInformation,
        Error, ExpandedMessageInfo, LocalizedText, NodeId, ObjectId, StaticTypeLoader,
        StructureDefinition, StructureField, TypeLoaderCollection, TypeLoaderInstance, UAString,
        Variant,
    };

    use crate::custom::{EncodingIds, GenericTypeInfo, ParentIds, TypeTreeBuilder};

    use super::{DynamicStructure, DynamicTypeLoader};
    use crate::array::values::Values;

    #[test]
    fn native_extension_dynamic_box_and_fields_require_admission(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut tree = make_type_tree();
        tree = add_eu_information(tree);
        let loader = DynamicTypeLoader::new(tree.finish().expect("native type cache must publish"));
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let base = context.context();
        let mut encoded = Vec::new();
        crate::BinaryEncodable::encode(&EUInformation::default(), &mut encoded, &base)?;
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(0).expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let scope = crate::admission::DecodeScope::new(&budget);
        let ctx = base.with_decode_scope(&scope);
        let length = encoded.len();
        let mut wire = Cursor::new(encoded);
        let result = <DynamicTypeLoader as crate::TypeLoader>::load_from_binary(
            &loader,
            &NodeId::from(DataTypeId::EuInformation),
            &mut wire,
            &ctx,
            Some(length),
        )
        .ok_or("missing supported dynamic type")?;
        assert!(
            matches!(result, Err(error) if error.status() == crate::StatusCode::BadEncodingLimitsExceeded),
            "dynamic ExtensionObject fields and box bypassed native byte admission"
        );
        assert_eq!(wire.position(), 0);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    pub(crate) fn make_type_tree() -> TypeTreeBuilder {
        // Add a few builtins we need.
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(64 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let mut type_tree = TypeTreeBuilder::new(ParentIds::new(&budget));
        let prepared_type = GenericTypeInfo::new(false);
        type_tree = type_tree
            .add_type(&(DataTypeId::Int32.into()), prepared_type)
            .expect("native type fixture must be valid");
        let prepared_type = GenericTypeInfo::new(false);
        type_tree = type_tree
            .add_type(&(DataTypeId::Boolean.into()), prepared_type)
            .expect("native type fixture must be valid");
        let prepared_type = GenericTypeInfo::new(false);
        type_tree = type_tree
            .add_type(&(DataTypeId::LocalizedText.into()), prepared_type)
            .expect("native type fixture must be valid");
        let prepared_type = GenericTypeInfo::new(false);
        type_tree = type_tree
            .add_type(&(DataTypeId::String.into()), prepared_type)
            .expect("native type fixture must be valid");
        type_tree
    }

    pub(crate) fn add_eu_information(mut type_tree: TypeTreeBuilder) -> TypeTreeBuilder {
        type_tree = type_tree
            .add_parent(
                &(DataTypeId::EuInformation.into()),
                &(DataTypeId::Structure.into()),
            )
            .expect("native parent fixture must be valid");
        let prepared_type = crate::fixtures::structure_info(
            &(StructureDefinition {
                default_encoding_id: NodeId::null(),
                base_data_type: DataTypeId::Structure.into(),
                structure_type: crate::StructureType::Structure,
                fields: Some(vec![
                    StructureField {
                        name: "NamespaceUri".into(),
                        data_type: DataTypeId::String.into(),
                        value_rank: -1,
                        ..Default::default()
                    },
                    StructureField {
                        name: "UnitId".into(),
                        data_type: DataTypeId::Int32.into(),
                        value_rank: -1,
                        ..Default::default()
                    },
                    StructureField {
                        name: "DisplayName".into(),
                        data_type: DataTypeId::LocalizedText.into(),
                        value_rank: -1,
                        ..Default::default()
                    },
                    StructureField {
                        name: "Description".into(),
                        data_type: DataTypeId::LocalizedText.into(),
                        value_rank: -1,
                        ..Default::default()
                    },
                ]),
            }),
            "EUInformation",
            Some(EncodingIds {
                binary_id: ObjectId::EuInformationEncodingDefaultBinary.into(),
                json_id: ObjectId::EuInformationEncodingDefaultJson.into(),
                xml_id: ObjectId::EuInformationEncodingDefaultXml.into(),
            }),
            false,
            &DataTypeId::EuInformation.into(),
            type_tree.parent_ids(),
        )
        .unwrap();
        type_tree = type_tree
            .add_type(&(DataTypeId::EuInformation.into()), prepared_type)
            .expect("native type fixture must be valid");
        type_tree
    }

    #[test]
    fn dynamic_struct_round_trip() {
        let mut type_tree = make_type_tree();
        type_tree = add_eu_information(type_tree);
        // Add a structure for EUInformation

        let loader =
            DynamicTypeLoader::new(type_tree.finish().expect("native type cache must publish"));
        let mut loaders = TypeLoaderCollection::new_empty();
        loaders.add_type_loader(loader);
        let ctx = ContextOwned::new(
            NamespaceMap::try_default().expect("test namespace root admission"),
            loaders,
            DecodingOptions::test(),
        );

        let mut write_buf = Vec::<u8>::new();
        let mut cursor = Cursor::new(&mut write_buf);

        let obj = crate::fixtures::body(
            &(EUInformation {
                namespace_uri: "my.namespace.uri".into(),
                unit_id: 5,
                display_name: "Degrees Celsius".into(),
                description: "Description".into(),
            }),
            &ctx.context(),
        );

        // Encode the object, will use the regular encode implementation for EUInformation.
        BinaryEncodable::encode(&obj, &mut cursor, &ctx.context()).unwrap();
        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();

        let obj2: ExtensionObject = BinaryDecodable::decode(&mut cursor, &ctx.context()).unwrap();

        // Decode it back, resulting in a dynamic structure.
        let value = obj2.inner_as::<DynamicStructure>().unwrap();
        assert_eq!(value.data.len(), 4);
        assert_eq!(value.data[0], Variant::from("my.namespace.uri"));
        assert_eq!(value.data[1], Variant::from(5i32));
        assert_eq!(
            value.data[2],
            Variant::from(LocalizedText::from("Degrees Celsius"))
        );
        assert_eq!(
            value.data[3],
            Variant::from(LocalizedText::from("Description"))
        );

        // Re-encode it
        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();
        BinaryEncodable::encode(&obj2, &mut cursor, &ctx.context()).unwrap();

        // Make a new context, this time with the regular decoder for EUInformation
        let ctx = ContextOwned::new_default(
            NamespaceMap::try_default().expect("test namespace root admission"),
            DecodingOptions::test(),
        );
        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();
        let obj3: ExtensionObject = BinaryDecodable::decode(&mut cursor, &ctx.context()).unwrap();

        assert_eq!(obj, obj3);
    }

    #[test]
    fn dynamic_nested_struct_round_trip() {
        let mut type_tree = make_type_tree();
        type_tree = add_eu_information(type_tree);
        let type_node_id = NodeId::new(1, 5);
        type_tree = type_tree
            .add_parent(&(type_node_id.clone()), &(DataTypeId::Structure.into()))
            .expect("native parent fixture must be valid");
        let prepared_type = crate::fixtures::structure_info(
            &(StructureDefinition {
                default_encoding_id: NodeId::null(),
                base_data_type: DataTypeId::Structure.into(),
                structure_type: crate::StructureType::Structure,
                fields: Some(vec![
                    StructureField {
                        name: "Info".into(),
                        data_type: DataTypeId::EuInformation.into(),
                        value_rank: -1,
                        ..Default::default()
                    },
                    StructureField {
                        name: "InfoArray".into(),
                        data_type: DataTypeId::EuInformation.into(),
                        value_rank: 1,
                        ..Default::default()
                    },
                    StructureField {
                        name: "AbstractField".into(),
                        data_type: DataTypeId::BaseDataType.into(),
                        value_rank: -1,
                        ..Default::default()
                    },
                    StructureField {
                        name: "PrimitiveArray".into(),
                        data_type: DataTypeId::Int32.into(),
                        value_rank: 2,
                        ..Default::default()
                    },
                ]),
            }),
            "MyType",
            Some(EncodingIds {
                binary_id: NodeId::new(1, 6),
                json_id: NodeId::new(1, 7),
                xml_id: NodeId::new(1, 8),
            }),
            false,
            &type_node_id,
            type_tree.parent_ids(),
        )
        .unwrap();
        type_tree = type_tree
            .add_type(&(type_node_id.clone()), prepared_type)
            .expect("native type fixture must be valid");
        let type_tree = type_tree.finish().expect("native type cache must publish");
        let loader = DynamicTypeLoader::new(type_tree.clone());
        let mut loaders = TypeLoaderCollection::new();
        loaders.add_type_loader(loader);
        let ctx = ContextOwned::new(
            NamespaceMap::try_default().expect("test namespace root admission"),
            loaders,
            DecodingOptions::test(),
        );

        let obj = DynamicStructure::new_struct(
            type_tree.get_struct_type(&type_node_id).unwrap().clone(),
            type_tree,
            vec![
                Variant::from(crate::fixtures::body(
                    &(EUInformation {
                        namespace_uri: "my.namespace.uri".into(),
                        unit_id: 5,
                        display_name: "Degrees Celsius".into(),
                        description: "Description".into(),
                    }),
                    &ctx.context(),
                )),
                Variant::from(vec![
                    crate::fixtures::body(
                        &(EUInformation {
                            namespace_uri: "my.namespace.uri".into(),
                            unit_id: 5,
                            display_name: "Degrees Celsius".into(),
                            description: "Description".into(),
                        }),
                        &ctx.context(),
                    ),
                    crate::fixtures::body(
                        &(EUInformation {
                            namespace_uri: "my.namespace.uri.2".into(),
                            unit_id: 6,
                            display_name: "Degrees Celsius 2".into(),
                            description: "Description 2".into(),
                        }),
                        &ctx.context(),
                    ),
                ]),
                Variant::from(123),
                Variant::try_from((vec![1_i32, 2, 3, 4, 5, 6], vec![2, 3]))
                    .expect("valid two by three Int32 matrix fixture"),
            ],
        )
        .unwrap();
        let obj = crate::fixtures::body(&(obj), &ctx.context());

        let mut write_buf = Vec::<u8>::new();
        let mut cursor = Cursor::new(&mut write_buf);

        BinaryEncodable::encode(&obj, &mut cursor, &ctx.context()).unwrap();
        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();
        let obj2: ExtensionObject = BinaryDecodable::decode(&mut cursor, &ctx.context()).unwrap();

        assert_eq!(obj, obj2);
    }

    #[test]
    fn native_typed_dynamic_matrix_charges_converted_dimensions(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let value = Variant::try_from((vec![7_i32, 8], vec![1, 2])).map_err(Error::encoding)?;
        let (object, context) = inline_field_fixture(DataTypeId::Int32, 2, value)?;
        let base = context.context();
        let mut encoded = Vec::new();
        crate::BinaryEncodable::encode(&object, &mut encoded, &base)?;
        let minimum_without_converted_dims = crate::fixtures::body_storage::<DynamicStructure>()
            + std::mem::size_of::<Variant>() * object.type_def.fields.len()
            + std::mem::size_of::<i32>() * 2
            + std::mem::size_of::<i32>() * 2;
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(minimum_without_converted_dims)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let scope = crate::admission::DecodeScope::new(&budget);
        let ctx = base.with_decode_scope(&scope);
        let result = ctx.load_from_binary(
            &object.type_def.node_id,
            &mut Cursor::new(&encoded),
            Some(encoded.len()),
        );
        assert!(
            matches!(result, Err(error) if error.status() == crate::StatusCode::BadEncodingLimitsExceeded),
            "dynamic matrix converted dimension storage bypassed native byte admission"
        );
        drop(scope);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn native_typed_concrete_extension_array_charges_native_slots(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let input_context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let value = Variant::from(vec![
            crate::fixtures::body(&(EUInformation::default()), &input_context.context()),
            crate::fixtures::body(&(EUInformation::default()), &input_context.context()),
        ]);
        let (object, context) = inline_field_fixture(DataTypeId::EuInformation, 1, value)?;
        let base = context.context();
        let mut encoded = Vec::new();
        crate::BinaryEncodable::encode(&object, &mut encoded, &base)?;
        let child = object
            .type_tree
            .get_struct_type(&NodeId::from(DataTypeId::EuInformation))
            .ok_or("missing child type")?;
        let parent_bytes = crate::fixtures::body_storage::<DynamicStructure>()
            + std::mem::size_of::<Variant>() * object.type_def.fields.len();
        let child_bytes = crate::fixtures::body_storage::<DynamicStructure>()
            + std::mem::size_of::<Variant>() * child.fields.len();
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(parent_bytes + 2 * child_bytes)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let scope = crate::admission::DecodeScope::new(&budget);
        let ctx = base.with_decode_scope(&scope);
        let result = ctx.load_from_binary(
            &object.type_def.node_id,
            &mut Cursor::new(&encoded),
            Some(encoded.len()),
        );
        assert!(
            matches!(result, Err(error) if error.status() == crate::StatusCode::BadEncodingLimitsExceeded),
            "concrete ExtensionObject array slots bypassed native byte admission"
        );
        drop(scope);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn native_typed_dynamic_matrix_and_concrete_arrays_fit_full_storage(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let input_context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let cases = [
            (
                DataTypeId::Int32,
                2,
                Variant::try_from((vec![7_i32, 8], vec![1, 2])).map_err(Error::encoding)?,
                false,
            ),
            (
                DataTypeId::EuInformation,
                1,
                Variant::from(vec![
                    crate::fixtures::body(&(EUInformation::default()), &input_context.context()),
                    crate::fixtures::body(&(EUInformation::default()), &input_context.context()),
                ]),
                true,
            ),
        ];
        for (kind, rank, value, concrete) in cases {
            let (object, context) = inline_field_fixture(kind, rank, value)?;
            let base = context.context();
            let mut encoded = Vec::new();
            crate::BinaryEncodable::encode(&object, &mut encoded, &base)?;
            let mut bytes = crate::fixtures::body_storage::<DynamicStructure>()
                + std::mem::size_of::<Variant>() * object.type_def.fields.len();
            if concrete {
                let child = object
                    .type_tree
                    .get_struct_type(&NodeId::from(DataTypeId::EuInformation))
                    .ok_or("missing child type")?;
                bytes += std::mem::size_of::<ExtensionObject>() * 2;
                bytes += 2
                    * (crate::fixtures::body_storage::<DynamicStructure>()
                        + std::mem::size_of::<Variant>() * child.fields.len());
            } else {
                bytes += std::mem::size_of::<i32>() * 2;
                bytes += std::mem::size_of::<u32>() * 2;
                bytes += std::mem::size_of::<i32>() * 2;
            }
            let budget = {
                let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout");
                ng_gateway_runtime::admission::ByteBudget::try_new(
                    root.checked_add(bytes).expect("test quota total"),
                )
                .expect("test budget admission")
            };
            let scope = crate::admission::DecodeScope::new(&budget);
            let ctx = base.with_decode_scope(&scope);
            let owner = ctx.load_from_binary(
                &object.type_def.node_id,
                &mut Cursor::new(&encoded),
                Some(encoded.len()),
            )?;
            drop(scope);
            assert_eq!(
                budget.used_bytes(),
                bytes
                    + ng_gateway_runtime::admission::ByteBudget::control_bytes()
                        .expect("root layout")
            );
            let decoded = owner
                .inner_as::<DynamicStructure>()
                .ok_or("missing dynamic result")?;
            assert_eq!(decoded.type_def.node_id, object.type_def.node_id);
            assert_eq!(decoded.data.len(), object.data.len());
            let mut roundtrip = Vec::new();
            crate::BinaryEncodable::encode(decoded, &mut roundtrip, &base)?;
            assert_eq!(roundtrip, encoded);
            if !concrete {
                assert_eq!(decoded, &object);
            } else {
                let Variant::Array(array) = &decoded.data[0] else {
                    return Err("missing concrete native array".into());
                };
                let Values::ExtensionObject(elements) = array.values() else {
                    return Err("concrete values lost native element storage".into());
                };
                assert_eq!(elements.len(), 2);
                for element in elements {
                    let child = element
                        .inner_as::<DynamicStructure>()
                        .ok_or("missing dynamic child")?;
                    assert_eq!(
                        child.type_def.node_id,
                        NodeId::from(DataTypeId::EuInformation)
                    );
                    assert_eq!(
                        child.data,
                        vec![
                            Variant::from(UAString::null()),
                            Variant::Int32(0),
                            Variant::from(LocalizedText::default()),
                            Variant::from(LocalizedText::default()),
                        ]
                    );
                }
            }
            drop(owner);
            assert_eq!(
                budget.used_bytes(),
                ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
            );
        }
        Ok(())
    }

    pub(crate) fn inline_field_fixture(
        data_type: DataTypeId,
        value_rank: i32,
        value: Variant,
    ) -> crate::EncodingResult<(DynamicStructure, ContextOwned)> {
        let mut tree = make_type_tree();
        tree = add_eu_information(tree);
        let id = NodeId::new(1, 5);
        let definition = crate::fixtures::structure_info(
            &(StructureDefinition {
                base_data_type: DataTypeId::Structure.into(),
                fields: Some(vec![
                    StructureField {
                        name: "Value".into(),
                        data_type: data_type.into(),
                        value_rank,
                        ..Default::default()
                    },
                    StructureField {
                        name: "Tail".into(),
                        data_type: DataTypeId::UInt32.into(),
                        value_rank: -1,
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
            "InlineField",
            Some(EncodingIds {
                binary_id: NodeId::new(1, 6),
                json_id: NodeId::new(1, 7),
                xml_id: NodeId::new(1, 8),
            }),
            false,
            &id,
            tree.parent_ids(),
        )?;
        let prepared_type = definition;
        tree = tree
            .add_type(&(id.clone()), prepared_type)
            .expect("native type fixture must be valid");
        let tree = tree.finish().expect("native type cache must publish");
        let definition = tree
            .get_struct_type(&id)
            .ok_or_else(|| Error::encoding("Missing inline fixture definition"))?
            .clone();
        let value = DynamicStructure::new_struct(
            definition,
            tree.clone(),
            vec![value, Variant::UInt32(0x4433_2211)],
        )?;
        let mut loaders = TypeLoaderCollection::new_empty();
        loaders.add_type_loader(DynamicTypeLoader::new(tree));
        let context = ContextOwned::new(
            NamespaceMap::try_default().expect("test namespace root admission"),
            loaders,
            DecodingOptions::test(),
        );
        Ok((value, context))
    }

    #[test]
    fn inline_fields_match_the_schema_binary_layout() -> crate::EncodingResult<()> {
        let cases = [
            (
                DataTypeId::Int32,
                2,
                Variant::try_from((Vec::<i32>::new(), vec![0, 3])).map_err(Error::encoding)?,
                vec![2, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0],
            ),
            (
                DataTypeId::Int32,
                2,
                Variant::try_from((vec![7_i32, 8], vec![1, 2])).map_err(Error::encoding)?,
                vec![2, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 7, 0, 0, 0, 8, 0, 0, 0],
            ),
            (
                DataTypeId::BaseDataType,
                -1,
                Variant::Int32(7),
                vec![6, 7, 0, 0, 0],
            ),
            (
                DataTypeId::BaseDataType,
                1,
                Variant::from(vec![Variant::Boolean(true), Variant::from("x")]),
                vec![2, 0, 0, 0, 1, 1, 12, 1, 0, 0, 0, b'x'],
            ),
            (
                DataTypeId::BaseDataType,
                2,
                Variant::try_from((vec![Variant::Boolean(true), Variant::from("x")], vec![1, 2]))
                    .map_err(Error::encoding)?,
                vec![
                    2, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 1, 1, 12, 1, 0, 0, 0, b'x',
                ],
            ),
        ];
        for (kind, rank, value, mut expected) in cases {
            let (structure, context) = inline_field_fixture(kind, rank, value)?;
            expected.extend_from_slice(&0x4433_2211_u32.to_le_bytes());
            let ctx = context.context();
            let mut encoded = Vec::new();
            structure.encode(&mut encoded, &ctx)?;
            assert_eq!(encoded, expected, "{kind:?} rank {rank}");
            assert_eq!(
                structure.byte_len(&ctx),
                expected.len(),
                "{kind:?} rank {rank}"
            );
            let decoded =
                ctx.load_from_binary(&NodeId::new(1, 5), &mut expected.as_slice(), None)?;
            assert_eq!(decoded.inner_as::<DynamicStructure>(), Some(&structure));
        }
        Ok(())
    }

    #[test]
    fn inline_matrix_nonpositive_dimensions_do_not_consume_the_following_field(
    ) -> crate::EncodingResult<()> {
        let value = Variant::try_from((Vec::<i32>::new(), vec![0, 3])).map_err(Error::encoding)?;
        let (expected, context) = inline_field_fixture(DataTypeId::Int32, 2, value)?;
        for first_dimension in [0_i32, -1, i32::MIN] {
            let mut bytes = Vec::new();
            for field in [2_i32, first_dimension, 3, 0x4433_2211] {
                bytes.extend_from_slice(&field.to_le_bytes());
            }
            let mut remaining = bytes.as_slice();
            let decoded =
                context
                    .context()
                    .load_from_binary(&NodeId::new(1, 5), &mut remaining, None)?;
            assert_eq!(decoded.inner_as::<DynamicStructure>(), Some(&expected));
            assert!(remaining.is_empty());
        }
        for dimensions in [vec![1_i32, 0], vec![2, i32::MAX, i32::MAX]] {
            let bytes = dimensions
                .into_iter()
                .flat_map(i32::to_le_bytes)
                .collect::<Vec<_>>();
            assert!(context
                .context()
                .load_from_binary(&NodeId::new(1, 5), &mut bytes.as_slice(), None)
                .is_err());
        }
        Ok(())
    }

    #[test]
    fn inline_field_construction_rejects_scalars_for_array_fields() {
        for rank in [1, 2] {
            assert!(inline_field_fixture(DataTypeId::Int32, rank, Variant::Int32(7)).is_err());
            assert!(
                inline_field_fixture(DataTypeId::BaseDataType, rank, Variant::Int32(7)).is_err()
            );
        }
    }

    pub(crate) fn get_namespaces() -> NamespaceMap {
        let mut namespaces = NamespaceMap::try_default().expect("test namespace root admission");
        namespaces
            .add_namespace(TYPE_NAMESPACE)
            .expect("valid native namespace fixture");
        namespaces
    }

    pub(crate) fn get_custom_union() -> ContextOwned {
        let mut type_tree = make_type_tree();
        type_tree = type_tree
            .add_parent(&(NodeId::new(1, 1)), &(DataTypeId::Structure.into()))
            .expect("native parent fixture must be valid");
        let prepared_type = crate::fixtures::structure_info(
            &(StructureDefinition {
                default_encoding_id: NodeId::null(),
                base_data_type: DataTypeId::Structure.into(),
                structure_type: crate::StructureType::Union,
                fields: Some(vec![
                    StructureField {
                        name: "Integer".into(),
                        data_type: DataTypeId::Int32.into(),
                        value_rank: -1,
                        ..Default::default()
                    },
                    StructureField {
                        name: "StringVariant".into(),
                        data_type: DataTypeId::String.into(),
                        value_rank: -1,
                        ..Default::default()
                    },
                ]),
            }),
            "MyUnion",
            Some(EncodingIds {
                binary_id: NodeId::new(1, 2),
                json_id: NodeId::new(1, 3),
                xml_id: NodeId::new(1, 4),
            }),
            false,
            &NodeId::new(1, 1),
            type_tree.parent_ids(),
        )
        .unwrap();
        type_tree = type_tree
            .add_type(&(NodeId::new(1, 1)), prepared_type)
            .expect("native type fixture must be valid");

        let loader =
            DynamicTypeLoader::new(type_tree.finish().expect("native type cache must publish"));
        let mut loaders = TypeLoaderCollection::new_empty();
        loaders.add_type_loader(loader);

        ContextOwned::new(get_namespaces(), loaders, DecodingOptions::test())
    }

    const TYPE_NAMESPACE: &str = "my.custom.namespace.uri";

    #[derive(Debug, Clone, PartialEq)]
    #[::opcua_macros::ua_encodable]
    #[derive(::opcua_macros::AdmittedClone)]
    #[opcua(types = crate)]
    pub(crate) enum MyUnion {
        Null,
        Integer(i32),
        StringVariant(UAString),
    }

    impl ExpandedMessageInfo for MyUnion {
        fn full_type_id(&self) -> crate::ExpandedNodeId {
            crate::ExpandedNodeId::new_with_namespace(TYPE_NAMESPACE, 2)
        }

        fn full_json_type_id(&self) -> crate::ExpandedNodeId {
            crate::ExpandedNodeId::new_with_namespace(TYPE_NAMESPACE, 3)
        }

        fn full_xml_type_id(&self) -> crate::ExpandedNodeId {
            crate::ExpandedNodeId::new_with_namespace(TYPE_NAMESPACE, 4)
        }

        fn full_data_type_id(&self) -> crate::ExpandedNodeId {
            crate::ExpandedNodeId::new_with_namespace(TYPE_NAMESPACE, 1)
        }
    }

    static TYPES: LazyLock<TypeLoaderInstance> = LazyLock::new(|| {
        let mut inst = crate::TypeLoaderInstance::new();
        inst.add_binary_type(
            1,
            2,
            crate::extension_object::ExtensionObject::decode_binary::<MyUnion>,
        );
        #[cfg(feature = "json")]
        inst.add_json_type(
            1,
            3,
            crate::extension_object::ExtensionObject::decode_json::<MyUnion>,
        );
        #[cfg(feature = "xml")]
        inst.add_xml_type(
            1,
            4,
            crate::extension_object::ExtensionObject::decode_xml::<MyUnion>,
        );
        inst
    });

    pub(crate) struct MyUnionTypeLoader;

    impl StaticTypeLoader for MyUnionTypeLoader {
        fn instance() -> &'static TypeLoaderInstance {
            &TYPES
        }

        fn namespace() -> &'static str {
            TYPE_NAMESPACE
        }
    }

    #[test]
    fn union_round_trip() {
        let ctx = get_custom_union();

        let mut write_buf = Vec::<u8>::new();
        let mut cursor = Cursor::new(&mut write_buf);

        let obj = crate::fixtures::body(&(MyUnion::Integer(123)), &ctx.context());

        // Encode the object, using the regular BinaryEncodable implementation
        BinaryEncodable::encode(&obj, &mut cursor, &ctx.context()).unwrap();
        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();

        let obj2: ExtensionObject = BinaryDecodable::decode(&mut cursor, &ctx.context()).unwrap();

        // Decode it back, resulting in a dynamic structure.
        let value = obj2.inner_as::<DynamicStructure>().unwrap();
        assert_eq!(value.data.len(), 1);

        assert_eq!(value.data[0], Variant::from(123i32));
        assert_eq!(value.discriminant, 1);

        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();
        BinaryEncodable::encode(&obj2, &mut cursor, &ctx.context()).unwrap();

        // Make a new context, this time with the regular decoder for MyUnion
        let mut ctx = ContextOwned::new_default(get_namespaces(), DecodingOptions::test());
        ctx.loaders_mut().add_type_loader(MyUnionTypeLoader);
        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();
        let obj3: ExtensionObject = BinaryDecodable::decode(&mut cursor, &ctx.context()).unwrap();

        assert_eq!(obj, obj3);
    }

    #[test]
    fn union_null() {
        let ctx = get_custom_union();

        let mut write_buf = Vec::<u8>::new();
        let mut cursor = Cursor::new(&mut write_buf);

        let obj = crate::fixtures::body(&(MyUnion::Null), &ctx.context());

        // Encode the object, using the regular BinaryEncodable implementation
        BinaryEncodable::encode(&obj, &mut cursor, &ctx.context()).unwrap();
        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();

        let obj2: ExtensionObject = BinaryDecodable::decode(&mut cursor, &ctx.context()).unwrap();

        // Decode it back, resulting in a dynamic structure.
        let value = obj2.inner_as::<DynamicStructure>().unwrap();
        assert_eq!(value.data.len(), 0);
        assert_eq!(value.discriminant, 0);

        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();
        BinaryEncodable::encode(&obj2, &mut cursor, &ctx.context()).unwrap();

        // Make a new context, this time with the regular decoder for MyUnion
        let mut ctx = ContextOwned::new_default(get_namespaces(), DecodingOptions::test());
        ctx.loaders_mut().add_type_loader(MyUnionTypeLoader);
        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();
        let obj3: ExtensionObject = BinaryDecodable::decode(&mut cursor, &ctx.context()).unwrap();

        assert_eq!(obj, obj3);
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use crate::{
        custom::{DataTypeVariant, ParentIds, TypeTreeBuilder},
        DataTypeId,
    };
    use ng_gateway_runtime::admission::ByteBudget;

    /// A native loader cannot retain a metered tree after its original admission has retired.
    #[test]
    fn native_type_cache_loader_retains_original_tree_admission() -> crate::EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let id = NodeId::new(2, "x".repeat(20_000));
        let parents = ParentIds::new(&budget).add_type(&id, &DataTypeId::Structure.into())?;
        let tree = TypeTreeBuilder::new(parents).finish()?;
        let loader = DynamicTypeLoader::new(tree.clone());
        drop(tree);
        assert!(
            matches!(
                loader.type_tree.parent_ids().get_data_type_variant(&id),
                Some(DataTypeVariant::Structure)
            ),
            "actual loader lost its retained type metadata"
        );
        assert!(
            budget.used_bytes()
                >= 20_000
                    + ng_gateway_runtime::admission::ByteBudget::control_bytes()
                        .expect("root layout"),
            "native loader retained variable type metadata after its original credit retired"
        );
        drop(loader);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "optional_fields_tests.rs"]
mod optional_fields_tests;

#[cfg(test)]
#[path = "codec_failure_contracts.rs"]
mod codec_failure_contracts;

impl crate::admission::cloning::AdmittedClone for DynamicStructure {
    fn try_clone(&self, scope: &crate::admission::DecodeScope) -> crate::EncodingResult<Self> {
        Ok(Self {
            type_def: self.type_def.clone(),
            type_tree: self.type_tree.clone(),
            discriminant: self.discriminant,
            data: crate::admission::cloning::AdmittedClone::try_clone(&self.data, scope)?,
        })
    }
}
