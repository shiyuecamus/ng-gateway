use crate::array::values::Values;
use std::io::Write;

use crate::extension_object::ExtensionObject;
use {
    crate::xml::encoding::*, crate::Array, crate::ByteString, crate::Context, crate::DataValue,
    crate::DateTime, crate::DiagnosticInfo, crate::EncodingResult, crate::Error,
    crate::ExpandedNodeId, crate::Guid, crate::LocalizedText, crate::NodeId, crate::QualifiedName,
    crate::StatusCode, crate::StructureType, crate::UAString, crate::Variant,
    crate::VariantScalarTypeId, crate::XmlElement,
};

use super::decode_fields::DecodedFields;
use super::type_tree::{ParsedStructureField, StructTypeInfo};
use super::{DynamicStructure, DynamicTypeLoader};

impl XmlType for DynamicStructure {
    // Should never be used, kept as a fallback.
    const TAG: &'static str = "Unknown";
    fn tag(&self) -> &str {
        &self.type_def.name
    }
}

impl DynamicStructure {
    fn xml_encode_field(
        &self,
        stream: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn Write>,
        f: &Variant,
        field: &ParsedStructureField,
        ctx: &Context<'_>,
    ) -> EncodingResult<()> {
        stream.write_start(&field.name)?;
        if field.scalar_type == VariantScalarTypeId::Variant && field.value_rank <= 0 {
            f.encode(stream, ctx)?;
            stream.write_end(&field.name)?;
            return Ok(());
        }
        match f {
            Variant::Reserved(_) => Err(Error::encoding("reserved Variant IDs cannot be encoded")),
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
                    body.encode_xml(stream, ctx)
                }
            }
            Variant::Array(a) => {
                if field.value_rank > 1 {
                    let Some(dims) = a.dimensions() else {
                        return Err(Error::encoding(
                            "ArrayDimensions are required for fields with value rank > 1",
                        ));
                    };
                    if dims.len() as i32 != field.value_rank {
                        return Err(Error::encoding(
                            "ArrayDimensions must have length equal to field valuerank",
                        ));
                    }
                    // For some incredibly annoying reason, OPC-UA insists that dimensions be
                    // encoded as _signed_ integers. For other encoders it's irrelevant,
                    // but it matters for XML.
                    let dims: Vec<_> = dims.iter().map(|d| *d as i32).collect();
                    stream.encode_child("Dimensions", &dims, ctx)?;

                    stream.write_start("Elements")?;
                    for item in a.values().iter() {
                        if let crate::array::values::Ref::ExtensionObject(object) = item {
                            let field_type =
                                self.type_tree.get_struct_type(&field.type_id).ok_or_else(
                                    || Error::encoding("Missing dynamic array element type"),
                                )?;
                            if !field_type.is_abstract {
                                let body = object.body().ok_or_else(|| {
                                    Error::encoding("Missing concrete array element body")
                                })?;
                                stream.write_start(&field_type.name)?;
                                body.encode_xml(stream, ctx)?;
                                stream.write_end(&field_type.name)?;
                                continue;
                            }
                        }
                        item.encode_xml_element(stream, ctx)?;
                    }
                    stream.write_end("Elements")?;
                } else {
                    for item in a.values().iter() {
                        if let crate::array::values::Ref::ExtensionObject(object) = item {
                            let field_type =
                                self.type_tree.get_struct_type(&field.type_id).ok_or_else(
                                    || Error::encoding("Missing dynamic array element type"),
                                )?;
                            if !field_type.is_abstract {
                                let body = object.body().ok_or_else(|| {
                                    Error::encoding("Missing concrete array element body")
                                })?;
                                stream.write_start(&field_type.name)?;
                                body.encode_xml(stream, ctx)?;
                                stream.write_end(&field_type.name)?;
                                continue;
                            }
                        }
                        item.encode_xml_element(stream, ctx)?;
                    }
                }
                Ok(())
            }
            Variant::Empty => Ok(()),
            Variant::Boolean(v) => v.encode(stream, ctx),
            Variant::SByte(v) => v.encode(stream, ctx),
            Variant::Byte(v) => v.encode(stream, ctx),
            Variant::Int16(v) => v.encode(stream, ctx),
            Variant::UInt16(v) => v.encode(stream, ctx),
            Variant::Int32(v) => v.encode(stream, ctx),
            Variant::UInt32(v) => v.encode(stream, ctx),
            Variant::Int64(v) => v.encode(stream, ctx),
            Variant::UInt64(v) => v.encode(stream, ctx),
            Variant::Float(v) => v.encode(stream, ctx),
            Variant::Double(v) => v.encode(stream, ctx),
            Variant::String(v) => v.encode(stream, ctx),
            Variant::DateTime(v) => v.encode(stream, ctx),
            Variant::Guid(v) => v.encode(stream, ctx),
            Variant::StatusCode(v) => v.encode(stream, ctx),
            Variant::ByteString(v) => v.encode(stream, ctx),
            Variant::XmlElement(v) => v.encode(stream, ctx),
            Variant::QualifiedName(v) => v.encode(stream, ctx),
            Variant::LocalizedText(v) => v.encode(stream, ctx),
            Variant::NodeId(v) => v.encode(stream, ctx),
            Variant::ExpandedNodeId(v) => v.encode(stream, ctx),
            Variant::DataValue(v) => v.encode(stream, ctx),
            Variant::DiagnosticInfo(v) => v.encode(stream, ctx),
        }?;
        stream.write_end(&field.name)?;
        Ok(())
    }
}

