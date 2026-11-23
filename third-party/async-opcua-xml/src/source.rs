//! Canonical lexical admission for immutable XML and typed document loaders.
use crate::{error::XmlError, name::LexicalQName};
use quick_xml::{events::Event, Reader};
use roxmltree::Node;
use std::ops::Deref;

/// A DOM whose original lexical QNames and tag boundaries have been checked.
pub(crate) struct Document<'input>(roxmltree::Document<'input>);

impl<'input> TryFrom<&'input str> for Document<'input> {
    type Error = XmlError;
    fn try_from(input: &'input str) -> Result<Self, Self::Error> {
        let document = roxmltree::Document::parse(input).map_err(|error| XmlError {
            span: 0..input.len(),
            error: crate::error::XmlErrorInner::Xml(error),
        })?;
        Self::validate_element(document.root_element())?;
        Ok(Self(document))
    }
}

impl<'input> Deref for Document<'input> {
    type Target = roxmltree::Document<'input>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Document<'_> {
    pub(crate) fn validate_element(node: Node<'_, '_>) -> Result<(), XmlError> {
        let encoded = &node.document().input_text()[node.range()];
        let node = &node;
        let mut reader = Reader::from_str(encoded);
        reader.config_mut().check_end_names = true;
        reader.config_mut().check_comments = true;
        let mut depth = 0usize;
        let mut started = false;
        let mut complete = false;
        loop {
            let event = reader.read_event().map_err(|error| XmlError {
                span: node.range(),
                error: crate::error::XmlErrorInner::Other(format!(
                    "invalid original XML syntax: {error}"
                )),
            })?;
            match event {
                Event::Start(ref start) | Event::Empty(ref start) => {
                    if complete {
                        return Err(XmlError::other(node, "multiple original XML elements"));
                    }
                    LexicalQName::try_from(start.name().as_ref())
                        .map_err(|_| XmlError::other(node, "invalid original element QName"))?;
                    let mut attributes = start.attributes();
                    attributes.with_checks(false);
                    for attribute in attributes {
                        let attribute = attribute
                            .map_err(|_| XmlError::other(node, "invalid original XML attribute"))?;
                        LexicalQName::try_from(attribute.key.as_ref()).map_err(|_| {
                            XmlError::other(node, "invalid original attribute QName")
                        })?;
                    }
                    started = true;
                    if matches!(event, Event::Start(_)) {
                        depth = depth
                            .checked_add(1)
                            .ok_or_else(|| XmlError::other(node, "original XML depth overflow"))?;
                    } else if depth == 0 {
                        complete = true;
                    }
                }
                Event::End(end) => {
                    LexicalQName::try_from(end.name().as_ref())
                        .map_err(|_| XmlError::other(node, "invalid original end QName"))?;
                    depth = depth
                        .checked_sub(1)
                        .ok_or_else(|| XmlError::other(node, "unmatched original XML end"))?;
                    complete = depth == 0;
                }
                Event::Eof if started && complete && depth == 0 => return Ok(()),
                Event::Eof => return Err(XmlError::other(node, "incomplete original XML element")),
                Event::Decl(_) | Event::DocType(_) => {
                    return Err(XmlError::other(
                        node,
                        "declaration outside original XML element",
                    ));
                }
                _ if !started || complete => {
                    return Err(XmlError::other(node, "data outside original XML element"));
                }
                _ => {}
            }
        }
    }
}
