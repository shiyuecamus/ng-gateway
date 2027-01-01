//! Invariants independent of the worker transport and parent probe catalogue.
#![cfg(feature = "engine")]
use ng_gateway_xsd::{
    dialect::Dialect,
    engine::{Assessment, Schema},
};
use std::{error::Error, iter};
use xsd_schema::SchemaLoader;

#[test]
fn only_embedded_members_of_the_selected_dialect_can_resolve() -> Result<(), Box<dyn Error>> {
    let scl = "2007B4".parse::<Dialect>()?;
    let nsd = "2017B6".parse::<Dialect>()?;
    for forbidden in [
        "SCL.xsd",
        "iec://bundle/../SCL.xsd",
        "iec://bundle/NSD.xsd",
        "file:///SCL.xsd",
        "https://example.invalid/SCL.xsd",
        "iec://bundle/SCL.xsd?version=2",
    ] {
        assert!(!scl.can_load(forbidden), "{forbidden}");
        assert!(scl.load(forbidden).is_err());
    }
    assert!(scl.can_load("iec://bundle/SCL.xsd"));
    assert!(!nsd.can_load("iec://bundle/SCL.xsd"));
    assert!(nsd.can_load("iec://bundle/IECCopyright.xsd"));
    Ok(())
}

#[test]
fn every_embedded_profile_has_a_closed_graph_and_rejects_foreign_roots(
) -> Result<(), Box<dyn Error>> {
    for version in [
        "2003", "2007B", "2007B4", "2007C5", "2016", "2017B5", "2017B6",
    ] {
        let dialect = version.parse::<Dialect>()?;
        assert_eq!(dialect.identifier(), version);
        let schema = Schema::try_from(dialect)?;
        let foreign = b"<Unknown xmlns='urn:unregistered'/>";
        assert!(
            matches!(
                schema.assess(foreign, foreign.len()),
                Assessment::Rejected(_)
            ),
            "{version}"
        );
        assert_eq!(
            schema.assess(foreign, foreign.len() - 1),
            Assessment::Unavailable
        );
    }
    Ok(())
}

/// Distinguish a rule violation from a failed assessment. All inputs here are
/// synthetic and were checked independently against the IEC files with JAXP.
fn assert_rule(schema: &Schema, xml: &str, valid: bool) {
    let result = schema.assess(xml.as_bytes(), xml.len());
    assert!(
        matches!(
            (valid, &result),
            (true, Assessment::Valid) | (false, Assessment::Rejected(_))
        ),
        "expected valid={valid}, got {result:?} for {xml}"
    );
}

/// SCL_BaseTypes declares unqualified source on tText and tPrivate as
/// xs:anyURI. XML Schema 1.0 Part 2 §3.2.17 permits relative references and
/// escapes spaces and non-ASCII characters. A percent escape still needs two
/// hex digits and an IP literal must have a closing bracket.
#[test]
fn scl_sources_are_uri_references_in_all_four_editions() -> Result<(), Box<dyn Error>> {
    for (version, attrs, uuid) in [
        ("2003", "", ""),
        ("2007B", " version='2007' revision='B'", ""),
        ("2007B4", " version='2007' revision='B' release='4'", ""),
        (
            "2007C5",
            " version='2007' revision='C' release='5'",
            " uuid='9839f03b-c34f-4c97-82b3-b5f2345fdd39'",
        ),
    ] {
        let schema = Schema::try_from(version.parse::<Dialect>()?)?;
        let document = |content: &str| {
            format!(
                "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'{attrs}>\
                 {content}<Header id='rules'{uuid}/></SCL>"
            )
        };
        for kind in ["Text", "Private type='vendor'"] {
            for (source, valid) in [
                ("https://example.invalid/report%20data#entry", true),
                ("../model%20file.scd", true),
                ("mailto:standards@example.invalid", true),
                ("file:///missing-element.xsd", true),
                ("http://example.invalid/bad%QZ", false),
                ("http://example.invalid/bad%", false),
                ("http://[bad", false),
            ] {
                let xml = document(&format!("<{kind} source='{source}'/>"));
                assert_rule(&schema, &xml, valid);
            }
        }
        for (source, valid) in [
            ("", true),
            ("../model 中文.scd", true),
            ("http://[::1]/a", true),
            ("../x&#37;20y", true),
            ("../x&#37;ZZy", false),
            ("relative%0", false),
        ] {
            let xml = document(&format!("<Text source='{source}'/>"));
            assert_rule(&schema, &xml, valid);
        }

        // Lax foreign extensions do not declare the SCL source attribute.
        for (content, valid) in [
            ("<Private type='vendor'><m:Text xmlns:m='urn:manufacturer' source='not%QZ'/></Private>", true),
            ("<Text xmlns:m='urn:manufacturer' m:source='not%QZ'/>", true),
            ("<s:Text xmlns:s='http://www.iec.ch/61850/2003/SCL' source='bad%QZ'/>", false),
        ] {
            assert_rule(&schema, &document(content), valid);
        }
    }
    Ok(())
}

