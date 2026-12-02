//! A transient arena populated by streaming tokens, with namespace-safe lookup.

use quick_xml::{
    escape::resolve_xml_entity,
    events::{attributes::Attribute as XmlAttribute, BytesStart, Event},
    name::{Namespace, NamespaceResolver, PrefixDeclaration, QName, ResolveResult},
    Reader, XmlVersion,
};
use std::{collections::BinaryHeap, mem::size_of, str};

/// The semantic owner supplies exact root/namespace and schema string facets.
pub(crate) struct Dialect<'a> {
    /// Required element namespace, independent of prefix spelling.
    pub namespace: &'a str,
    /// Required document element local name.
    pub root: &'a str,
    /// Elements whose simple content derives from normalizedString.
    pub normalized_strings: &'a [&'a str],
}

/// Parser-only limits are independent of any SCL or NSD semantic model.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    /// Complete original UTF-8 input bytes.
    pub max_input_bytes: usize,
    /// Cumulative XML events including whitespace and comments.
    pub max_events: usize,
    /// Complete token/namespace work can also share one semantic operation's allowance.
    pub max_work: usize,
    /// Retained arena elements, including foreign extensions.
    pub max_xml_nodes: usize,
    /// Namespace/element stack depth.
    pub max_xml_depth: usize,
    /// Maximum raw token bytes.
    pub max_token_bytes: usize,
    /// Count of declared attributes/bindings on one element.
    pub max_attributes_per_node: usize,
    /// Cumulative decoded content and inherited namespace comparison bytes.
    pub max_decoded_bytes: usize,
    /// Cumulative namespace-resolution work across every element and attribute.
    pub max_namespace_work: usize,
    /// Cumulative arena, stack, normalized payload and namespace scratch construction.
    pub max_allocation_bytes: usize,
}

impl Limits {
    /// Reject an unsupported namespace stack bound before reading a token.
    fn validate(self) -> Result<(), Error> {
        if self.max_xml_depth == 0 || self.max_xml_depth > 512 {
            return Err(Error::InvalidLimits("XML depth must be in 1..=512"));
        }
        Ok(())
    }
}

/// Raw syntax/resource errors are adapted by the actual semantic document owner.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    /// Invalid parser resource policy.
    #[error("invalid XML limits: {0}")]
    InvalidLimits(&'static str),
    /// A cumulative parser admission was exhausted.
    #[error("XML {resource} exceeds limit {limit}")]
    LimitExceeded {
        resource: &'static str,
        limit: usize,
    },
    /// An admitted allocation could not be completed.
    #[error("XML allocation failed")]
    AllocationFailed,
    /// The original source operation withdrew its CPU authority.
    #[error("XML caller authority expired")]
    Cancelled,
    /// The complete document failed XML 1.0 syntax/namespace validation.
    #[error("invalid XML at byte {offset}: {reason}")]
    Xml { offset: usize, reason: &'static str },
    /// A root or attribute violates the requested XML dialect.
    #[error("invalid XML dialect at byte {offset}: {reason}")]
    Invalid { offset: usize, reason: &'static str },
    /// Required extension, DTD or encoding semantics are not implemented.
    #[error("unsupported XML {feature} at byte {offset}")]
    Unsupported {
        offset: usize,
        feature: &'static str,
    },
    /// A single-cardinality element was repeated.
    #[error("duplicate XML {kind} {name} at byte {offset}")]
    Duplicate {
        offset: usize,
        kind: &'static str,
        name: Box<str>,
    },
}

/// Bound geometric collection growth before allocation, including actual reported capacity.
fn reserve<T>(
    values: &mut Vec<T>,
    count: usize,
    used: &mut usize,
    limit: usize,
) -> Result<(), Error> {
    let required = values
        .len()
        .checked_add(count)
        .ok_or(Error::LimitExceeded {
            resource: "collection capacity",
            limit,
        })?;
    if required <= values.capacity() {
        return Ok(());
    }
    let capacity = required.max(values.capacity().saturating_mul(2)).max(4);
    add(
        used,
        capacity
            .checked_mul(size_of::<T>())
            .ok_or(Error::LimitExceeded {
                resource: "collection bytes",
                limit,
            })?,
        limit,
        "collection bytes",
    )?;
    values
        .try_reserve_exact(capacity - values.len())
        .map_err(|_| Error::AllocationFailed)?;
    if values.capacity() > capacity {
        add(
            used,
            (values.capacity() - capacity)
                .checked_mul(size_of::<T>())
                .ok_or(Error::LimitExceeded {
                    resource: "collection bytes",
                    limit,
                })?,
            limit,
            "collection bytes",
        )?;
    }
    Ok(())
}

/// Resource denial precedes acceptance of a complete parser result.
fn check(value: usize, limit: usize, resource: &'static str) -> Result<(), Error> {
    if value > limit {
        Err(Error::LimitExceeded { resource, limit })
    } else {
        Ok(())
    }
}

/// Checked cumulative work accounting never wraps or forgets prior effort.
fn add(used: &mut usize, amount: usize, limit: usize, resource: &'static str) -> Result<(), Error> {
    *used = used
        .checked_add(amount)
        .filter(|value| *value <= limit)
        .ok_or(Error::LimitExceeded { resource, limit })?;
    Ok(())
}

const XML_NAMESPACE: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS_NAMESPACE: &str = "http://www.w3.org/2000/xmlns/";

pub(crate) struct Attribute {
    /// Original unqualified attribute name after XML normalization.
    pub name: Box<str>,
    /// Complete decoded value, never a schema or application default.
    pub value: Box<str>,
}

pub(crate) struct Node<'a> {
    pub offset: usize,
    pub name: Option<&'a str>,
    pub attributes: Vec<Attribute>,
    pub text: String,
    pub first_child: Option<usize>,
    last_child: Option<usize>,
    pub next_sibling: Option<usize>,
}

impl Node<'_> {
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|attribute| attribute.name.as_ref() == name)
            .map(|attribute| attribute.value.as_ref())
    }

    /// Borrow decoded character content without copying it.
    pub fn text(&self) -> &str {
        &self.text
    }
}

