use super::{Dialect, Document, Error, Limits, Node};
use std::{
    cmp::Ordering,
    mem::size_of,
    sync::atomic::{AtomicUsize, Ordering as AtomicOrdering},
};

fn limits() -> Limits {
    Limits {
        max_input_bytes: 1024 * 1024,
        max_events: 4096,
        max_work: 64 * 1024 * 1024,
        max_xml_nodes: 1024,
        max_xml_depth: 64,
        max_token_bytes: 1024 * 1024,
        max_attributes_per_node: 256,
        max_decoded_bytes: 4 * 1024 * 1024,
        max_namespace_work: 64 * 1024 * 1024,
        max_allocation_bytes: 32 * 1024 * 1024,
    }
}

fn parse(input: &[u8], limits: Limits) -> Result<Document<'_>, Error> {
    Document::parse(
        input,
        Dialect {
            namespace: "urn:test",
            root: "Root",
            normalized_strings: &[],
        },
        limits,
        &mut || Ok(()),
    )
}

#[test]
fn normalization_once_and_original_asset_names_remain_borrowed() -> Result<(), Error> {
    let input = "\u{feff}<?xml version=\"1.0\"?><t:Root xmlns:t=\"urn:test\" a=\"Ω\r\n x&#x9;y&#xA;z&amp;lt;\"><t:Ω>α\r\nβ<![CDATA[&amp;\rγ]]>&#x9;&amp;lt;</t:Ω></t:Root>";
    let document = parse(input.as_bytes(), limits())?;
    assert_eq!(document.root().attribute("a"), Some("Ω  x\ty\nz&lt;"));
    let child = document
        .children(document.root())
        .next()
        .ok_or(Error::Xml {
            offset: 0,
            reason: "test child absent",
        })?;
    assert_eq!(child.name, Some("Ω"));
    assert_eq!(child.text(), "α\nβ&amp;\nγ\t&lt;");
    for name in [document.root().name, child.name].into_iter().flatten() {
        let begin = (name.as_ptr() as usize)
            .checked_sub(input.as_ptr() as usize)
            .ok_or(Error::Xml {
                offset: 0,
                reason: "test name did not borrow the original asset",
            })?;
        assert_eq!(input.get(begin..begin + name.len()), Some(name));
    }
    Ok(())
}

#[test]
fn accepts_budgeted_binding_stack_above_upstream_default() -> Result<(), Error> {
    let mut input = String::from("<Root xmlns=\"urn:test\"");
    for index in 0..132 {
        input.push_str(&format!(" xmlns:p{index}=\"urn:{index}\""));
    }
    input.push_str("><p131:Foreign/><Child xmlns=\"urn:test\"/></Root>");
    let document = parse(input.as_bytes(), limits())?;
    let mut children = document.children(document.root());
    assert_eq!(children.next().and_then(|node| node.name), None);
    assert_eq!(children.next().and_then(|node| node.name), Some("Child"));
    Ok(())
}

#[test]
fn rejects_duplicate_raw_and_expanded_attributes_across_index_sizes() {
    for count in [0, 1, 31, 32, 33, 96, 192] {
        let mut prefix = String::from("<Root xmlns=\"urn:test\"");
        for index in 0..count {
            prefix.push_str(&format!(" a{index}=\"{index}\""));
        }
        for suffix in [
            " duplicate=\"1\" duplicate=\"2\"/>",
            " xmlns:x=\"urn:x\" xmlns:x=\"urn:y\"/>",
            " xmlns:x=\"urn:x\" xmlns:y=\"urn:x\" x:a=\"1\" y:a=\"2\"/>",
        ] {
            let input = format!("{prefix}{suffix}");
            assert!(matches!(
                parse(input.as_bytes(), limits()),
                Err(Error::Xml { .. })
            ));
        }
    }
}

#[test]
fn rejects_adjacent_element_attributes() {
    for input in [
        "<Root xmlns=\"urn:test\"a=\"1\"/>",
        "<Root xmlns=\"urn:test\" a=\"1\"b='2'/>",
    ] {
        assert!(matches!(
            parse(input.as_bytes(), limits()),
            Err(Error::Xml { .. })
        ));
    }
}

#[test]
fn rejects_adjacent_declaration_fields() {
    let input = "<?xml version=\"1.0\"encoding=\"UTF-8\"?><Root xmlns=\"urn:test\"/>";
    assert!(matches!(
        parse(input.as_bytes(), limits()),
        Err(Error::Xml { .. })
    ));
}

#[test]
fn rejects_disallowed_entities_characters_and_namespace_bindings() {
    for input in [
        "<Root xmlns=\"urn:test\" a=\"&nbsp;\"/>",
        "<Root xmlns=\"urn:test\" a=\"&#0;\"/>",
        "<Root xmlns=\"urn:test\" a=\"&#xD800;\"/>",
        "<Root xmlns=\"urn:test\" a=\"<\"/>",
        "<Root xmlns=\"urn:test\">&#0;</Root>",
        "<Root xmlns=\"urn:test\" xmlns:x=\"\"/>",
        "<Root xmlns=\"urn:test\" xmlns:x=\"http://www.w3.org/XML/1998/namespace\"/>",
        "<!DOCTYPE Root [<!ENTITY x 'expanded'>]><Root xmlns=\"urn:test\"/>",
    ] {
        assert!(parse(input.as_bytes(), limits()).is_err());
    }
}

