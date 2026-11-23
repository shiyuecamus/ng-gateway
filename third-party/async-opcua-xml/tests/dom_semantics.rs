//! Typed lexical and namespace/order/escaping semantics against an independent DOM model.
use opcua_xml::element::XmlElement;
use std::error::Error;

/// XML Schema booleans include numeric lexical forms and XML whitespace collapse.
#[test]
fn typed_boolean_accepts_xml_schema_lexical_forms() -> Result<(), Box<dyn Error>> {
    for (text, expected) in [
        ("1", true),
        ("0", false),
        (" true ", true),
        ("\t0\n", false),
    ] {
        let source = format!("<Value>{text}</Value>");
        assert_eq!(opcua_xml::from_str::<bool>(&source)?, expected, "{text}");
    }
    Ok(())
}

/// Comments and CDATA cannot cut off the scalar value following them.
#[test]
fn typed_scalar_keeps_all_direct_text_chunks() -> Result<(), Box<dyn Error>> {
    let value: String = opcua_xml::from_str("<Value> a<!--split--><![CDATA[<b>]]>&amp;c </Value>")?;
    assert_eq!(value, " a<b>&c ");
    Ok(())
}

/// A namespace-aware model independent of the library's owned XML representation.
#[derive(Debug, PartialEq, Eq)]
struct ElementModel {
    /// Expanded namespace and local name.
    name: (Option<String>, String),
    /// Attribute order is not semantically significant in XML.
    attributes: Vec<((Option<String>, String), String)>,
    /// Ordered element and text contents.
    contents: Vec<ContentModel>,
}

/// Relevant ordered XML content after comments are ignored.
#[derive(Debug, PartialEq, Eq)]
enum ContentModel {
    /// Coalesced direct text.
    Text(String),
    /// Nested element.
    Element(ElementModel),
}

/// Capture names and values through the independent DOM parser.
fn element_model(node: roxmltree::Node<'_, '_>) -> ElementModel {
    let mut attributes: Vec<_> = node
        .attributes()
        .map(|attribute| {
            (
                (
                    attribute
                        .namespace()
                        .filter(|uri| !uri.is_empty())
                        .map(str::to_owned),
                    attribute.name().to_owned(),
                ),
                attribute.value().to_owned(),
            )
        })
        .collect();
    attributes.sort();
    let mut contents = Vec::new();
    for child in node.children() {
        if child.is_element() {
            contents.push(ContentModel::Element(element_model(child)));
        } else if let Some(text) = child.text().filter(|_| child.is_text()) {
            if let Some(ContentModel::Text(previous)) = contents.last_mut() {
                previous.push_str(text);
            } else {
                contents.push(ContentModel::Text(text.to_owned()));
            }
        }
    }
    ElementModel {
        name: (
            node.tag_name()
                .namespace()
                .filter(|uri| !uri.is_empty())
                .map(str::to_owned),
            node.tag_name().name().to_owned(),
        ),
        attributes,
        contents,
    }
}

/// Compare an actual native serialization to the independent parsed source semantics.
fn check_round_trip(source: &str) -> Result<(), Box<dyn Error>> {
    let original = roxmltree::Document::parse(source)?;
    let value: XmlElement = source.parse()?;
    let encoded = value.to_string();
    let reread = roxmltree::Document::parse(&encoded)?;
    assert_eq!(
        element_model(original.root_element()),
        element_model(reread.root_element()),
        "{encoded}"
    );
    Ok(())
}

/// Equal local names belonging to distinct namespaces remain distinct identities.
#[test]
fn element_round_trip_preserves_expanded_names_and_attributes() -> Result<(), Box<dyn Error>> {
    check_round_trip(
        r#"<r:Root xmlns:r="urn:r" xmlns:a="urn:a" xmlns:b="urn:b" a:id="first" b:id="second"><a:Value>A</a:Value><b:Value>B</b:Value></r:Root>"#,
    )
}

/// Repeated children retain their original position among siblings and text.
#[test]
fn element_round_trip_preserves_interleaved_order_and_mixed_text() -> Result<(), Box<dyn Error>> {
    check_round_trip("<Root> before<a>A</a>between<b>B</b><a>C</a> after </Root>")
}