pub(crate) struct Document<'a> {
    nodes: Vec<Node<'a>>,
    /// Complete admitted allocation effort, including transient parsing storage.
    charged_bytes: usize,
    /// Total admitted token and namespace work, retained across semantic compilation.
    charged_work: usize,
}

pub(crate) struct Children<'d, 'a> {
    document: &'d Document<'a>,
    next: Option<usize>,
}

impl<'d, 'a> Iterator for Children<'d, 'a> {
    type Item = &'d Node<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        let node = self.document.nodes.get(self.next?)?;
        self.next = node.next_sibling;
        Some(node)
    }
}

impl<'a> Document<'a> {
    /// Semantic construction shares this same complete XML allocation envelope.
    pub fn charged_bytes(&self) -> usize {
        self.charged_bytes
    }
    /// Subsequent semantic validation shares all work already spent on this original XML.
    pub fn charged_work(&self) -> usize {
        self.charged_work
    }
    /// Move admitted token storage into a semantic owner without copying attribute trees.
    pub fn into_nodes(self) -> Vec<Node<'a>> {
        self.nodes
    }
    pub fn root(&self) -> &Node<'a> {
        &self.nodes[0]
    }

    pub fn children<'d>(&'d self, node: &Node<'a>) -> Children<'d, 'a> {
        Children {
            document: self,
            next: node.first_child,
        }
    }

    pub fn named<'d>(
        &'d self,
        node: &Node<'a>,
        name: &'static str,
    ) -> impl Iterator<Item = &'d Node<'a>> {
        self.children(node)
            .filter(move |child| child.name == Some(name))
    }

    pub fn one<'d>(
        &'d self,
        node: &Node<'a>,
        name: &'static str,
    ) -> Result<Option<&'d Node<'a>>, Error> {
        let mut children = self.named(node, name);
        let first = children.next();
        if let Some(second) = children.next() {
            return Err(Error::Duplicate {
                offset: second.offset,
                kind: "element",
                name: name.into(),
            });
        }
        Ok(first)
    }

    pub fn parse(
        input: &'a [u8],
        dialect: Dialect<'_>,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Self, Error> {
        limits.validate()?;
        checkpoint()?;
        check(input.len(), limits.max_input_bytes, "input bytes")?;
        let source = str::from_utf8(input).map_err(|error| Error::Xml {
            offset: error.valid_up_to(),
            reason: "asset is not UTF-8",
        })?;
        let mut next_check = 0;
        for (offset, character) in source.char_indices() {
            if offset >= next_check {
                checkpoint()?;
                next_check = offset.saturating_add(4096);
            }
            if !xml_character(character) {
                return Err(Error::Xml {
                    offset,
                    reason: "forbidden XML 1.0 character",
                });
            }
        }
        // A slice reader discards its BOM without including it in buffer_position.
        // Strip exactly one here and explicitly retain original-asset offsets.
        let token_source = source.strip_prefix('\u{feff}').unwrap_or(source);
        let source_offset = source.len() - token_source.len();
        let mut reader = Reader::from_str(token_source);
        reader.config_mut().enable_all_checks(true);
        let mut document = Self {
            nodes: Vec::new(),
            charged_bytes: size_of::<Self>(),
            charged_work: 0,
        };
        // quick-xml 0.42.0 retains its own open-name/index stacks even if end
        // checking is disabled. Admit their complete geometric construction
        // before read_event, plus the resolver's two built-in namespace tables.
        add(
            &mut document.charged_bytes,
            input
                .len()
                .saturating_mul(4)
                .saturating_add(limits.max_xml_depth.saturating_mul(4 * size_of::<usize>()))
                .saturating_add(size_of::<Reader<&[u8]>>() + size_of::<NamespaceResolver>() + 1024),
            limits.max_allocation_bytes,
            "tokenizer construction bytes",
        )?;
        let mut namespaces = NamespaceResolver::default();
        // The actual policy bounds live bindings independently of upstream defaults.
        namespaces.set_max_namespace_bindings(
            input.len().min(
                limits
                    .max_xml_depth
                    .saturating_mul(limits.max_attributes_per_node),
            ),
        );
        let mut stack: Vec<usize> = Vec::new();
        let mut scope_bindings: Vec<usize> = Vec::new();
        let mut active_bindings = 2_usize;
        let mut namespace_work = 0;
        let mut events = 0;
        let mut decoded_bytes = 0;
        let mut declaration = false;
        let mut root_closed = false;
        loop {
            checkpoint()?;
            let position = reader.buffer_position() as usize;
            let offset = position + source_offset;
            let event = reader.read_event().map_err(|_| Error::Xml {
                offset: reader.error_position() as usize + source_offset,
                reason: "malformed XML token or element boundary",
            })?;
            add(&mut events, 1, limits.max_events, "events")?;
            document.charged_work = events.saturating_add(namespace_work);
            check(document.charged_work, limits.max_work, "complete XML work")?;
            check(
                reader.buffer_position() as usize - position,
                limits.max_token_bytes,
                "token bytes",
            )?;
            let namespace_limit = limits
                .max_namespace_work
                .min(limits.max_work.saturating_sub(events));
            let empty = matches!(&event, Event::Empty(_));
            match event {
                Event::Start(start) | Event::Empty(start) => {
                    if root_closed {
                        return Err(Error::Xml {
                            offset,
                            reason: "multiple document elements",
                        });
                    }
                    check(stack.len() + 1, limits.max_xml_depth, "XML depth")?;
                    check(document.nodes.len() + 1, limits.max_xml_nodes, "XML nodes")?;
                    namespaces.set_level((stack.len() + 1) as u16);
                    let name_length = start.name().as_ref().len();
                    // Slice-reader tokens retain the original bytes. Recover their
                    // verified span so names can borrow the asset beyond this event.
                    let end = (reader.buffer_position() as usize + source_offset)
                        .checked_sub(if empty { 2 } else { 1 })
                        .ok_or(Error::Xml {
                            offset,
                            reason: "invalid element span",
                        })?;
                    let begin = end.checked_sub(start.len()).ok_or(Error::Xml {
                        offset,
                        reason: "invalid element span",
                    })?;
                    let content = source
                        .get(begin..end)
                        .filter(|content| *content == start.as_ref())
                        .ok_or(Error::Xml {
                            offset,
                            reason: "element span differs from its token",
                        })?;
                    let raw_name = content.get(..name_length).ok_or(Error::Xml {
                        offset,
                        reason: "invalid name span",
                    })?;
                    qname(raw_name, offset)?;
                    if raw_name.starts_with("xmlns:") {
                        return Err(Error::Xml {
                            offset,
                            reason: "xmlns cannot prefix an element",
                        });
                    }
                    let start = BytesStart::from_content(content, name_length);
                    let mut attributes = Vec::new();
                    let mut raw_names = Vec::new();
                    let mut raw_comparison_bytes = 0;
                    let mut previous_end = name_length;
                    let mut introduced_bindings = 0;
                    // Decode bindings before resolving names; character references in
                    // xmlns values must compare by their normalized namespace value.
                    for (count, attribute) in start.attributes().with_checks(false).enumerate() {
                        checkpoint()?;
                        check(
                            count + 1,
                            limits.max_attributes_per_node,
                            "attributes per node",
                        )?;
                        let attribute = attribute.map_err(|_| Error::Xml {
                            offset,
                            reason: "malformed or duplicate attribute",
                        })?;
                        previous_end = attribute_end(content, &attribute, previous_end, offset)?;
                        let key = attribute.key.into_inner();
                        qname(key, offset)?;
                        reserve(
                            &mut raw_names,
                            1,
                            &mut document.charged_bytes,
                            limits.max_allocation_bytes,
                        )?;
                        raw_names.push(key);
                        raw_comparison_bytes = raw_comparison_bytes.max(key.len());
                        if attribute.value.contains('<') {
                            return Err(Error::Xml {
                                offset,
                                reason: "literal '<' in attribute",
                            });
                        }
                        // The normalizer's output and an owned error can coexist.
                        // XML-only, one-level references never expand past raw bytes.
                        add(
                            &mut document.charged_bytes,
                            attribute.value.len().saturating_mul(2),
                            limits.max_allocation_bytes,
                            "attribute normalization bytes",
                        )?;
                        let value = attribute
                            .normalized_value_with(XmlVersion::Explicit1_0, 1, resolve_xml_entity)
                            .map_err(|_| Error::Xml {
                                offset,
                                reason: "invalid or undeclared attribute entity",
                            })?;
                        if value.chars().any(|character| !xml_character(character)) {
                            return Err(Error::Xml {
                                offset,
                                reason: "forbidden attribute character reference",
                            });
                        }
                        add(
                            &mut decoded_bytes,
                            key.len() + value.len(),
                            limits.max_decoded_bytes,
                            "decoded bytes",
                        )?;
                        add(
                            &mut document.charged_bytes,
                            key.len() + value.len(),
                            limits.max_allocation_bytes,
                            "allocation bytes",
                        )?;
                        if let Some(prefix) = attribute.key.as_namespace_binding() {
                            validate_binding(prefix, &value, offset)?;
                            // Resolver-owned byte/table growth is geometric. Retain a
                            // conservative old/new construction allowance per binding.
                            add(
                                &mut document.charged_bytes,
                                (key.len() + value.len()) * 4 + 128,
                                limits.max_allocation_bytes,
                                "namespace resolver bytes",
                            )?;
                            namespaces
                                .add(prefix, Namespace(&value))
                                .map_err(|_| Error::Xml {
                                    offset,
                                    reason: "invalid namespace binding",
                                })?;
                            introduced_bindings += 1;
                            active_bindings += 1;
                        }
                        reserve(
                            &mut attributes,
                            1,
                            &mut document.charged_bytes,
                            limits.max_allocation_bytes,
                        )?;
                        attributes.push((
                            key.to_owned().into_boxed_str(),
                            value.into_owned().into_boxed_str(),
                        ));
                    }
                    check_unique_names(
                        raw_names,
                        raw_comparison_bytes,
                        &mut namespace_work,
                        namespace_limit,
                        offset,
                        "duplicate raw attribute name",
                    )?;
                    add(
                        &mut namespace_work,
                        active_bindings,
                        namespace_limit,
                        "namespace work",
                    )?;
                    let (namespace, _) = namespaces.resolve_element(QName(raw_name));
                    let name = match namespace {
                        ResolveResult::Bound(namespace)
                            if namespace.as_ref() == dialect.namespace =>
                        {
                            Some(
                                raw_name
                                    .split_once(':')
                                    .map_or(raw_name, |(_, local)| local),
                            )
                        }
                        ResolveResult::Unknown(_) => {
                            return Err(Error::Xml {
                                offset,
                                reason: "undeclared element prefix",
                            });
                        }
                        _ => None,
                    };
                    let mut retained = Vec::new();
                    let mut expanded = Vec::new();
                    let mut expanded_comparison_bytes = 0;
                    for (key, value) in &attributes {
                        checkpoint()?;
                        if QName(key).as_namespace_binding().is_some() {
                            continue;
                        }
                        let name = QName(key);
                        let (local, prefix) = name.decompose();
                        // Default namespaces never apply to unprefixed attributes.
                        // Their expanded uniqueness follows from raw QName uniqueness.
                        if prefix.is_some() {
                            add(
                                &mut namespace_work,
                                active_bindings,
                                namespace_limit,
                                "namespace work",
                            )?;
                            let (namespace, _) = namespaces.resolve_attribute(name);
                            let uri = match namespace {
                                ResolveResult::Bound(namespace) => namespace.into_inner(),
                                ResolveResult::Unbound | ResolveResult::Unknown(_) => {
                                    return Err(Error::Xml {
                                        offset,
                                        reason: "undeclared attribute prefix",
                                    });
                                }
                            };
                            // Inherited URI reuse is admitted before comparison.
                            add(
                                &mut decoded_bytes,
                                uri.len(),
                                limits.max_decoded_bytes,
                                "decoded bytes",
                            )?;
                            expanded_comparison_bytes = expanded_comparison_bytes
                                .max(uri.len().saturating_add(local.as_ref().len()));
                            reserve(
                                &mut expanded,
                                1,
                                &mut document.charged_bytes,
                                limits.max_allocation_bytes,
                            )?;
                            expanded.push((uri, local.into_inner()));
                            document.charged_work = events.saturating_add(namespace_work);
                            check(document.charged_work, limits.max_work, "complete XML work")?;
                        }
                        if local.as_ref() == "mustUnderstand"
                            && matches!(value.as_ref(), "true" | "1")
                        {
                            return Err(Error::Unsupported {
                                offset,
                                feature: "required extension semantics",
                            });
                        }
                    }
                    check_unique_names(
                        expanded,
                        expanded_comparison_bytes,
                        &mut namespace_work,
                        namespace_limit,
                        offset,
                        "duplicate expanded attribute name",
                    )?;
                    checkpoint()?;
                    document.charged_work = events.saturating_add(namespace_work);
                    // Every expanded name has been checked while its attributes and
                    // resolver are borrowed. Move only unqualified semantic facts.
                    for (key, value) in attributes {
                        if !key.contains(':') && key.as_ref() != "xmlns" {
                            reserve(
                                &mut retained,
                                1,
                                &mut document.charged_bytes,
                                limits.max_allocation_bytes,
                            )?;
                            retained.push(Attribute { name: key, value });
                        }
                    }
                    let id = document.nodes.len();
                    reserve(
                        &mut document.nodes,
                        1,
                        &mut document.charged_bytes,
                        limits.max_allocation_bytes,
                    )?;
                    document.nodes.push(Node {
                        offset,
                        name,
                        attributes: retained,
                        text: String::new(),
                        first_child: None,
                        last_child: None,
                        next_sibling: None,
                    });
                    if let Some(parent) = stack.last().copied() {
                        if let Some(last) = document.nodes[parent].last_child {
                            document.nodes[last].next_sibling = Some(id);
                        } else {
                            document.nodes[parent].first_child = Some(id);
                        }
                        document.nodes[parent].last_child = Some(id);
                    }
                    if empty {
                        active_bindings -= introduced_bindings;
                        namespaces.set_level(stack.len() as u16);
                        if stack.is_empty() {
                            root_closed = true;
                        }
                    } else {
                        reserve(
                            &mut stack,
                            1,
                            &mut document.charged_bytes,
                            limits.max_allocation_bytes,
                        )?;
                        stack.push(id);
                        reserve(
                            &mut scope_bindings,
                            1,
                            &mut document.charged_bytes,
                            limits.max_allocation_bytes,
                        )?;
                        scope_bindings.push(introduced_bindings);
                    }
                }
                Event::End(_) => {
                    stack.pop().ok_or(Error::Xml {
                        offset,
                        reason: "unmatched end element",
                    })?;
                    active_bindings -= scope_bindings.pop().ok_or(Error::Xml {
                        offset,
                        reason: "unmatched namespace scope",
                    })?;
                    namespaces.set_level(stack.len() as u16);
                    root_closed = stack.is_empty();
                }
                Event::Text(text) => {
                    if text.as_ref().contains("]]>") {
                        return Err(Error::Xml {
                            offset,
                            reason: "CDATA terminator in ordinary text",
                        });
                    }
                    add(
                        &mut document.charged_bytes,
                        text.len(),
                        limits.max_allocation_bytes,
                        "text normalization bytes",
                    )?;
                    let text = text.xml_content(XmlVersion::Explicit1_0);
                    document.text(
                        &stack,
                        &text,
                        &mut decoded_bytes,
                        limits,
                        offset,
                        dialect.normalized_strings,
                    )?;
                }
                Event::CData(text) => {
                    if stack.is_empty() {
                        return Err(Error::Xml {
                            offset,
                            reason: "CDATA outside document element",
                        });
                    }
                    add(
                        &mut document.charged_bytes,
                        text.len(),
                        limits.max_allocation_bytes,
                        "CDATA normalization bytes",
                    )?;
                    let text = text.xml_content(XmlVersion::Explicit1_0);
                    document.text(
                        &stack,
                        &text,
                        &mut decoded_bytes,
                        limits,
                        offset,
                        dialect.normalized_strings,
                    )?;
                }
                Event::GeneralRef(reference) => {
                    if stack.is_empty() {
                        return Err(Error::Xml {
                            offset,
                            reason: "reference outside document element",
                        });
                    }
                    let character = reference.resolve_char_ref().map_err(|_| Error::Xml {
                        offset,
                        reason: "invalid character reference",
                    })?;
                    let mut buffer = [0; 4];
                    let text = if let Some(character) = character {
                        if !xml_character(character) {
                            return Err(Error::Xml {
                                offset,
                                reason: "forbidden character reference",
                            });
                        }
                        character.encode_utf8(&mut buffer)
                    } else {
                        resolve_xml_entity(reference.as_ref()).ok_or(Error::Xml {
                            offset,
                            reason: "only predefined XML entities are allowed",
                        })?
                    };
                    document.text(
                        &stack,
                        text,
                        &mut decoded_bytes,
                        limits,
                        offset,
                        dialect.normalized_strings,
                    )?;
                }
                Event::DocType(_) => {
                    return Err(Error::Unsupported {
                        offset,
                        feature: "DTD or entity declarations",
                    });
                }
                Event::Decl(xml) => {
                    if declaration
                        || !document.nodes.is_empty()
                        || !source[..offset].trim_start_matches('\u{feff}').is_empty()
                    {
                        return Err(Error::Xml {
                            offset,
                            reason: "XML declaration must be first and unique",
                        });
                    }
                    if xml
                        .version()
                        .map_err(|_| Error::Xml {
                            offset,
                            reason: "invalid XML declaration",
                        })?
                        .as_ref()
                        != "1.0"
                    {
                        return Err(Error::Unsupported {
                            offset,
                            feature: "XML version other than 1.0",
                        });
                    }
                    if let Some(encoding) = xml.encoding() {
                        let encoding = encoding.map_err(|_| Error::Xml {
                            offset,
                            reason: "invalid encoding declaration",
                        })?;
                        if !encoding.eq_ignore_ascii_case("UTF-8") {
                            return Err(Error::Unsupported {
                                offset,
                                feature: "non-UTF-8 asset encoding",
                            });
                        }
                    }
                    let body = xml.as_ref();
                    let attributes = BytesStart::from_content(body, 3);
                    let mut previous = 0;
                    let mut previous_end = 3;
                    for (index, attribute) in attributes.attributes().with_checks(false).enumerate()
                    {
                        checkpoint()?;
                        let attribute = attribute.map_err(|_| Error::Xml {
                            offset,
                            reason: "malformed or duplicate XML declaration attribute",
                        })?;
                        previous_end = attribute_end(body, &attribute, previous_end, offset)?;
                        let order = match attribute.key.as_ref() {
                            "version" if index == 0 => 1,
                            "encoding" => 2,
                            "standalone" if matches!(attribute.value.as_ref(), "yes" | "no") => 3,
                            _ => {
                                return Err(Error::Xml {
                                    offset,
                                    reason: "unknown or invalid XML declaration attribute",
                                });
                            }
                        };
                        if order <= previous {
                            return Err(Error::Xml {
                                offset,
                                reason: "invalid XML declaration attribute order",
                            });
                        }
                        previous = order;
                    }
                    declaration = true;
                }
                Event::PI(instruction) => {
                    let target = instruction.target();
                    if !xml_name(target) || target.eq_ignore_ascii_case("xml") {
                        return Err(Error::Xml {
                            offset,
                            reason: "invalid processing instruction",
                        });
                    }
                }
                Event::Comment(_) => {}
                Event::Eof => {
                    if document.nodes.is_empty() || !root_closed || !stack.is_empty() {
                        return Err(Error::Xml {
                            offset,
                            reason: "missing or unclosed document element",
                        });
                    }
                    if document.root().name != Some(dialect.root) {
                        return Err(Error::Invalid {
                            offset: document.root().offset,
                            reason: "root element differs from the required namespace/dialect",
                        });
                    }
                    return Ok(document);
                }
            }
        }
    }

    fn text(
        &mut self,
        stack: &[usize],
        text: &str,
        decoded: &mut usize,
        limits: Limits,
        offset: usize,
        normalized_strings: &[&str],
    ) -> Result<(), Error> {
        add(
            decoded,
            text.len(),
            limits.max_decoded_bytes,
            "decoded bytes",
        )?;
        if let Some(id) = stack.last().copied() {
            let required =
                self.nodes[id]
                    .text
                    .len()
                    .checked_add(text.len())
                    .ok_or(Error::LimitExceeded {
                        resource: "text storage",
                        limit: limits.max_allocation_bytes,
                    })?;
            if required > self.nodes[id].text.capacity() {
                let capacity = required
                    .max(self.nodes[id].text.capacity().saturating_mul(2))
                    .max(8);
                add(
                    &mut self.charged_bytes,
                    capacity,
                    limits.max_allocation_bytes,
                    "text storage",
                )?;
                let additional = capacity - self.nodes[id].text.len();
                self.nodes[id]
                    .text
                    .try_reserve_exact(additional)
                    .map_err(|_| Error::AllocationFailed)?;
                if self.nodes[id].text.capacity() > capacity {
                    add(
                        &mut self.charged_bytes,
                        self.nodes[id].text.capacity() - capacity,
                        limits.max_allocation_bytes,
                        "text storage",
                    )?;
                }
            }
            if self.nodes[id]
                .name
                .is_some_and(|name| normalized_strings.contains(&name))
            {
                // The semantic dialect supplies its normalizedString facets.
                // XML character references are also normalized by that XSD facet.
                for character in text.chars() {
                    self.nodes[id]
                        .text
                        .push(if matches!(character, '\t' | '\n' | '\r') {
                            ' '
                        } else {
                            character
                        });
                }
            } else {
                self.nodes[id].text.push_str(text);
            }
        } else if !text
            .bytes()
            .all(|byte| matches!(byte, b' ' | b'\n' | b'\r' | b'\t'))
        {
            return Err(Error::Xml {
                offset,
                reason: "non-whitespace outside document element",
            });
        }
        Ok(())
    }
}