/// SCL Private and NSDoc Doc both admit foreign content. A resolved
/// xsi:type still governs that content even under a lax wildcard.
fn vendor_document(version: &str, content: &str) -> String {
    let ns = "xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance' xmlns:xsd='http://www.w3.org/2001/XMLSchema' xmlns:v='urn:example:vendor'";
    let (attrs, uuid) = match version {
        "2003" => ("", ""),
        "2007B" => (" version='2007' revision='B'", ""),
        "2007B4" => (" version='2007' revision='B' release='4'", ""),
        "2007C5" => (
            " version='2007' revision='C' release='5'",
            " uuid='9839f03b-c34f-4c97-82b3-b5f2345fdd39'",
        ),
        "2016" | "2017B5" | "2017B6" => {
            let edition = match version {
                "2017B5" => " nsdVersion='2017' nsdRevision='B' nsdRelease='5'",
                "2017B6" => " nsdVersion='2017' nsdRevision='B' nsdRelease='6'",
                _ => "",
            };
            return format!("<NSDoc xmlns='http://www.iec.ch/61850/2016/NSD' {ns}{edition} id='sample' version='2016' lang='en'><Doc id='gMonth'>{content}</Doc></NSDoc>");
        }
        _ => panic!("missing extension fixture for {version}"),
    };
    format!("<SCL xmlns='http://www.iec.ch/61850/2003/SCL' {ns}{attrs}><Private type='vendor'>{content}</Private><Header id='rules'{uuid}/></SCL>")
}

#[test]
fn typed_extensions_validate_the_complete_uri_and_calendar_value() -> Result<(), Box<dyn Error>> {
    for version in [
        "2003", "2007B", "2007B4", "2007C5", "2016", "2017B5", "2017B6",
    ] {
        let schema = Schema::try_from(version.parse::<Dialect>()?)?;
        for payload in [
            "<v:Source>../bad%QZ</v:Source>",
            "<v:Source xsi:type='xsd:anyURI'>../valid%20name</v:Source>",
            "<v:Source xsi:type='xsd:anyURI'>../x&#37;2<![CDATA[0]]></v:Source>",
            "<v:Source xsi:type='xsd:anyURI'/>",
            "<v:Month>--13</v:Month>",
            "<v:Month xsi:type='xsd:gMonth'>--03</v:Month>",
            "<v:Month xsi:type='xsd:gMonth'>--05-05:00</v:Month>",
        ] {
            let xml = vendor_document(version, payload);
            assert_eq!(
                schema.assess(xml.as_bytes(), xml.len()),
                Assessment::Valid,
                "{version} {payload}"
            );
        }
        for value in ["../bad%QZ", "../x&#37;2<![CDATA[Z]]>", "http://[bad"] {
            let xml = vendor_document(
                version,
                &format!("<v:Source xsi:type='xsd:anyURI'>{value}</v:Source>"),
            );
            assert_eq!(
                schema.assess(xml.as_bytes(), xml.len()),
                Assessment::Rejected("cvc-datatype-valid.1.2.1 anyURI".into()),
                "{version} {value}"
            );
        }
        // Part 2, Second Edition §3.2.14.1 uses --MM with an optional zone.
        // The older W3C vectors and JAXP also accept trailing hyphens.
        for value in ["--13", "--03--", "--05---05:00"] {
            let xml = vendor_document(
                version,
                &format!("<v:Month xsi:type='xsd:gMonth'>{value}</v:Month>"),
            );
            assert_eq!(
                schema.assess(xml.as_bytes(), xml.len()),
                Assessment::Rejected("cvc-datatype-valid Month/1/1/1".into()),
                "{version} {value}"
            );
        }
    }
    Ok(())
}