impl DynamicTypeLoader {
    fn xml_decode_field_value(
        &self,
        field: &ParsedStructureField,
        stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn std::io::Read>,
        ctx: &Context<'_>,
    ) -> EncodingResult<Variant> {
        match field.scalar_type {
            VariantScalarTypeId::Boolean => {
                Ok(Variant::from(<bool as XmlDecodable>::decode(stream, ctx)?))
            }
            VariantScalarTypeId::SByte => {
                Ok(Variant::from(<i8 as XmlDecodable>::decode(stream, ctx)?))
            }
            VariantScalarTypeId::Byte => {
                Ok(Variant::from(<u8 as XmlDecodable>::decode(stream, ctx)?))
            }
            VariantScalarTypeId::Int16 => {
                Ok(Variant::from(<i16 as XmlDecodable>::decode(stream, ctx)?))
            }
            VariantScalarTypeId::UInt16 => {
                Ok(Variant::from(<u16 as XmlDecodable>::decode(stream, ctx)?))
            }
            VariantScalarTypeId::Int32 => {
                Ok(Variant::from(<i32 as XmlDecodable>::decode(stream, ctx)?))
            }
            VariantScalarTypeId::UInt32 => {
                Ok(Variant::from(<u32 as XmlDecodable>::decode(stream, ctx)?))
            }
            VariantScalarTypeId::Int64 => {
                Ok(Variant::from(<i64 as XmlDecodable>::decode(stream, ctx)?))
            }
            VariantScalarTypeId::UInt64 => {
                Ok(Variant::from(<u64 as XmlDecodable>::decode(stream, ctx)?))
            }
            VariantScalarTypeId::Float => {
                Ok(Variant::from(<f32 as XmlDecodable>::decode(stream, ctx)?))
            }
            VariantScalarTypeId::Double => {
                Ok(Variant::from(<f64 as XmlDecodable>::decode(stream, ctx)?))
            }
            VariantScalarTypeId::String => Ok(Variant::from(<UAString as XmlDecodable>::decode(
                stream, ctx,
            )?)),
            VariantScalarTypeId::DateTime => Ok(Variant::from(<DateTime as XmlDecodable>::decode(
                stream, ctx,
            )?)),
            VariantScalarTypeId::Guid => {
                Ok(Variant::from(<Guid as XmlDecodable>::decode(stream, ctx)?))
            }
            VariantScalarTypeId::ByteString => Ok(Variant::from(
                <ByteString as XmlDecodable>::decode(stream, ctx)?,
            )),
            VariantScalarTypeId::XmlElement => Ok(Variant::from(
                <XmlElement as XmlDecodable>::decode(stream, ctx)?,
            )),
            VariantScalarTypeId::NodeId => Ok(Variant::from(<NodeId as XmlDecodable>::decode(
                stream, ctx,
            )?)),
            VariantScalarTypeId::ExpandedNodeId => Ok(Variant::from(
                <ExpandedNodeId as XmlDecodable>::decode(stream, ctx)?,
            )),
            VariantScalarTypeId::StatusCode => Ok(Variant::from(
                <StatusCode as XmlDecodable>::decode(stream, ctx)?,
            )),
            VariantScalarTypeId::QualifiedName => Ok(Variant::from(
                <QualifiedName as XmlDecodable>::decode(stream, ctx)?,
            )),
            VariantScalarTypeId::LocalizedText => Ok(Variant::from(
                <LocalizedText as XmlDecodable>::decode(stream, ctx)?,
            )),
            VariantScalarTypeId::ExtensionObject => {
                let Some(field_ty) = self.type_tree.get_struct_type(&field.type_id) else {
                    return Err(Error::decoding(format!(
                        "Dynamic type field missing from type tree: {}",
                        field.type_id
                    )));
                };

                if field_ty.is_abstract {
                    Ok(Variant::from(<ExtensionObject as XmlDecodable>::decode(
                        stream, ctx,
                    )?))
                } else {
                    Ok(Variant::from(ctx.load_from_xml(
                        &field_ty.node_id,
                        stream,
                        &field_ty.name,
                    )?))
                }
            }
            VariantScalarTypeId::DataValue => Ok(Variant::from(
                <DataValue as XmlDecodable>::decode(stream, ctx)?,
            )),
            crate::VariantScalarTypeId::Variant => <Variant as XmlDecodable>::decode(stream, ctx),
            VariantScalarTypeId::DiagnosticInfo => Ok(Variant::from(
                <DiagnosticInfo as XmlDecodable>::decode(stream, ctx)?,
            )),
        }
    }