/// Enforce XML's separating whitespace using the original, still-escaped token.
fn attribute_end(
    content: &str,
    attribute: &XmlAttribute<'_>,
    previous_end: usize,
    offset: usize,
) -> Result<usize, Error> {
    let invalid = || Error::Xml {
        offset,
        reason: "attributes require original quoted spans and separating whitespace",
    };
    let key = attribute.key.into_inner();
    let key_start = (key.as_ptr() as usize)
        .checked_sub(content.as_ptr() as usize)
        .ok_or_else(invalid)?;
    let key_end = key_start.checked_add(key.len()).ok_or_else(invalid)?;
    let value = attribute.value.as_ref();
    let value_start = (value.as_ptr() as usize)
        .checked_sub(content.as_ptr() as usize)
        .ok_or_else(invalid)?;
    let value_end = value_start.checked_add(value.len()).ok_or_else(invalid)?;
    let end = value_end.checked_add(1).ok_or_else(invalid)?;
    let quote = value_start
        .checked_sub(1)
        .and_then(|index| content.as_bytes().get(index));
    if content.get(key_start..key_end) != Some(key)
        || content.get(value_start..value_end) != Some(value)
        || !content.get(previous_end..key_start).is_some_and(|gap| {
            !gap.is_empty()
                && gap
                    .bytes()
                    .all(|byte| matches!(byte, b' ' | b'\r' | b'\n' | b'\t'))
        })
        || value_start <= key_end
        || !matches!(quote, Some(b'\'' | b'"'))
        || content.as_bytes().get(value_end) != quote
    {
        return Err(invalid());
    }
    Ok(end)
}

