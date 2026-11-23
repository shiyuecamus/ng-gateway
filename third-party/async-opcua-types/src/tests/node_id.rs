use std::{
    hash::{Hash, Hasher},
    str::FromStr,
};

#[cfg(any(feature = "json", feature = "xml"))]
use std::io::Write;

use crate::node_id::id_ref::IntoNodeIdRef;

use crate::*;

#[test]
fn scoped_node_id_parsing_preserves_identity_admits_backing_and_recovers(
) -> Result<(), Box<dyn std::error::Error>> {
    let options = DecodingOptions::default();
    for (lexical, bytes) in [
        ("i=42", 0),
        ("ns=2;s=水abc", "水abc".len()),
        ("ns=2;b=AAFC", 3),
        ("g=01234567-89ab-cdef-0123-456789abcdef", 0),
    ] {
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(bytes).expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let scope = crate::admission::DecodeScope::new(&budget);
        let parsed = NodeId::parse_scoped(lexical, &scope, &options)?;
        let parsed = scope.finish(parsed);
        assert_eq!(parsed.as_ref(), &lexical.parse::<NodeId>()?);
        assert_eq!(
            budget.used_bytes(),
            bytes
                + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        if bytes > 0 {
            let scope = crate::admission::DecodeScope::new(&budget);
            assert!(
                matches!(NodeId::parse_scoped(lexical, &scope, &options), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
            );
        }
        drop(parsed);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        let scope = crate::admission::DecodeScope::new(&budget);
        let parsed = NodeId::parse_scoped(lexical, &scope, &options)?;
        drop(scope.finish(parsed));
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
    }
    for invalid in ["水=abc", "⚙", "ns=+2;i=1", "s=", "ns=1;b=AB=="] {
        assert!(invalid.parse::<NodeId>().is_err());
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(128).expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let scope = crate::admission::DecodeScope::new(&budget);
        assert!(
            matches!(NodeId::parse_scoped(invalid, &scope, &options), Err(error) if error.status() == StatusCode::BadNodeIdInvalid)
        );
    }
    assert!("⚙".parse::<Identifier>().is_err());
    Ok(())
}

#[cfg(any(feature = "json", feature = "xml"))]
#[test]
fn native_identifier_formatting_streams_escapes_and_respects_sink_refusal(
) -> Result<(), Box<dyn std::error::Error>> {
    let identifier = ExpandedNodeId {
        node_id: NodeId::new(2, ByteString::from(vec![0x00, 0xff, 0x42])),
        namespace_uri: "urn:alpha%beta;水".into(),
        server_index: 7,
    };
    let expected = "svr=7;nsu=urn:alpha%25beta%3b水;b=AP9C";
    let root223 =
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
    let budget = ng_gateway_runtime::admission::ByteBudget::try_new(
        root223.checked_add(0).expect("test quota total"),
    )
    .expect("test budget admission");
    let scope = crate::admission::DecodeScope::new(&budget);
    let mut output = crate::admission::buffer::ByteBuffer::new(&scope, expected.len())?;
    assert!(write!(&mut output, "{identifier}").is_err());
    assert_eq!(
        output.failure(),
        Some(StatusCode::BadEncodingLimitsExceeded)
    );
    drop(output);
    assert_eq!(budget.used_bytes(), root223);

    let root224 =
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");

    let budget = ng_gateway_runtime::admission::ByteBudget::try_new(
        root224
            .checked_add(2 * expected.len())
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let scope = crate::admission::DecodeScope::new(&budget);
    let mut output = crate::admission::buffer::ByteBuffer::new(&scope, expected.len())?;
    write!(&mut output, "{identifier}")?;
    let output = output.finish()?;
    assert_eq!(std::str::from_utf8(&output)?, expected);
    assert_eq!(budget.used_bytes(), output.capacity() + root224);
    drop(output);
    assert_eq!(budget.used_bytes(), root224);
    Ok(())
}

#[test]
fn parse_invalid_node_id() {
    // These are all malformed node ids that should fail parsing
    [
        "",
        "ns=2",
        "i= 0",
        "ns=2;i=0 ",
        " ns=2;i=0 ",
        "ns=99 ;i=35",
        "ns=99;i=x",
        "ns=99;s=",
        "ns=;s=valid str",
        "ns=;g=efa38e40-f232-497a-a534-f205e800d73", // Missing char
        "ns=65537;s=valid str",
    ]
    .iter()
    .for_each(|s| {
        assert!(NodeId::from_str(s).is_err());
    });
}

#[test]
fn parse_node_id_integer() {
    // Integer
    let node_id = NodeId::from_str("i=13").unwrap();
    assert_eq!(node_id.namespace, 0);
    assert_eq!(node_id.identifier, Identifier::Numeric(13));
    assert_eq!(format!("{node_id}"), "i=13");

    let node_id = NodeId::from_str("ns=99;i=35").unwrap();
    assert_eq!(node_id.namespace, 99);
    assert_eq!(node_id.identifier, Identifier::Numeric(35));
    assert_eq!(format!("{node_id}"), "ns=99;i=35");
}

#[test]
fn parse_node_id_string() {
    // String
    let node_id = NodeId::from_str("ns=1;s=Hello World").unwrap();
    assert_eq!(node_id.namespace, 1);
    assert_eq!(
        node_id.identifier,
        Identifier::String(UAString::from("Hello World"))
    );
    assert_eq!(format!("{node_id}"), "ns=1;s=Hello World");

    let node_id = NodeId::from_str("s=No NS this time").unwrap();
    assert_eq!(node_id.namespace, 0);
    assert_eq!(
        node_id.identifier,
        Identifier::String(UAString::from("No NS this time"))
    );
    assert_eq!(format!("{node_id}"), "s=No NS this time");
}

#[test]
fn parse_node_id_guid() {
    // Guid (note the mixed case)
    let node_id = NodeId::from_str("g=72962B91-FA75-4ae6-8D28-B404DC7DAF63").unwrap();
    assert_eq!(node_id.namespace, 0);
    assert_eq!(
        node_id.identifier,
        Identifier::Guid(Guid::from_str("72962B91-FA75-4ae6-8D28-B404DC7DAF63").unwrap())
    );
    // All lower case when returned
    assert_eq!(
        format!("{node_id}"),
        "g=72962b91-fa75-4ae6-8d28-b404dc7daf63"
    );
}

#[test]
fn parse_node_id_byte_string() {
    // ByteString (sample bytes comes from OPC UA spec)
    let node_id = NodeId::from_str("ns=1;b=M/RbKBsRVkePCePcx24oRA==").unwrap();
    assert_eq!(node_id.namespace, 1);
    assert_eq!(
        node_id.identifier,
        Identifier::ByteString(ByteString::from_base64("M/RbKBsRVkePCePcx24oRA==").unwrap())
    );
    // Turn byte string back to string, compare to original
    assert_eq!(format!("{node_id}"), "ns=1;b=M/RbKBsRVkePCePcx24oRA==");
}

#[test]
fn expanded_node_id() {
    // Parse invalid expanded node ids
    [
        "",
        " ns=1;s=Hello World",
        "svr=33;nsu=http://foo;i=10 ",
        "svr=;nsu=foo;s=Hello World",
        "svr=5;nsu=;s=Hello World",
        "svr=5;ns=;s=Hello World",
        "svr=5;ns=5;",
        "svr=5;ns=5;x=",
        "svr=5;ns u=foo;s=Hello World",
        "nsu=foo;s=Hello World",
        "svr=5;nsu=foo;ns=5;s=Hello World",
        "svr=5;ns=5;nsu=foo;s=Hello World",
    ]
    .iter()
    .for_each(|s| {
        assert!(
            ExpandedNodeId::from_str(s).is_err(),
            "{s} is supposed to be invalid expanded node id"
        );
    });

    assert!(ExpandedNodeId::from_str("svr=5;ns=22;s=Hello World").is_ok());
    assert!(ExpandedNodeId::from_str("svr=5;nsu=foo;s=Hello World").is_ok());

    // Test escaping from a string
    let node_id = ExpandedNodeId::from_str("svr=5;nsu=foo%3b%25;i=22").unwrap();
    assert_eq!(node_id.server_index, 5);
    assert_eq!(node_id.namespace_uri.as_ref(), "foo;%");
    assert_eq!(node_id.node_id, NodeId::from_str("i=22").unwrap());

    // Test escaping into a string
    let node_id = ExpandedNodeId {
        node_id: NodeId::from_str("ns=1;s=Hello World").unwrap(),
        namespace_uri: UAString::from("http://foo;blah%"), // Contains escaped chars ; and %
        server_index: 33, // Note this should not display because the urn is present
    };
    assert_eq!(
        format!("{node_id}"),
        "svr=33;nsu=http://foo%3bblah%25;s=Hello World"
    );

    // Turn node into and out of a string, ensure equals itself
    let node_id = ExpandedNodeId {
        node_id: NodeId::from_str("ns=1;s=Hello World").unwrap(),
        namespace_uri: UAString::null(),
        server_index: 33,
    };
    assert_eq!(format!("{node_id}"), "svr=33;ns=1;s=Hello World");
    assert_eq!(
        ExpandedNodeId::from_str("svr=33;ns=1;s=Hello World").unwrap(),
        node_id
    );
}

#[test]
fn test_hash_node_id() {
    fn hash<T: Hash>(value: &T) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    assert_eq!(
        hash(&NodeId::new(1, "test")),
        hash(&(1, "test").into_node_id_ref())
    );
    assert_eq!(hash(&NodeId::new(1, 2)), hash(&(1, 2).into_node_id_ref()));
    assert_eq!(
        hash(&NodeId::new(
            1,
            Guid::from_str("72962B91-FA75-4ae6-8D28-B404DC7DAF63").unwrap()
        )),
        hash(
            &(
                1,
                &Guid::from_str("72962B91-FA75-4ae6-8D28-B404DC7DAF63").unwrap()
            )
                .into_node_id_ref()
        )
    );
    assert_eq!(
        hash(&NodeId::new(1, UAString::from("test"))),
        hash(&(1, &UAString::from("test")).into_node_id_ref())
    );
    assert_eq!(
        hash(&NodeId::new(1, ByteString::from(&[1, 2, 3]))),
        hash(&(1, &[1u8, 2, 3] as &[u8]).into_node_id_ref())
    );
}

#[test]
fn scoped_node_id_field_limits_refuse_before_variable_backing(
) -> Result<(), Box<dyn std::error::Error>> {
    let root225 =
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
    let budget = ng_gateway_runtime::admission::ByteBudget::try_new(
        root225.checked_add(4096).expect("test quota total"),
    )
    .expect("test budget admission");
    let options = DecodingOptions {
        max_string_length: 2,
        max_byte_string_length: 2,
        ..DecodingOptions::default()
    };
    for source in ["s=abc", "b=AAEC"] {
        let scope = crate::admission::DecodeScope::new(&budget);
        assert!(
            matches!(NodeId::parse_scoped(source, &scope, &options), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
    }
    for source in ["s=bad\tname", "s=bad\0name", "s=bad\rname"] {
        let scope = crate::admission::DecodeScope::new(&budget);
        assert!(
            matches!(NodeId::parse_scoped(source, &scope, &options), Err(error) if error.status() == StatusCode::BadNodeIdInvalid)
        );
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}
