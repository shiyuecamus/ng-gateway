//! Bounded structural work admission before the native recursive XML tree loader.
use crate::{
    error::{CodeGenError, CodeGenErrorKind},
    input::{
        context::{GenerationContext, InputLimits},
        source::SourceFormat,
    },
};
use opcua_xml::{name::LexicalQName, XmlLoad};
use {quick_xml::events::Event, quick_xml::Reader};

/// One bounded native tree; no default or second Document parse is used.
pub(crate) fn document<'a>(
    text: &'a str,
    context: &GenerationContext,
    limits: InputLimits,
    format: SourceFormat,
) -> Result<roxmltree::Document<'a>, CodeGenError> {
    context.check()?;
    let (mut starts, mut equals) = (0usize, 0usize);
    for chunk in text.as_bytes().chunks(64 * 1024) {
        context.check()?;
        for byte in chunk {
            starts += usize::from(*byte == b'<');
            equals += usize::from(*byte == b'=');
        }
        if starts > limits.xml_markers || equals > limits.xml_markers {
            return Err(CodeGenError::new(CodeGenErrorKind::InputLimit(
                "XML initial reservation markers",
            )));
        }
    }
    let mut reader = Reader::from_str(text);
    reader.config_mut().check_comments = true;
    reader.config_mut().check_end_names = true;
    let (mut depth, mut nodes) = (0usize, 1usize);
    loop {
        context.check()?;
        let event = reader.read_event().map_err(|e| {
            CodeGenError::new(CodeGenErrorKind::XmlAdmission(std::sync::Arc::new(e)))
        })?;
        match &event {
            Event::Start(start) | Event::Empty(start) => {
                LexicalQName::try_from(start.name().as_ref()).map_err(|_| {
                    CodeGenError::new(CodeGenErrorKind::InputContract("invalid XML element QName"))
                })?;
                let next = depth
                    .checked_add(1)
                    .ok_or_else(|| CodeGenError::new(CodeGenErrorKind::InputLimit("XML depth")))?;
                if next > limits.xml_depth || start.name().as_ref().len() > limits.xml_name_bytes {
                    return Err(CodeGenError::new(CodeGenErrorKind::InputLimit(
                        "XML depth or qualified name",
                    )));
                }
                // The native tree validates duplicate attributes. Avoid an extra duplicate-index Vec here.
                let mut attributes = start.attributes();
                attributes.with_checks(false);
                for (index, attribute) in attributes.enumerate() {
                    context.check()?;
                    if index >= limits.xml_attributes {
                        return Err(CodeGenError::new(CodeGenErrorKind::InputLimit(
                            "XML attributes",
                        )));
                    }
                    let attribute = attribute.map_err(|e| {
                        CodeGenError::other(format!("invalid XML attribute syntax: {e}"))
                    })?;
                    LexicalQName::try_from(attribute.key.as_ref()).map_err(|_| {
                        CodeGenError::new(CodeGenErrorKind::InputContract(
                            "invalid XML attribute QName",
                        ))
                    })?;
                }
                if matches!(event, Event::Start(_)) {
                    depth = next;
                }
                nodes += 1;
            }
            Event::End(_) => {
                depth = depth.checked_sub(1).ok_or_else(|| {
                    CodeGenError::new(CodeGenErrorKind::InputContract("unmatched XML end"))
                })?;
            }
            Event::DocType(_) => {
                return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                    "XML DTD is forbidden",
                )))
            }
            Event::Text(_)
            | Event::CData(_)
            | Event::Comment(_)
            | Event::PI(_)
            | Event::GeneralRef(_) => nodes += 1,
            Event::Eof => break,
            Event::Decl(_) => {}
        }
        if nodes > limits.xml_nodes as usize {
            return Err(CodeGenError::new(CodeGenErrorKind::InputLimit("XML nodes")));
        }
    }
    if depth != 0 {
        return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
            "unclosed XML elements",
        )));
    }
    context.check()?;
    let document = roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: limits.xml_nodes,
            entity_resolver: None,
        },
    )
    .map_err(|e| CodeGenError::new(CodeGenErrorKind::XmlTree(std::sync::Arc::new(e))))?;
    let (name, namespace) = match format {
        SourceFormat::NodeSet => (
            "UANodeSet",
            "http://opcfoundation.org/UA/2011/03/UANodeSet.xsd",
        ),
        SourceFormat::BinarySchema => ("TypeDictionary", "http://opcfoundation.org/BinarySchema/"),
        SourceFormat::XmlSchema => ("schema", "http://www.w3.org/2001/XMLSchema"),
        SourceFormat::NodeIds => {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "CSV is not an XML source",
            )))
        }
    };
    let root = document.root_element();
    if root.tag_name().name() != name || root.tag_name().namespace() != Some(namespace) {
        return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
            "declared XML source root name or namespace mismatch",
        )));
    }
    context.check()?;
    Ok(document)
}

/// Load an owned native value from the already bounded tree and original borrowed bytes.
pub(crate) fn load<'a, T: XmlLoad<'a>>(
    document: &roxmltree::Document<'a>,
    context: &GenerationContext,
) -> Result<T, CodeGenError> {
    context.check()?;
    let value = T::load(&document.root_element())?;
    context.check()?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actual_codegen_admission_checks_original_qnames_before_native_tree_load(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let context = crate::test_support::context()?;
        for source in [
            "<:UANodeSet xmlns='http://opcfoundation.org/UA/2011/03/UANodeSet.xsd'/>",
            "<UANodeSet xmlns='http://opcfoundation.org/UA/2011/03/UANodeSet.xsd' :a='x'/>",
            "<UANodeSet xmlns='http://opcfoundation.org/UA/2011/03/UANodeSet.xsd'></:UANodeSet>",
            "<p:UANodeSet xmlns:p='http://opcfoundation.org/UA/2011/03/UANodeSet.xsd' xmlns:q='http://opcfoundation.org/UA/2011/03/UANodeSet.xsd'></q:UANodeSet>",
        ] {
            assert!(document(source, &context, InputLimits::default(), SourceFormat::NodeSet).is_err(), "{source}");
            document("<UANodeSet xmlns='http://opcfoundation.org/UA/2011/03/UANodeSet.xsd'/>", &context, InputLimits::default(), SourceFormat::NodeSet)?;
        }
        Ok(())
    }
}