/// Validate both raw and expanded names with admitted, allocation-free heapsort.
fn check_unique_names<T: Ord>(
    names: Vec<T>,
    comparison_bytes: usize,
    work: &mut usize,
    limit: usize,
    offset: usize,
    reason: &'static str,
) -> Result<(), Error> {
    if names.len() < 2 {
        return Ok(());
    }
    // Rust 1.99.1 BinaryHeap::from and into_sorted_vec reuse this exact Vec.
    // Heapify and each removal use at most two comparisons per tree level.
    // The envelope includes moves and the final adjacent equality checks.
    let count = names.len();
    let height = (count - 1).ilog2() as usize;
    let comparisons = count
        .saturating_mul(2)
        .saturating_add((count - 1).saturating_mul(height.saturating_mul(2).saturating_add(1)));
    let moves = count
        .saturating_mul(2)
        .saturating_add((count - 1).saturating_mul(height.saturating_add(5)));
    let amount = comparisons
        .saturating_mul(comparison_bytes.saturating_add(1))
        .saturating_add(moves);
    add(work, amount, limit, "attribute name index work")?;
    let names = BinaryHeap::from(names).into_sorted_vec();
    if names.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(Error::Xml { offset, reason });
    }
    Ok(())
}

fn validate_binding(
    prefix: PrefixDeclaration<'_>,
    value: &str,
    offset: usize,
) -> Result<(), Error> {
    if value == XMLNS_NAMESPACE
        || value == XML_NAMESPACE && prefix != PrefixDeclaration::Named("xml")
        || matches!(prefix, PrefixDeclaration::Named(_)) && value.is_empty()
    {
        return Err(Error::Xml {
            offset,
            reason: "reserved or empty prefixed namespace binding",
        });
    }
    Ok(())
}