/// SCL 2003 SCL_Enums.xsd tExtensionPTypeEnum starts with a Unicode
/// uppercase letter. U+0220 and U+0500 are Lu as of Unicode 3.2 and occur
/// in W3C reZ003v.v. Keep the JAXP interoperability requirement visible even
/// on engines that pin older category tables. Combining marks are not letters.
#[test]
fn scl_2003_address_extension_uses_unicode_letter_categories() -> Result<(), Box<dyn Error>> {
    let schema = Schema::try_from("2003".parse::<Dialect>()?)?;
    for (kind, valid) in [
        ("A7", true),
        ("Aé", true),
        ("É7", true),
        ("Ω7", true),
        ("\u{0220}7", true),
        ("\u{0500}7", true),
        ("A\u{0220}", true),
        ("A\u{0500}", true),
        ("A\u{0667}", true),
        ("A\u{0966}", true),
        ("\u{0221}7", false),
        ("a7", false),
        ("é7", false),
        ("A\u{0363}", false),
        ("A\u{0301}", false),
        ("A#", false),
    ] {
        let xml = format!(
            "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'><Header id='rules'/>\
             <Communication><SubNetwork name='Station'><ConnectedAP iedName='IED1' apName='P1'>\
             <Address><P type='{kind}'>1</P></Address></ConnectedAP></SubNetwork></Communication>\
             <IED name='IED1'><AccessPoint name='P1'/></IED></SCL>"
        );
        assert_rule(&schema, &xml, valid);
    }
    Ok(())
}

/// The 2003 IP pattern and all three 2007 nameLength patterns use \d.
/// JAXP independently accepts Nd, including mathematical bold zero, and
/// rejects superscript two (No). The leading [7-9] stays ASCII.
#[test]
fn scl_decimal_patterns_use_unicode_digits_but_preserve_literal_ranges(
) -> Result<(), Box<dyn Error>> {
    for (version, attrs, uuid) in [
        ("2003", "", ""),
        ("2007B", " version='2007' revision='B'", ""),
        ("2007B4", " version='2007' revision='B' release='4'", ""),
        (
            "2007C5",
            " version='2007' revision='C' release='5'",
            " uuid='9839f03b-c34f-4c97-82b3-b5f2345fdd39'",
        ),
    ] {
        let schema = Schema::try_from(version.parse::<Dialect>()?)?;
        for (value, valid) in [
            ("70", true),
            ("7\u{0660}", true),
            ("7\u{1d7ce}", true),
            ("7A", false),
            ("7²", false),
            ("\u{0667}0", version == "2003"),
        ] {
            let body = if version == "2003" {
                format!("<Communication><SubNetwork name='Station'><ConnectedAP iedName='IED1' apName='P1'>\
                         <Address><P xsi:type='tP_IP' type='IP'>1.2.3.{value}</P></Address>\
                         </ConnectedAP></SubNetwork></Communication><IED name='IED1'>")
            } else {
                format!("<IED name='IED1'><Services nameLength='{value}'/>")
            };
            let xml = format!(
                "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance'{attrs}>\
                 <Header id='rules'{uuid}/>{body}<AccessPoint name='P1'/></IED></SCL>"
            );
            assert_rule(&schema, &xml, valid);
        }
    }
    Ok(())
}

/// SCL_IED.xsd restricts only the minimum requested file to SCD. The same
/// base reference under IEDSourceFiles permits other tSCLFileType members.
#[test]
fn scl_2007c5_minimum_requested_file_narrows_the_base_reference() -> Result<(), Box<dyn Error>> {
    let schema = Schema::try_from("2007C5".parse::<Dialect>()?)?;
    for (file_type, base_valid, restricted_valid) in [
        ("fileType='SCD'", true, true),
        ("fileType='ICD'", true, false),
        ("fileType='CID'", true, false),
        ("fileType='XYZ'", true, false),
        ("", false, false),
    ] {
        for (parent, member, valid) in [
            ("IEDSourceFiles", "SclFileReference", base_valid),
            (
                "MinRequestedSCDFiles",
                "MinRequestedSCDFile",
                restricted_valid,
            ),
        ] {
            let xml = format!(
                "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='C' release='5'>\
                 <Header id='rules' uuid='9839f03b-c34f-4c97-82b3-b5f2345fdd39'/>\
                 <IED name='IED1'><AccessPoint name='P1'/><{parent}>\
                 <{member} {file_type} version='1' revision='A'/></{parent}></IED></SCL>"
            );
            assert_rule(&schema, &xml, valid);
        }
    }
    Ok(())
}

/// UTF-16 can expand in UTF-8. Exceeding the normalized byte budget is an
/// incomplete assessment, even though every byte of the original was read.
#[test]
fn utf16_expansion_is_not_a_schema_rejection() -> Result<(), Box<dyn Error>> {
    let schema = Schema::try_from("2007B4".parse::<Dialect>()?)?;
    let text=format!("<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B' release='4'><Text>{}</Text><Header id='engineering'/></SCL>", "站".repeat(512));
    let xml: Vec<_> = iter::once(0xfeff)
        .chain(text.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    assert!(xml.len() < text.len());
    assert_eq!(schema.assess(&xml, text.len()), Assessment::Valid);
    assert_eq!(schema.assess(&xml, xml.len()), Assessment::Unavailable);
    Ok(())
}