    fn xml_decode_field(
        &self,
        field: &ParsedStructureField,
        stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn std::io::Read>,
        ctx: &Context<'_>,
    ) -> EncodingResult<Variant> {
        if field.value_rank > 1 {
            let mut values = Values::empty(field.scalar_type);
            let mut dims = Vec::new();
            stream.iter_children(
                |key, stream, ctx| {
                    match key.as_str() {
                        "Dimensions" => {
                            if !dims.is_empty() {
                                return Err(Error::decoding("Duplicate inline matrix dimensions"));
                            }
                            dims = Vec::<i32>::decode(stream, ctx)?;
                            if dims.len() != field.value_rank as usize {
                                return Err(Error::decoding(
                                    "Inline matrix dimensions must match its field rank",
                                ));
                            }
                        }
                        "Elements" => stream.iter_children_include_empty(
                            |_, stream, ctx| {
                                if values.len() >= ctx.options().max_array_length {
                                    return Err(Error::decoding(
                                        "Dynamic XML array exceeds native policy",
                                    ));
                                }
                                let Some(stream) = stream else {
                                    values
                                        .push_variant(Variant::get_variant_default(
                                            field.scalar_type,
                                        ))
                                        .map_err(Error::decoding)?;
                                    return Ok(());
                                };
                                let r = self.xml_decode_field_value(field, stream, ctx)?;
                                values.push_variant(r).map_err(Error::decoding)?;
                                Ok(())
                            },
                            ctx,
                        )?,
                        r => {
                            return Err(Error::decoding(format!(
                                "Invalid field in Matrix content: {r}"
                            )))
                        }
                    }
                    Ok(())
                },
                ctx,
            )?;
            if dims.len() != field.value_rank as usize {
                return Err(Error::decoding("Missing inline matrix dimensions"));
            }
            let dimensions = dims
                .into_iter()
                .map(|dimension| u32::try_from(dimension).unwrap_or(0))
                .collect::<Vec<_>>();
            Array::try_from((values, dimensions))
                .map(Variant::from)
                .map_err(Error::decoding)
        } else if field.value_rank > 0 {
            let mut values = Values::empty(field.scalar_type);
            stream.iter_children_include_empty(
                |_, stream, ctx| {
                    if values.len() >= ctx.options().max_array_length {
                        return Err(Error::decoding("Dynamic XML array exceeds native policy"));
                    }
                    let Some(stream) = stream else {
                        values
                            .push_variant(Variant::get_variant_default(field.scalar_type))
                            .map_err(Error::decoding)?;
                        return Ok(());
                    };
                    let r = self.xml_decode_field_value(field, stream, ctx)?;
                    values.push_variant(r).map_err(Error::decoding)?;
                    Ok(())
                },
                ctx,
            )?;
            Ok(Variant::from(Array::from(values)))
        } else {
            self.xml_decode_field_value(field, stream, ctx)
        }
    }