#[test]
fn text_growth_admits_complete_new_capacity_before_reserve() {
    let mut text = String::with_capacity(8);
    text.push_str("12345678");
    let pointer = text.as_ptr();
    let capacity = text.capacity();
    let nodes = vec![Node {
        offset: 0,
        name: Some("Root"),
        attributes: Vec::new(),
        text,
        first_child: None,
        last_child: None,
        next_sibling: None,
    }];
    let charged = size_of::<Document<'_>>() + nodes.capacity() * size_of::<Node<'_>>() + capacity;
    let mut document = Document {
        nodes,
        charged_bytes: charged,
        charged_work: 0,
    };
    let mut policy = limits();
    policy.max_allocation_bytes = charged + capacity;
    let result = document.text(&[0], "9", &mut 0, policy, 0, &[]);
    assert!(matches!(
        result,
        Err(Error::LimitExceeded {
            resource: "text storage",
            ..
        })
    ));
    assert_eq!(document.root().text.as_ptr(), pointer);
    assert_eq!(document.root().text.capacity(), capacity);
    assert_eq!(document.root().text(), "12345678");
}

#[test]
fn resource_refusal_does_not_prevent_a_new_admitted_parse() -> Result<(), Error> {
    let input = b"<Root xmlns=\"urn:test\" a=\"&#x41;\">accepted</Root>";
    let mut denied = limits();
    denied.max_allocation_bytes = 1;
    assert!(matches!(
        parse(input, denied),
        Err(Error::LimitExceeded { .. })
    ));
    let document = parse(input, limits())?;
    assert_eq!(document.root().attribute("a"), Some("A"));
    assert_eq!(document.root().text(), "accepted");
    Ok(())
}

struct ComparedName<'a> {
    value: usize,
    comparisons: &'a AtomicUsize,
}

impl PartialEq for ComparedName<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.comparisons.fetch_add(1, AtomicOrdering::Relaxed);
        self.value == other.value
    }
}

impl Eq for ComparedName<'_> {}

impl PartialOrd for ComparedName<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ComparedName<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.comparisons.fetch_add(1, AtomicOrdering::Relaxed);
        self.value.cmp(&other.value)
    }
}

#[test]
fn name_index_refusal_precedes_comparisons_and_admitted_recovery_succeeds() -> Result<(), Error> {
    let comparisons = AtomicUsize::new(0);
    let names = (0..64)
        .rev()
        .map(|value| ComparedName {
            value,
            comparisons: &comparisons,
        })
        .collect();
    let denied = super::check_unique_names(names, 1, &mut 0, 0, 0, "duplicate test name");
    assert!(matches!(
        denied,
        Err(Error::LimitExceeded {
            resource: "attribute name index work",
            ..
        })
    ));
    assert_eq!(comparisons.load(AtomicOrdering::Relaxed), 0);
    let names = (0..64)
        .rev()
        .map(|value| ComparedName {
            value,
            comparisons: &comparisons,
        })
        .collect();
    let mut work = 0;
    super::check_unique_names(names, 1, &mut work, 100_000, 0, "duplicate test name")?;
    assert!(comparisons.load(AtomicOrdering::Relaxed) > 0);
    assert!(work > 0);
    Ok(())
}

#[test]
fn cancellation_inside_a_large_attribute_token_returns_no_document() -> Result<(), Error> {
    let mut input = String::from("<Root xmlns=\"urn:test\"");
    for index in 0..128 {
        input.push_str(&format!(" a{index}=\"value\""));
    }
    input.push_str("/>");
    let mut checks = 0;
    let result = Document::parse(
        input.as_bytes(),
        Dialect {
            namespace: "urn:test",
            root: "Root",
            normalized_strings: &[],
        },
        limits(),
        &mut || {
            checks += 1;
            if checks == 6 {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        },
    );
    assert!(matches!(result, Err(Error::Cancelled)));
    assert_eq!(checks, 6);
    let document = parse(input.as_bytes(), limits())?;
    assert_eq!(document.root().attribute("a127"), Some("value"));
    Ok(())
}

#[test]
fn bom_diagnostics_keep_original_asset_byte_offsets() {
    let prefix = "\u{feff}<Root xmlns=\"urn:test\">";
    let input = format!("{prefix}<1bad/></Root>");
    assert!(matches!(
        parse(input.as_bytes(), limits()),
        Err(Error::Xml { offset, reason: "invalid qualified XML name" }) if offset == prefix.len()
    ));
}

#[test]
fn reserved_xmlns_element_prefix_is_rejected_before_an_arena_is_returned() {
    let input = b"<Root xmlns='urn:test'><xmlns:child/></Root>";
    assert!(matches!(parse(input, limits()), Err(Error::Xml { .. })));
}

#[test]
fn unprefixed_attributes_keep_distinct_names_from_the_default_namespace() -> Result<(), Error> {
    let input = b"<Root xmlns='urn:test' xmlns:x='urn:test' a='plain' x:a='qualified'><Child xmlns:x='urn:nested' x:a='one'/><Child x:a='two'/></Root>";
    let document = parse(input, limits())?;
    assert_eq!(document.root().attribute("a"), Some("plain"));
    assert_eq!(document.root().attributes.len(), 1);
    assert_eq!(document.children(document.root()).count(), 2);
    for child in document.children(document.root()) {
        assert_eq!(child.name, Some("Child"));
        assert!(child.attributes.is_empty());
    }
    Ok(())
}
