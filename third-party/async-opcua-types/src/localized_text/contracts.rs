//! LocalizedText omission semantics are distinct from the general UAString representation.
#[cfg(feature = "json")]
use crate::json::{JsonDecodable, JsonEncodable, JsonStreamReader, JsonStreamWriter, JsonWriter};
use crate::{
    localized_text::LocalizedText, BinaryDecodable, BinaryEncodable, ContextOwned, StatusCode,
    UAString,
};
#[cfg(any(feature = "json", feature = "xml"))]
use std::io::{Read, Write};
use std::{error::Error, io::Cursor};
#[cfg(feature = "xml")]
use {crate::xml::encoding::XmlDecodable, crate::xml::encoding::XmlEncodable};

#[test]
fn localized_text_contract_null_empty_equality_follows_its_wire_fields(
) -> Result<(), Box<dyn Error>> {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = context.context();
    let null = LocalizedText::null();
    let empty = LocalizedText::new("", "");
    assert_eq!(null, empty);
    assert_ne!(
        UAString::null(),
        UAString::from(""),
        "general strings retain their own semantic distinction"
    );
    for value in [
        null,
        empty,
        LocalizedText::new("", "Event description"),
        LocalizedText::new("en", ""),
    ] {
        let mut wire = Vec::new();
        BinaryEncodable::encode(&value, &mut wire, &ctx)?;
        let decoded = <LocalizedText as BinaryDecodable>::decode(&mut Cursor::new(&wire), &ctx)?;
        assert_eq!(value, decoded);
        assert_eq!(value.byte_len(&ctx), wire.len());
    }
    assert_ne!(
        LocalizedText::new("en", "Text"),
        LocalizedText::new("de", "Text")
    );
    assert_ne!(
        LocalizedText::new("en", "Text"),
        LocalizedText::new("en", "Other")
    );
    Ok(())
}

#[test]
fn localized_text_contract_unassigned_mask_rejects_before_field_bytes() -> Result<(), Box<dyn Error>>
{
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = context.context();
    for mask in [4_u8, 128, 255] {
        let mut stream = Cursor::new([mask, 255, 255, 255, 255]);
        assert!(
            matches!(<LocalizedText as BinaryDecodable>::decode(&mut stream,&ctx),Err(error)if error.status()==StatusCode::BadDecodingError)
        );
        assert_eq!(stream.position(), 1);
    }
    Ok(())
}

#[cfg(feature = "json")]
#[test]
fn localized_text_contract_json_omits_empty_fields_and_rejects_duplicates(
) -> Result<(), Box<dyn Error>> {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = context.context();
    let mut bytes = Vec::new();
    let mut writer = JsonStreamWriter::new(&mut bytes as &mut dyn Write);
    JsonEncodable::encode(&LocalizedText::new("", ""), &mut writer, &ctx)?;
    writer.finish_document()?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes)?,
        serde_json::json!({})
    );
    for input in [
        r#"{"Locale":"en","Locale":"de"}"#,
        r#"{"Text":"first","Text":"second"}"#,
    ] {
        let mut input = input.as_bytes();
        let mut reader = JsonStreamReader::new(&mut input as &mut dyn Read);
        assert!(
            matches!(<LocalizedText as JsonDecodable>::decode(&mut reader,&ctx),Err(error)if error.status()==StatusCode::BadDecodingError)
        );
    }
    Ok(())
}

#[cfg(feature = "xml")]
#[test]
fn localized_text_contract_xml_omits_empty_fields_and_rejects_duplicates(
) -> Result<(), Box<dyn Error>> {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = context.context();
    let mut bytes = Vec::new();
    let mut writer =
        opcua_xml::encoding::writer::XmlStreamWriter::new(&mut bytes as &mut dyn Write);
    XmlEncodable::encode(&LocalizedText::new("", ""), &mut writer, &ctx)?;
    assert!(bytes.is_empty());
    for input in [
        "<Locale>en</Locale><Locale>de</Locale>",
        "<Text>first</Text><Text>second</Text>",
    ] {
        let mut input = input.as_bytes();
        let mut reader =
            opcua_xml::encoding::reader::XmlStreamReader::new(&mut input as &mut dyn Read);
        assert!(
            matches!(<LocalizedText as XmlDecodable>::decode(&mut reader,&ctx),Err(error)if error.status()==StatusCode::BadDecodingError)
        );
    }
    Ok(())
}