    pub(super) fn xml_decode_type_inner(
        &self,
        stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn std::io::Read>,
        ctx: &Context<'_>,
        t: &StructTypeInfo,
    ) -> EncodingResult<DynamicStructure> {
        if !t.is_supported() {
            return Err(Error::decoding("unsupported dynamic structure type"));
        }
        let _depth = ctx.options().depth_lock()?;
        match t.structure_type {
            StructureType::Structure | StructureType::StructureWithOptionalFields => {
                let mut fields = DecodedFields::new(ctx, t.fields.len())?;
                stream.iter_children(
                    |key, stream, ctx| {
                        let Some(index) = t.field_index(&key) else {
                            stream.skip_value()?;
                            return Ok(());
                        };
                        fields.read(index, || {
                            self.xml_decode_field(&t.fields[index], stream, ctx)
                        })
                    },
                    ctx,
                )?;
                let data = fields.finish(t)?;

                Ok(DynamicStructure {
                    type_def: t.clone(),
                    discriminant: 0,
                    type_tree: self.type_tree.clone(),
                    data,
                })
            }
            StructureType::Union => {
                let mut value: Option<Variant> = None;
                let mut discriminant: Option<u32> = None;

                stream.iter_children(
                    |key, stream, ctx| {
                        match key.as_str() {
                            "SwitchField" => {
                                discriminant = Some(u32::decode(stream, ctx)?);
                            }
                            r => {
                                let Some((idx, value_field)) =
                                    t.fields.iter().enumerate().find(|(_, f)| f.name == r)
                                else {
                                    stream.skip_value()?;
                                    return Ok(());
                                };

                                // If we've read the discriminant, double check that it matches the field name.
                                // OPC-UA unions are really only allowed to have two fields, but we can try to handle
                                // weird payloads anyway.
                                // Technically doesn't handle cases where there are multiple options _and_ the discriminant
                                // is late, but that violates the standard so it's probably fine.
                                if discriminant.is_some_and(|d| d != (idx + 1) as u32) {
                                    stream.skip_value()?;
                                } else {
                                    value =
                                        Some(self.xml_decode_field(value_field, stream, ctx)?);
                                    discriminant = Some((idx + 1) as u32);
                                }
                            }
                        }
                        Ok(())
                    },
                    ctx,
                )?;

                let (Some(value), Some(discriminant)) = (value, discriminant) else {
                    return DynamicStructure::new_null_union(t.clone(), self.type_tree.clone());
                };

                if discriminant == 0 {
                    return DynamicStructure::new_null_union(t.clone(), self.type_tree.clone());
                }

                ctx.options().admit_array::<Variant>(1)?;
                Ok(DynamicStructure {
                    type_def: t.clone(),
                    discriminant,
                    type_tree: self.type_tree.clone(),
                    data: vec![value],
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

impl XmlEncodable for DynamicStructure {
    fn encode(
        &self,
        stream: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn std::io::Write>,
        ctx: &Context<'_>,
    ) -> EncodingResult<()> {
        if !self.type_def.is_supported() {
            return Err(Error::encoding("unsupported dynamic structure type"));
        }
        let s = &self.type_def;
        match s.structure_type {
            StructureType::Structure => {
                for (value, field) in self.data.iter().zip(s.fields.iter()) {
                    self.xml_encode_field(stream, value, field, ctx)?;
                }
            }
            StructureType::StructureWithOptionalFields => {
                let mut encoding_mask = 0u32;
                let mut optional_idx = 0;
                for (value, field) in self.data.iter().zip(s.fields.iter()) {
                    if field.is_optional {
                        if !matches!(value, Variant::Empty) {
                            encoding_mask |= 1 << optional_idx;
                        }
                        optional_idx += 1;
                    }
                }
                stream.encode_child("EncodingMask", &encoding_mask, ctx)?;
                for (value, field) in self.data.iter().zip(s.fields.iter()) {
                    if !field.is_optional || !matches!(value, Variant::Empty) {
                        self.xml_encode_field(stream, value, field, ctx)?;
                    }
                }
            }
            StructureType::Union => {
                stream.encode_child("SwitchField", &self.discriminant, ctx)?;
                let (Some(value), Some(field)) = (
                    self.data.first(),
                    s.fields.get(self.discriminant as usize - 1),
                ) else {
                    return Err(Error::encoding(
                        "Discriminant was out of range of known fields",
                    ));
                };
                self.xml_encode_field(stream, value, field, ctx)?;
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

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Seek, Write};

    use crate::extension_object::ExtensionObject;
    use crate::namespaces::NamespaceMap;
    use {
        crate::custom::custom_struct::tests::get_custom_union,
        crate::custom::custom_struct::tests::get_namespaces,
        crate::custom::custom_struct::tests::inline_field_fixture,
        crate::custom::custom_struct::tests::MyUnion,
        crate::custom::custom_struct::tests::MyUnionTypeLoader, crate::xml::encoding::*,
        crate::ContextOwned, crate::DataTypeId, crate::DecodingOptions, crate::EUInformation,
        crate::LocalizedText, crate::NodeId, crate::StructureDefinition, crate::StructureField,
        crate::TypeLoaderCollection, crate::Variant,
    };

    use crate::custom::EncodingIds;
    use crate::custom::{
        custom_struct::tests::{add_eu_information, make_type_tree},
        DynamicStructure, DynamicTypeLoader,
    };

    #[test]
    fn inline_fields_xml_retains_empty_shapes_and_variant_elements() -> crate::EncodingResult<()> {
        let variants = vec![Variant::Boolean(true), Variant::from("x")];
        let cases = [
            (
                DataTypeId::Int32,
                2,
                Variant::try_from((Vec::<i32>::new(), vec![0, 3]))
                    .map_err(crate::Error::encoding)?,
            ),
            (
                DataTypeId::Int32,
                2,
                Variant::try_from((Vec::<i32>::new(), vec![2, 0]))
                    .map_err(crate::Error::encoding)?,
            ),
            (
                DataTypeId::Int32,
                2,
                Variant::try_from((vec![7_i32, 8], vec![2, 1])).map_err(crate::Error::encoding)?,
            ),
            (DataTypeId::BaseDataType, 1, Variant::from(variants.clone())),
            (
                DataTypeId::BaseDataType,
                2,
                Variant::try_from((variants, vec![1, 2])).map_err(crate::Error::encoding)?,
            ),
        ];
        for (kind, rank, value) in cases {
            let (structure, context) = inline_field_fixture(kind, rank, value)?;
            let object = crate::fixtures::body(&(structure), &context.context());
            let ctx = context.context();
            let mut encoded = Vec::new();
            let mut writer =
                opcua_xml::encoding::writer::XmlStreamWriter::new(&mut encoded as &mut dyn Write);
            XmlEncodable::encode(&object, &mut writer, &ctx)?;
            let decoded = crate::fixtures::decode_xml_body::<ExtensionObject>(&encoded, &ctx)?;
            assert_eq!(decoded, object);
        }
        Ok(())
    }

    #[test]
    fn inline_fields_xml_counts_empty_array_elements_before_retention() -> crate::EncodingResult<()>
    {
        for rank in [1, 2] {
            let values = vec![crate::UAString::null(); 3];
            let value = if rank == 1 {
                Variant::from(values)
            } else {
                Variant::try_from((values, vec![1, 3])).map_err(crate::Error::encoding)?
            };
            let (structure, mut context) = inline_field_fixture(DataTypeId::String, rank, value)?;
            let object = crate::fixtures::body(&(structure), &context.context());
            let mut encoded = Vec::new();
            let mut writer =
                opcua_xml::encoding::writer::XmlStreamWriter::new(&mut encoded as &mut dyn Write);
            XmlEncodable::encode(&object, &mut writer, &context.context())?;
            let expanded = String::from_utf8(encoded).map_err(crate::Error::decoding)?;
            assert_eq!(expanded.matches("<String></String>").count(), 3);
            context.options_mut().max_array_length = 2;
            for xml in [
                expanded.clone(),
                expanded.replace("<String></String>", "<String/>"),
            ] {
                assert!(
                    crate::fixtures::decode_xml_body::<ExtensionObject>(
                        xml.as_bytes(),
                        &context.context()
                    )
                    .is_err(),
                    "rank {rank}, {xml}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn xml_dynamic_struct_round_trip() {
        let mut type_tree = make_type_tree();
        type_tree = add_eu_information(type_tree);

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
        let mut writer =
            opcua_xml::encoding::writer::XmlStreamWriter::new(&mut cursor as &mut dyn Write);

        let obj = crate::fixtures::body(
            &(EUInformation {
                namespace_uri: "my.namespace.uri".into(),
                unit_id: 5,
                display_name: "Degrees Celsius".into(),
                description: "Description".into(),
            }),
            &ctx.context(),
        );

        XmlEncodable::encode(&obj, &mut writer, &ctx.context()).unwrap();
        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();

        let obj2: ExtensionObject =
            crate::fixtures::decode_xml_body(cursor.get_ref().as_slice(), &ctx.context())
                .expect("valid current XML body fixture");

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
        let mut writer =
            opcua_xml::encoding::writer::XmlStreamWriter::new(&mut cursor as &mut dyn Write);
        XmlEncodable::encode(&obj2, &mut writer, &ctx.context()).unwrap();

        // Make a new context, this time with the regular decoder for EUInformation
        let ctx = ContextOwned::new_default(
            NamespaceMap::try_default().expect("test namespace root admission"),
            DecodingOptions::test(),
        );
        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();
        let obj3: ExtensionObject =
            crate::fixtures::decode_xml_body(cursor.get_ref().as_slice(), &ctx.context())
                .expect("valid current XML body fixture");

        assert_eq!(obj, obj3);
    }

    #[test]
    fn xml_dynamic_nested_struct_round_trip() {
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
            "EUInformation",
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
        let mut writer =
            opcua_xml::encoding::writer::XmlStreamWriter::new(&mut cursor as &mut dyn Write);

        XmlEncodable::encode(&obj, &mut writer, &ctx.context()).unwrap();

        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();

        println!("{}", std::str::from_utf8(cursor.get_ref()).unwrap());

        let obj2: ExtensionObject =
            crate::fixtures::decode_xml_body(cursor.get_ref().as_slice(), &ctx.context())
                .expect("valid current XML body fixture");

        assert_eq!(obj, obj2);
    }

    #[test]
    fn union_round_trip() {
        let ctx = get_custom_union();

        let mut write_buf = Vec::<u8>::new();
        let mut cursor = Cursor::new(&mut write_buf);

        let obj = crate::fixtures::body(&(MyUnion::Integer(123)), &ctx.context());

        let mut writer =
            opcua_xml::encoding::writer::XmlStreamWriter::new(&mut cursor as &mut dyn Write);

        // Encode the object, using the regular XmlEncodable implementation
        XmlEncodable::encode(&obj, &mut writer, &ctx.context()).unwrap();
        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();

        let obj2: ExtensionObject =
            crate::fixtures::decode_xml_body(cursor.get_ref().as_slice(), &ctx.context())
                .expect("valid current XML body fixture");

        // Decode it back, resulting in a dynamic structure.
        let value = obj2.inner_as::<DynamicStructure>().unwrap();
        assert_eq!(value.data.len(), 1);

        assert_eq!(value.data[0], Variant::from(123i32));
        assert_eq!(value.discriminant, 1);

        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();
        let mut writer =
            opcua_xml::encoding::writer::XmlStreamWriter::new(&mut cursor as &mut dyn Write);
        XmlEncodable::encode(&obj2, &mut writer, &ctx.context()).unwrap();

        // Make a new context, this time with the regular decoder for MyUnion
        let mut ctx = ContextOwned::new_default(get_namespaces(), DecodingOptions::test());
        ctx.loaders_mut().add_type_loader(MyUnionTypeLoader);
        cursor.seek(std::io::SeekFrom::Start(0)).unwrap();
        let obj3: ExtensionObject =
            crate::fixtures::decode_xml_body(cursor.get_ref().as_slice(), &ctx.context())
                .expect("valid current XML body fixture");

        assert_eq!(obj, obj3);
    }
}
