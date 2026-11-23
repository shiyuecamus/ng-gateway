//! XSD declaration form, lexical QName authority and grammar namespace behavior.

use std::error::Error;

use opcua_xml::{
    name::QName,
    schema::xml_schema::{NestedParticle, TypeDefParticle, XmlSchema, XsdFileItem},
    XmlLoad,
};

/// Prefix spelling is resolved through the original node, including local shadowing.
#[test]
fn type_references_retain_namespace_identity_and_source_authority() -> Result<(), Box<dyn Error>> {
    let source = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:a="urn:one" xmlns:b="urn:one" xmlns="urn:default" targetNamespace="urn:model"><xs:complexType name="Container"><xs:sequence><xs:element name="first" type="a:Value"/><xs:element name="second" type="b:Value"/><xs:element xmlns:a="urn:two" name="shadow" type="a:Value"/><xs:element name="unprefixed" type="Value"/></xs:sequence></xs:complexType></xs:schema>"#;
    let document = roxmltree::Document::parse(source)?;
    let schema = XmlSchema::load(&document.root_element())?;
    let Some(XsdFileItem::ComplexType(ty)) = schema.items.first() else {
        return Err("missing complex type".into());
    };
    let Some(TypeDefParticle::Sequence(sequence)) = &ty.particle else {
        return Err("missing sequence".into());
    };
    let fields: Vec<_> = sequence
        .content
        .iter()
        .filter_map(|item| match item {
            NestedParticle::Element(field) => field.r#type.as_ref(),
            _ => None,
        })
        .collect();
    assert_eq!(fields.len(), 4);
    assert_eq!(fields[0], fields[1]);
    assert_eq!(fields[0].namespace(), Some("urn:one"));
    assert_eq!(fields[2].namespace(), Some("urn:two"));
    assert_eq!(fields[3].namespace(), Some("urn:default"));
    Ok(())
}

/// Field declarations follow their actual schema's local form policy.
#[test]
fn declarations_apply_global_and_explicit_local_namespace_forms() -> Result<(), Box<dyn Error>> {
    let source = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:model" elementFormDefault="unqualified"><xs:element name="Root" type="xs:string"/><xs:complexType name="Container"><xs:sequence><xs:element name="plain" type="xs:string"/><xs:element name="qualified" form="qualified" type="xs:string"/><xs:element name="explicit" form="unqualified" type="xs:string"/></xs:sequence></xs:complexType></xs:schema>"#;
    let document = roxmltree::Document::parse(source)?;
    let schema = XmlSchema::load(&document.root_element())?;
    let Some(XsdFileItem::Element(root)) = schema.items.first() else {
        return Err("missing global element".into());
    };
    assert_eq!(
        root.name.as_ref().ok_or("missing root name")?.namespace(),
        Some("urn:model")
    );
    let Some(XsdFileItem::ComplexType(ty)) = schema.items.get(1) else {
        return Err("missing complex type".into());
    };
    let Some(TypeDefParticle::Sequence(sequence)) = &ty.particle else {
        return Err("missing sequence".into());
    };
    let names: Vec<_> = sequence
        .content
        .iter()
        .filter_map(|item| match item {
            NestedParticle::Element(field) => field.name.as_ref(),
            _ => None,
        })
        .collect();
    assert_eq!(
        names
            .iter()
            .map(|name| name.namespace())
            .collect::<Vec<_>>(),
        [None, Some("urn:model"), None]
    );
    Ok(())
}

/// Unbound, malformed and foreign-qualified grammar cannot become native XSD types.
#[test]
fn invalid_prefixes_and_foreign_grammar_fail_closed() -> Result<(), Box<dyn Error>> {
    for lexical in ["unknown:Value", "xs:Value:Other", "2bad:Value", ":Value"] {
        let source = format!(
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"><xs:element name="Value" type="{lexical}"/></xs:schema>"#
        );
        let document = roxmltree::Document::parse(&source)?;
        assert!(
            XmlSchema::load(&document.root_element()).is_err(),
            "{lexical}"
        );
    }
    let document = roxmltree::Document::parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:bad="urn:bad"><bad:complexType name="Spoof"/></xs:schema>"#,
    )?;
    assert!(XmlSchema::load(&document.root_element()).is_err());
    let document = roxmltree::Document::parse("<schema xmlns=\"urn:bad\"/>")?;
    assert!(XmlSchema::load(&document.root_element()).is_err());
    Ok(())
}

/// Empty defaults have no namespace and invalid local names cannot become lookup keys.
#[test]
fn qname_values_normalize_empty_namespace_and_validate_ncname() -> Result<(), Box<dyn Error>> {
    let document = roxmltree::Document::parse("<Root xmlns=\"\"/>")?;
    assert_eq!(
        QName::resolve(&document.root_element(), "Value")?,
        QName::new(None, "Value")?
    );
    assert!(QName::new(None, "two:parts").is_err());
    assert!(QName::new(None, "9bad").is_err());
    assert!(QName::new(Some("urn:one"), "名字").is_ok());
    Ok(())
}