fn qname(name: &str, offset: usize) -> Result<(), Error> {
    let mut parts = name.split(':');
    if !parts.next().is_some_and(ncname)
        || parts.next().is_some_and(|part| !ncname(part))
        || parts.next().is_some()
    {
        return Err(Error::Xml {
            offset,
            reason: "invalid qualified XML name",
        });
    }
    Ok(())
}

fn xml_character(character: char) -> bool {
    matches!(character, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
}

fn name_start(character: char) -> bool {
    matches!(character, 'A'..='Z' | '_' | 'a'..='z' | '\u{c0}'..='\u{d6}' | '\u{d8}'..='\u{f6}' | '\u{f8}'..='\u{2ff}' | '\u{370}'..='\u{37d}' | '\u{37f}'..='\u{1fff}' | '\u{200c}'..='\u{200d}' | '\u{2070}'..='\u{218f}' | '\u{2c00}'..='\u{2fef}' | '\u{3001}'..='\u{d7ff}' | '\u{f900}'..='\u{fdcf}' | '\u{fdf0}'..='\u{fffd}' | '\u{10000}'..='\u{effff}')
}

fn name_char(character: char) -> bool {
    name_start(character)
        || matches!(character, '-' | '.' | '0'..='9' | '\u{b7}' | '\u{300}'..='\u{36f}' | '\u{203f}'..='\u{2040}')
}

fn ncname(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(name_start) && chars.all(name_char)
}

fn xml_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|character| character == ':' || name_start(character))
        && chars.all(|character| character == ':' || name_char(character))
}

#[cfg(test)]
#[path = "../../tests/unit/xml.rs"]
mod tests;
