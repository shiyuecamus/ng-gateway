//! Native XML stream semantics against independent DOM values and malformed inputs.

use opcua_xml::encoding::reader::XmlStreamReader;
use quick_xml::events::Event;
use std::error::Error;

/// Match the XML value domain using an independent DOM parser for direct text children.
#[test]
fn stream_text_matches_independent_dom_text_and_cdata() -> Result<(), Box<dyn Error>> {
    let mut differences = Vec::new();
    for xml in [
        "<Root>A&amp;B</Root>",
        "<Root>&lt;&gt;&quot;&apos;&amp;</Root>",
        "<Root>a\r\nb\rc</Root>",
        "<Root>a&#xD;b</Root>",
        "<Root><![CDATA[a\r\nb]]></Root>",
        "<Root>&#945;&#x3B2;</Root>",
        "<Root>a<![CDATA[<raw>&data]]>b</Root>",
        "<Root> a<!--split--><![CDATA[<raw>]]>&amp;b </Root>",
        "<Root> before<Child>ignored</Child>after </Root>",
    ] {
        let document = roxmltree::Document::parse(xml)?;
        let direct_text: String = document
            .root_element()
            .children()
            .filter(|node| node.is_text())
            .filter_map(|node| node.text())
            .collect();
        let mut reader = XmlStreamReader::new(xml.as_bytes());
        assert!(matches!(reader.next_event()?, Event::Start(_)));
        if document
            .root_element()
            .children()
            .any(|node| node.is_element())
        {
            assert!(matches!(
                reader.read_scalar_text(),
                Err(opcua_xml::encoding::reader::XmlReadError::UnexpectedScalarElement)
            ));
            continue;
        }
        let observed = reader.read_scalar_text()?;
        if observed != direct_text {
            differences.push((xml, observed, direct_text));
        }
    }
    assert!(
        differences.is_empty(),
        "XML text differences: {differences:?}"
    );
    Ok(())
}

/// Every content reader must reject EOF before the matching end element.
#[test]
fn all_stream_consumers_reject_truncated_current_element() -> Result<(), Box<dyn Error>> {
    let xml = b"<Root>unclosed";
    let mut text = XmlStreamReader::new(xml.as_slice());
    assert!(matches!(text.next_event()?, Event::Start(_)));
    let text_rejected = text.read_scalar_text().is_err();
    let mut raw = XmlStreamReader::new(xml.as_slice());
    assert!(matches!(raw.next_event()?, Event::Start(_)));
    let raw_rejected = raw.read_inner_xml().is_err();
    let mut skipped = XmlStreamReader::new(xml.as_slice());
    assert!(matches!(skipped.next_event()?, Event::Start(_)));
    let skipped_rejected = skipped.skip_value().is_err();
    assert_eq!([text_rejected, raw_rejected, skipped_rejected], [true; 3]);
    Ok(())
}

/// Undeclared entities cannot disappear from application values.
#[test]
fn stream_text_rejects_undeclared_entity() -> Result<(), Box<dyn Error>> {
    let mut reader = XmlStreamReader::new(b"<Root>&undefined;</Root>".as_slice());
    assert!(matches!(reader.next_event()?, Event::Start(_)));
    assert!(
        reader.read_scalar_text().is_err(),
        "undeclared entity silently discarded"
    );
    Ok(())
}

/// Numeric references must follow XML 1.0's legal character domain.
#[test]
fn numeric_references_reject_illegal_xml_characters() -> Result<(), Box<dyn Error>> {
    for xml in [
        "<Root>&#1;</Root>",
        "<Root>&#xFFFE;</Root>",
        "<Root>&#0;</Root>",
    ] {
        let mut reader = XmlStreamReader::new(xml.as_bytes());
        assert!(matches!(reader.next_event()?, Event::Start(_)));
        assert!(reader.read_scalar_text().is_err(), "{xml}");
    }
    Ok(())
}

/// The document element owns the value even when comments precede it.
#[test]
fn document_loader_selects_the_element_after_a_prologue() -> Result<(), Box<dyn Error>> {
    let value: String = opcua_xml::from_str("<!--before--><Root>actual</Root>")?;
    assert_eq!(value, "actual");
    Ok(())
}
