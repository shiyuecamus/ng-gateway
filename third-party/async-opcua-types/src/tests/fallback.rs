//! Tests for the fallback type loader, in various combinations.

#[cfg(feature = "json")]
use std::io::Read;
#[cfg(any(feature = "json", feature = "xml"))]
use std::io::Write;
use std::io::{Cursor, Seek, SeekFrom};

#[cfg(feature = "json")]
use struson::{
    reader::JsonStreamReader,
    writer::{JsonStreamWriter, JsonWriter},
};

use crate::{
    admission::Decoded,
    extension_object::{body::ExtensionBody, ExtensionObject},
};
#[cfg(feature = "json")]
use crate::{
    json::{JsonDecodable, JsonEncodable},
    JsonBody,
};
use crate::{
    BinaryDecodable, BinaryEncodable, ByteStringBody, ContextOwned, ExpandedMessageInfo,
    Identifier, KeyValuePair, NodeId, TypeLoader,
};
#[cfg(feature = "xml")]
use {crate::xml::encoding::XmlEncodable, crate::XmlBody};

#[::opcua_macros::ua_encodable]
#[derive(::opcua_macros::AdmittedClone, Debug, Clone, PartialEq)]
#[opcua(types = crate)]
struct CustomType {
    data: KeyValuePair,
    foo: i32,
    bar: u32,
}

impl ExpandedMessageInfo for CustomType {
    fn full_type_id(&self) -> crate::ExpandedNodeId {
        NodeId::new(1, "customtype-binary").into()
    }

    fn full_json_type_id(&self) -> crate::ExpandedNodeId {
        NodeId::new(1, "customtype-json").into()
    }

    fn full_xml_type_id(&self) -> crate::ExpandedNodeId {
        NodeId::new(1, "customtype-xml").into()
    }

    fn full_data_type_id(&self) -> crate::ExpandedNodeId {
        NodeId::new(1, "customtype").into()
    }
}

impl Default for CustomType {
    fn default() -> Self {
        Self {
            data: KeyValuePair {
                key: "test".into(),
                value: 123.into(),
            },
            foo: 321,
            bar: 1,
        }
    }
}

struct MyTypeLoader;

impl TypeLoader for MyTypeLoader {
    #[cfg(feature = "xml")]
    fn load_from_xml(
        &self,
        node_id: &crate::NodeId,
        stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn std::io::Read>,
        ctx: &crate::Context<'_>,
        _name: &str,
    ) -> Option<crate::EncodingResult<crate::extension_object::ExtensionObject>> {
        let Identifier::String(s) = &node_id.identifier else {
            return None;
        };
        if !s.as_ref().contains("customtype") {
            return None;
        }
        Some(crate::extension_object::ExtensionObject::decode_xml::<
            CustomType,
        >(stream, ctx))
    }

    #[cfg(feature = "json")]
    fn load_from_json(
        &self,
        node_id: &crate::NodeId,
        stream: &mut crate::json::JsonStreamReader<&mut dyn std::io::Read>,
        ctx: &crate::Context<'_>,
    ) -> Option<crate::EncodingResult<crate::extension_object::ExtensionObject>> {
        let Identifier::String(s) = &node_id.identifier else {
            return None;
        };
        if !s.as_ref().contains("customtype") {
            return None;
        }
        Some(crate::extension_object::ExtensionObject::decode_json::<
            CustomType,
        >(stream, ctx))
    }

    fn load_from_binary(
        &self,
        node_id: &NodeId,
        stream: &mut dyn std::io::Read,
        ctx: &crate::Context<'_>,
        _length: Option<usize>,
    ) -> Option<crate::EncodingResult<crate::extension_object::ExtensionObject>> {
        let Identifier::String(s) = &node_id.identifier else {
            return None;
        };
        if !s.as_ref().contains("customtype") {
            return None;
        }
        Some(crate::extension_object::ExtensionObject::decode_binary::<
            CustomType,
        >(stream, ctx))
    }
}

#[test]
fn test_fallback_binary() {
    let v = CustomType::default();
    let mut ctx = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let to_encode = crate::fixtures::body(&v, &ctx.context());
    let buf = Vec::<u8>::new();
    let mut cursor = Cursor::new(buf);
    BinaryEncodable::encode(&to_encode, &mut cursor, &ctx.context()).unwrap();

    cursor.seek(std::io::SeekFrom::Start(0)).unwrap();
    let decoded =
        <ExtensionObject as BinaryDecodable>::decode(&mut cursor, &ctx.context()).unwrap();
    let view = ExtensionBody::<ByteStringBody>::try_from(decoded)
        .expect("decoded fixture must keep its concrete type");
    let elem: Decoded<Box<ByteStringBody>> =
        Decoded::try_from(view).expect("fixture extraction must retain the actual Box");
    assert_eq!(elem.encoding_id(), &v.full_type_id().node_id);

    // Serialize it back, then decode it with the real type loader.
    let to_encode = ExtensionObject::from(ExtensionBody::from(elem));
    cursor.seek(SeekFrom::Start(0)).unwrap();
    cursor.get_mut().clear();
    BinaryEncodable::encode(&to_encode, &mut cursor, &ctx.context()).unwrap();

    ctx.loaders_mut().add_type_loader(MyTypeLoader);
    cursor.seek(SeekFrom::Start(0)).unwrap();
    let decoded =
        <ExtensionObject as BinaryDecodable>::decode(&mut cursor, &ctx.context()).unwrap();
    let view = ExtensionBody::<CustomType>::try_from(decoded)
        .expect("decoded fixture must keep its concrete type");
    let elem: Decoded<Box<CustomType>> =
        Decoded::try_from(view).expect("fixture extraction must retain the actual Box");
    assert_eq!(**elem, v);
}

