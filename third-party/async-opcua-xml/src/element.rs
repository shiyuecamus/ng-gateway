//! Immutable XML element identity, ordered contents and original encoded source.

use std::{
    fmt,
    io::{self, Write},
    ops::Range,
    str::FromStr,
    sync::Arc,
};

use crate::source::Document;
use quick_xml::{events::Event, Reader, Writer};
use roxmltree::Node;

use crate::{encoding::writer::XmlWriteError, error::XmlError, name::XmlName};

/// Borrowed attribute identity and decoded value.
#[derive(Clone, Copy, Debug)]
pub struct XmlAttribute<'a> {
    /// Expanded attribute name; default namespaces never apply to attributes.
    pub name: XmlName<'a>,
    /// XML-normalized attribute value.
    pub value: &'a str,
}

/// Ordered text or child element; child views retain the same original source.
#[derive(Clone, Debug)]
pub enum XmlContent<'a> {
    /// Decoded XML text, including CDATA values.
    Text(&'a str),
    /// Child element at its actual position in the parent.
    Element(XmlElement),
}

#[derive(Debug)]
struct Name {
    namespace: Option<Box<str>>,
    local: Box<str>,
}

impl Name {
    /// Borrow this owned expanded name.
    fn borrow(&self) -> XmlName<'_> {
        XmlName {
            namespace: self.namespace.as_deref(),
            local: &self.local,
        }
    }
}

#[derive(Debug)]
struct Attribute {
    name: Name,
    value: Box<str>,
}

#[derive(Debug)]
struct Namespace {
    prefix: Option<Box<str>>,
    uri: Box<str>,
}

#[derive(Debug)]
enum Content {
    Text(Range<usize>),
    Element(usize),
}

#[derive(Debug)]
struct Element {
    name: Name,
    attributes: Vec<Attribute>,
    namespaces: Vec<Namespace>,
    content: Vec<Content>,
    scalar: Option<Range<usize>>,
    encoded: Range<usize>,
}

#[derive(Debug)]
struct ElementDocument {
    encoded: Box<str>,
    elements: Vec<Element>,
    text: String,
}

/// Immutable element view into one owned source and ordered metadata graph.
/// Cloning a view or retaining a child never deep-copies the XML document.
#[derive(Clone)]
pub struct XmlElement {
    document: Arc<ElementDocument>,
    index: usize,
}

impl fmt::Debug for XmlElement {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("XmlElement")
            .field("name", &self.name())
            .field("source_bytes", &self.source_fragment().len())
            .finish_non_exhaustive()
    }
}

impl FromStr for XmlElement {
    type Err = XmlError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let document = Document::try_from(input)?;
        Self::capture(document.root_element())
    }
}

impl<'a, 'input> TryFrom<Node<'a, 'input>> for XmlElement {
    type Error = XmlError;

    fn try_from(node: Node<'a, 'input>) -> Result<Self, Self::Error> {
        if !node.is_element() {
            return Err(XmlError::other(&node, "an XML element is required"));
        }
        Document::validate_element(node)?;
        Self::capture(node)
    }
}

impl ElementDocument {
    /// Capture one actual element and its ordered children into shared storage.
    fn capture(&mut self, node: Node<'_, '_>, origin: usize) -> Result<usize, XmlError> {
        let index = self.elements.len();
        let tag = node.tag_name();
        let attributes = node
            .attributes()
            .map(|attribute| Attribute {
                name: Name {
                    namespace: attribute
                        .namespace()
                        .filter(|uri| !uri.is_empty())
                        .map(Box::from),
                    local: attribute.name().into(),
                },
                value: attribute.value().into(),
            })
            .collect();
        let namespaces = node
            .namespaces()
            .map(|namespace| Namespace {
                prefix: namespace.name().map(Box::from),
                uri: namespace.uri().into(),
            })
            .collect();
        let range = node.range();
        self.elements.push(Element {
            name: Name {
                namespace: tag.namespace().filter(|uri| !uri.is_empty()).map(Box::from),
                local: tag.name().into(),
            },
            attributes,
            namespaces,
            content: Vec::new(),
            scalar: None,
            encoded: range.start - origin..range.end - origin,
        });
        let scalar = !node.children().any(|child| child.is_element());
        let scalar_start = self.text.len();
        let mut content = Vec::new();
        for child in node.children() {
            if child.is_element() {
                content.push(Content::Element(self.capture(child, origin)?));
            } else if let Some(text) = child.text().filter(|_| child.is_text()) {
                let start = self.text.len();
                self.text
                    .try_reserve_exact(text.len())
                    .map_err(|_| XmlError::other(&node, "cannot allocate XML text metadata"))?;
                self.text.push_str(text);
                content.push(Content::Text(start..self.text.len()));
            }
        }
        if scalar {
            self.elements[index].scalar = Some(scalar_start..self.text.len());
        }
        self.elements[index].content = content;
        Ok(index)
    }
}

impl XmlElement {
    /// Retain one lexically admitted source and its immutable metadata graph.
    fn capture(node: Node<'_, '_>) -> Result<Self, XmlError> {
        let range = node.range();
        let mut document = ElementDocument {
            encoded: node.document().input_text()[range.clone()].into(),
            elements: Vec::new(),
            text: String::new(),
        };
        let count = node.descendants().filter(Node::is_element).count();
        document
            .elements
            .try_reserve_exact(count)
            .map_err(|_| XmlError::other(&node, "cannot allocate XML element metadata"))?;
        let index = document.capture(node, range.start)?;
        Ok(Self {
            document: Arc::new(document),
            index,
        })
    }