/// Already decoded XML text and attributes must be escaped when serialized.
#[test]
fn element_round_trip_escapes_attribute_and_text_values() -> Result<(), Box<dyn Error>> {
    check_round_trip(r#"<Root label="A &quot; B &amp; C">text &lt; &amp; more</Root>"#)
}

/// An empty default declaration removes namespace identity, including after reparenting.
#[test]
fn empty_default_namespace_has_no_expanded_namespace_identity() -> Result<(), Box<dyn Error>> {
    let value: XmlElement = r#"<Root xmlns=""><Child/></Root>"#.parse()?;
    assert_eq!(value.name().namespace, None);
    let child = value.children().next().ok_or("missing child")?;
    assert_eq!(child.name().namespace, None);
    let encoded = value.to_string();
    let reparented = format!(r#"<Outer xmlns="urn:outer">{encoded}</Outer>"#);
    let document = roxmltree::Document::parse(&reparented)?;
    let root = document
        .root_element()
        .first_element_child()
        .ok_or("missing embedded root")?;
    assert!(root.tag_name().namespace().is_none_or(str::is_empty));
    Ok(())
}

/// A retained immutable source must satisfy the lexical parser used by its serializer.
#[test]
fn immutable_element_rejects_unreplayable_original_qnames_before_display(
) -> Result<(), Box<dyn Error>> {
    for source in [
        "<R>?#0;</:R>",
        "<R></:R>",
        "<:R/>",
        "<:R></:R>",
        "<R :a='x'/>",
        "<R a:='x'/>",
        "<p:R xmlns:p='urn:same' xmlns:q='urn:same'></q:R>",
    ] {
        assert!(source.parse::<XmlElement>().is_err(), "{source}");
        assert!(opcua_xml::from_str::<String>(source).is_err(), "{source}");
        if let Ok(document) = roxmltree::Document::parse(source) {
            assert!(
                XmlElement::try_from(document.root_element()).is_err(),
                "{source}"
            );
        }
        let recovered: XmlElement = "<R>A&amp;B</R>".parse()?;
        assert_eq!(recovered.scalar_text()?, "A&B");
        let rendered = recovered.to_string();
        assert_eq!(
            roxmltree::Document::parse(&rendered)?.root_element().text(),
            Some("A&B")
        );
    }
    for valid in [
        "<R/>",
        "<p:R xmlns:p='urn:p'><p:C/></p:R>",
        "<R><![CDATA[</Different>]]>&amp;</R>",
        "<r:R xmlns:r='urn:r' xmlns:p='urn:a&amp;b'><p:C/></r:R>",
    ] {
        check_round_trip(valid)?;
        let document = roxmltree::Document::parse(valid)?;
        let value = XmlElement::try_from(document.root_element())?;
        assert_eq!(value.source_fragment(), valid);
        let mut output = Vec::new();
        value.write_xml(&mut output)?;
        assert_eq!(String::from_utf8(output)?, value.to_string());
    }
    let source = "<Parent>α<R></:R>ω</Parent>";
    let document = roxmltree::Document::parse(source)?;
    let node = document
        .root_element()
        .children()
        .find(|node| node.is_element())
        .ok_or("child element")?;
    let error = XmlElement::try_from(node)
        .err()
        .ok_or("original lexical mismatch")?;
    assert_eq!(error.span, node.range());
    assert!(source.is_char_boundary(error.span.start) && source.is_char_boundary(error.span.end));
    Ok(())
}

/// All raw schema helpers share the lexical gate before native field materialization.
#[test]
fn raw_schema_loaders_reject_lexically_mismatched_closing_names() {
    assert!(opcua_xml::schema::opc_binary_schema::load_bsd_file(
        "<TypeDictionary TargetNamespace='urn:x'></:TypeDictionary>"
    )
    .is_err());
    assert!(
        opcua_xml::schema::ua_node_set::load_nodeset2_file("<UANodeSet></:UANodeSet>").is_err()
    );
    assert!(opcua_xml::schema::xml_schema::load_xsd_schema(
        "<schema targetNamespace='urn:x'></:schema>"
    )
    .is_err());
}