#[test]
#[cfg(feature = "xml")]
fn test_fallback_xml() {
    let v = CustomType::default();
    let mut ctx = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let to_encode = crate::fixtures::body(&v, &ctx.context());
    let buf = Vec::<u8>::new();
    let mut cursor = Cursor::new(buf);
    let mut writer =
        opcua_xml::encoding::writer::XmlStreamWriter::new(&mut cursor as &mut dyn Write);
    XmlEncodable::encode(&to_encode, &mut writer, &ctx.context()).unwrap();

    cursor.seek(std::io::SeekFrom::Start(0)).unwrap();
    let decoded: ExtensionObject =
        crate::fixtures::decode_xml_body(cursor.get_ref(), &ctx.context())
            .expect("valid current fallback XML fixture");
    let view = ExtensionBody::<XmlBody>::try_from(decoded)
        .expect("decoded fixture must keep its concrete type");
    let elem: Decoded<Box<XmlBody>> =
        Decoded::try_from(view).expect("fixture extraction must retain the actual Box");
    assert_eq!(elem.encoding_id(), &v.full_xml_type_id().node_id);

    // Serialize it back, then decode it with the real type loader.
    let to_encode = ExtensionObject::from(ExtensionBody::from(elem));
    cursor.seek(SeekFrom::Start(0)).unwrap();
    cursor.get_mut().clear();
    let mut writer =
        opcua_xml::encoding::writer::XmlStreamWriter::new(&mut cursor as &mut dyn Write);
    XmlEncodable::encode(&to_encode, &mut writer, &ctx.context()).unwrap();

    ctx.loaders_mut().add_type_loader(MyTypeLoader);
    cursor.seek(SeekFrom::Start(0)).unwrap();
    let decoded: ExtensionObject =
        crate::fixtures::decode_xml_body(cursor.get_ref(), &ctx.context())
            .expect("valid current fallback XML fixture");
    let view = ExtensionBody::<CustomType>::try_from(decoded)
        .expect("decoded fixture must keep its concrete type");
    let elem: Decoded<Box<CustomType>> =
        Decoded::try_from(view).expect("fixture extraction must retain the actual Box");
    assert_eq!(**elem, v);
}

#[test]
#[cfg(feature = "json")]
fn test_fallback_json() {
    let v = CustomType::default();
    let mut ctx = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let to_encode = crate::fixtures::body(&v, &ctx.context());
    let buf = Vec::<u8>::new();
    let mut cursor = Cursor::new(buf);
    let mut writer = JsonStreamWriter::new(&mut cursor as &mut dyn Write);
    JsonEncodable::encode(&to_encode, &mut writer, &ctx.context()).unwrap();
    writer.finish_document().unwrap();

    cursor.seek(std::io::SeekFrom::Start(0)).unwrap();
    let mut reader = JsonStreamReader::new(&mut cursor as &mut dyn Read);
    let decoded = <ExtensionObject as JsonDecodable>::decode(&mut reader, &ctx.context()).unwrap();
    let view = ExtensionBody::<JsonBody>::try_from(decoded)
        .expect("decoded fixture must keep its concrete type");
    let elem: Decoded<Box<JsonBody>> =
        Decoded::try_from(view).expect("fixture extraction must retain the actual Box");
    assert_eq!(elem.encoding_id(), &v.full_json_type_id().node_id);

    // Serialize it back, then decode it with the real type loader.
    let to_encode = ExtensionObject::from(ExtensionBody::from(elem));
    cursor.seek(SeekFrom::Start(0)).unwrap();
    cursor.get_mut().clear();
    let mut writer = JsonStreamWriter::new(&mut cursor as &mut dyn Write);
    JsonEncodable::encode(&to_encode, &mut writer, &ctx.context()).unwrap();
    writer.finish_document().unwrap();

    ctx.loaders_mut().add_type_loader(MyTypeLoader);
    cursor.seek(SeekFrom::Start(0)).unwrap();
    let mut reader = JsonStreamReader::new(&mut cursor as &mut dyn Read);
    let decoded = <ExtensionObject as JsonDecodable>::decode(&mut reader, &ctx.context()).unwrap();
    let view = ExtensionBody::<CustomType>::try_from(decoded)
        .expect("decoded fixture must keep its concrete type");
    let elem: Decoded<Box<CustomType>> =
        Decoded::try_from(view).expect("fixture extraction must retain the actual Box");
    assert_eq!(**elem, v);
}