    /// Borrow the exact namespace URI and local name.
    pub fn name(&self) -> XmlName<'_> {
        self.document.elements[self.index].name.borrow()
    }

    /// Borrow expanded attributes without collapsing equal local names.
    pub fn attributes(&self) -> impl Iterator<Item = XmlAttribute<'_>> {
        self.document.elements[self.index]
            .attributes
            .iter()
            .map(|attribute| XmlAttribute {
                name: attribute.name.borrow(),
                value: &attribute.value,
            })
    }

    /// Iterate element and text contents in their original order.
    pub fn content(&self) -> impl Iterator<Item = XmlContent<'_>> {
        self.document.elements[self.index]
            .content
            .iter()
            .map(|content| match content {
                Content::Text(range) => XmlContent::Text(&self.document.text[range.clone()]),
                Content::Element(index) => XmlContent::Element(Self {
                    document: Arc::clone(&self.document),
                    index: *index,
                }),
            })
    }

    /// Iterate child elements in source order, retaining the original shared owner.
    pub fn children(&self) -> impl Iterator<Item = Self> + '_ {
        self.document.elements[self.index]
            .content
            .iter()
            .filter_map(|content| match content {
                Content::Element(index) => Some(Self {
                    document: Arc::clone(&self.document),
                    index: *index,
                }),
                Content::Text(_) => None,
            })
    }

    /// Select children by complete expanded identity rather than by local name alone.
    pub fn children_named<'a>(&'a self, name: XmlName<'a>) -> impl Iterator<Item = Self> + 'a {
        self.children().filter(move |child| child.name() == name)
    }

    /// Select a scalar field by expanded identity and reject duplicate occurrences.
    pub fn child_named(&self, name: XmlName<'_>) -> Result<Option<Self>, XmlError> {
        let mut matches = self.children_named(name);
        let first = matches.next();
        if matches.next().is_some() {
            return Err(XmlError {
                span: self.document.elements[self.index].encoded.clone(),
                error: crate::error::XmlErrorInner::Other("duplicate scalar XML field".into()),
            });
        }
        Ok(first)
    }

    /// Borrow a scalar XML value; nested elements cannot silently disappear.
    pub fn scalar_text(&self) -> Result<&str, XmlError> {
        self.document.elements[self.index]
            .scalar
            .as_ref()
            .map(|range| &self.document.text[range.clone()])
            .ok_or_else(|| XmlError {
                span: self.document.elements[self.index].encoded.clone(),
                error: crate::error::XmlErrorInner::Other(
                    "element children are not valid scalar content".into(),
                ),
            })
    }

    /// Borrow the original encoded subtree exactly; inherited namespace context stays in this owner.
    pub fn source_fragment(&self) -> &str {
        &self.document.encoded[self.document.elements[self.index].encoded.clone()]
    }

    /// Serialize the original ordered XML with all inherited namespace bindings made explicit.
    pub fn write_xml(&self, output: impl Write) -> Result<(), XmlWriteError> {
        let mut reader = Reader::from_str(self.source_fragment());
        let mut writer = Writer::new(output);
        let first = reader.read_event()?;
        let (start, empty) = match first {
            Event::Start(start) => (start, false),
            Event::Empty(start) => (start, true),
            _ => {
                return Err(XmlWriteError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "missing original XML element",
                )))
            }
        };
        let mut start = start.into_owned();
        let element = &self.document.elements[self.index];
        let mut default_present = false;
        for namespace in &element.namespaces {
            if namespace.prefix.as_deref() == Some("xml") {
                continue;
            }
            let name = namespace
                .prefix
                .as_ref()
                .map(|prefix| format!("xmlns:{prefix}"))
                .unwrap_or_else(|| "xmlns".into());
            default_present |= namespace.prefix.is_none();
            let mut present = false;
            for attribute in start.attributes().with_checks(false) {
                let attribute = attribute.map_err(quick_xml::Error::from)?;
                present |= attribute.key.as_ref() == name;
            }
            if !present {
                start.push_attribute((name.as_str(), namespace.uri.as_ref()));
            }
        }
        if !default_present {
            let mut declared = false;
            for attribute in start.attributes().with_checks(false) {
                declared |= attribute.map_err(quick_xml::Error::from)?.key.as_ref() == "xmlns";
            }
            if !declared {
                start.push_attribute(("xmlns", ""));
            }
        }
        writer.write_event(if empty {
            Event::Empty(start)
        } else {
            Event::Start(start)
        })?;
        loop {
            let event = reader.read_event()?;
            if matches!(event, Event::Eof) {
                return Ok(());
            }
            writer.write_event(event)?;
        }
    }
}

/// Translate standard formatting writes into the native XML writer's UTF-8 sink.
struct FormattingSink<'a, 'b>(&'a mut fmt::Formatter<'b>);

impl Write for FormattingSink<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let text = std::str::from_utf8(bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        self.0
            .write_str(text)
            .map_err(|_| io::Error::other("XML formatter refused output"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl fmt::Display for XmlElement {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_xml(FormattingSink(out)).map_err(|_| fmt::Error)
    }
}
