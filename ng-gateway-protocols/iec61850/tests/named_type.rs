//! Independent scoped named-type wire vectors and fail-closed type resolution.

use ng_proto_iec61850::{
    asn1::{DecodeBudget, Limits as DecodeLimits},
    ber::EncodeLimits,
    mms::{
        codec::{self, ObjectName, Pdu, Request, Response, TypeComponent, TypeSpecification},
        named::{Definition, OwnedCatalog, OwnedDefinition, Resolver},
    },
};
use std::{borrow::Cow, error::Error};

#[test]
fn moved_decoded_text_still_consumes_the_retained_definition_byte_budget(
) -> Result<(), Box<dyn Error>> {
    let mut text = String::with_capacity(1024);
    text.push_str("Native");
    let mut budget = DecodeBudget::new(DecodeLimits {
        max_allocation_bytes: 256,
        ..DecodeLimits::default()
    })?;
    assert!(
        OwnedDefinition::capture(
            ObjectName::Vmd(Cow::Owned(text)),
            TypeSpecification::Boolean,
            8,
            &mut budget
        )
        .is_err(),
        "moving decoder-owned storage bypassed the retained budget"
    );
    let mut component = String::with_capacity(1024);
    component.push_str("value");
    let mut budget = DecodeBudget::new(DecodeLimits {
        max_allocation_bytes: 256,
        ..DecodeLimits::default()
    })?;
    let specification = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some(Cow::Owned(component)),
            specification: TypeSpecification::Boolean,
        }],
    };
    assert!(
        OwnedDefinition::capture(
            ObjectName::Vmd(Cow::Borrowed("Native")),
            specification,
            8,
            &mut budget
        )
        .is_err(),
        "owned component storage bypassed the retained budget"
    );
    Ok(())
}

#[test]
fn owned_catalog_reuses_its_index_and_admits_storage_before_insertion() -> Result<(), Box<dyn Error>>
{
    let mut budget = DecodeBudget::new(DecodeLimits::default())?;
    let mut catalog = OwnedCatalog::default();
    for index in 0..128 {
        let name = ObjectName::Vmd(Cow::Owned(format!("Native{index}")));
        catalog.insert(
            OwnedDefinition::capture(name, TypeSpecification::Unsigned(32), 8, &mut budget)?,
            &mut budget,
        )?;
    }
    let resolver = catalog.resolver();
    let root = TypeSpecification::Named(ObjectName::Vmd(Cow::Borrowed("Native127")));
    let before = budget.usage();
    for _ in 0..128 {
        assert_eq!(
            resolver.resolve(&root, 8, &mut budget)?,
            TypeSpecification::Unsigned(32)
        );
    }
    assert_eq!(budget.usage().allocation_bytes, before.allocation_bytes);
    assert_eq!(budget.usage().items, before.items);
    assert_eq!(budget.usage().work - before.work, 256);
    let duplicate = OwnedDefinition::capture(
        ObjectName::Vmd(Cow::Borrowed("Native127")),
        TypeSpecification::Boolean,
        8,
        &mut budget,
    )?;
    assert!(catalog.insert(duplicate, &mut budget).is_err());
    let mut limited = DecodeBudget::new(DecodeLimits {
        max_allocation_bytes: 1,
        ..DecodeLimits::default()
    })?;
    let denied = OwnedDefinition {
        name: ObjectName::Vmd(Cow::Owned("Denied".into())),
        specification: TypeSpecification::Boolean,
    };
    assert!(catalog.insert(denied, &mut limited).is_err());
    assert!(!catalog.contains(&ObjectName::Vmd(Cow::Borrowed("Denied"))));
    assert_eq!(
        catalog.resolver().resolve(&root, 8, &mut budget)?,
        TypeSpecification::Unsigned(32)
    );
    let invalid = OwnedDefinition {
        name: ObjectName::Domain {
            domain: Cow::Borrowed(""),
            item: Cow::Borrowed("Native"),
        },
        specification: TypeSpecification::Boolean,
    };
    assert!(catalog.insert(invalid, &mut budget).is_err());
    Ok(())
}

#[test]
fn scoped_resolution_preserves_actual_types_packing_and_compact_array_cardinality(
) -> Result<(), Box<dyn Error>> {
    let names = [
        ObjectName::Vmd(Cow::Borrowed("Native")),
        ObjectName::Domain {
            domain: Cow::Borrowed("PlantDomain"),
            item: Cow::Borrowed("Native"),
        },
        ObjectName::Association(Cow::Borrowed("Native")),
    ];
    let specifications = [
        TypeSpecification::Unsigned(32),
        TypeSpecification::Integer(16),
        TypeSpecification::BitString(-13),
    ];
    let definitions = names
        .iter()
        .zip(&specifications)
        .map(|(name, specification)| Definition {
            name,
            specification,
        })
        .collect::<Vec<_>>();
    let root = TypeSpecification::Structure {
        packed: true,
        components: names
            .iter()
            .enumerate()
            .map(|(index, name)| TypeComponent {
                name: Some(Cow::Owned(format!("value{index}"))),
                specification: TypeSpecification::Array {
                    packed: false,
                    elements: 4096,
                    element: Box::new(TypeSpecification::Named(name.clone())),
                },
            })
            .collect(),
    };
    let mut budget = DecodeBudget::new(DecodeLimits::default())?;
    let resolver = Resolver::new(&definitions, &mut budget)?;
    let TypeSpecification::Structure { packed, components } =
        resolver.resolve(&root, 8, &mut budget)?
    else {
        return Err("resolved structure lost".into());
    };
    assert!(packed);
    for (component, expected) in components.iter().zip(&specifications) {
        let TypeSpecification::Array {
            packed,
            elements,
            element,
        } = &component.specification
        else {
            return Err("resolved array lost".into());
        };
        assert!(!packed);
        assert_eq!(*elements, 4096);
        assert_eq!(element.as_ref(), expected);
    }
    assert!(
        budget.usage().items < 32,
        "array elements must not be expanded"
    );
    Ok(())
}

#[test]
fn named_resolution_rejects_missing_duplicate_cycles_depth_and_budget_exhaustion(
) -> Result<(), Box<dyn Error>> {
    let names = [
        ObjectName::Vmd(Cow::Borrowed("A")),
        ObjectName::Vmd(Cow::Borrowed("B")),
    ];
    let loop_specs = [
        TypeSpecification::Named(names[1].clone()),
        TypeSpecification::Named(names[0].clone()),
    ];
    let definitions = names
        .iter()
        .zip(&loop_specs)
        .map(|(name, specification)| Definition {
            name,
            specification,
        })
        .collect::<Vec<_>>();
    let mut budget = DecodeBudget::new(DecodeLimits::default())?;
    let resolver = Resolver::new(&definitions, &mut budget)?;
    let root = TypeSpecification::Named(names[0].clone());
    assert!(resolver.resolve(&root, 8, &mut budget).is_err());
    let missing = TypeSpecification::Named(ObjectName::Association(Cow::Borrowed("A")));
    assert!(resolver.resolve(&missing, 8, &mut budget).is_err());
    assert!(resolver.resolve(&root, 1, &mut budget).is_err());
    let duplicated = [
        Definition {
            name: &names[0],
            specification: &loop_specs[0],
        },
        Definition {
            name: &names[0],
            specification: &loop_specs[1],
        },
    ];
    assert!(Resolver::new(&duplicated, &mut budget).is_err());
    let mut limited = DecodeBudget::new(DecodeLimits {
        max_allocation_bytes: 1,
        ..DecodeLimits::default()
    })?;
    assert!(Resolver::new(&definitions, &mut limited).is_err());
    let resolver = Resolver::new(&[], &mut budget)?;
    let root = TypeSpecification::Array {
        packed: false,
        elements: 4096,
        element: Box::new(TypeSpecification::Boolean),
    };
    assert!(resolver.resolve(&root, 8, &mut limited).is_err());
    let empty = ObjectName::Domain {
        domain: Cow::Borrowed(""),
        item: Cow::Borrowed("Native"),
    };
    assert!(Resolver::new(
        &[Definition {
            name: &empty,
            specification: &root
        }],
        &mut budget
    )
    .is_err());
    Ok(())
}

/// Decode pinned independent fixture octets without sharing the product encoder.
fn vector(name: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    let value = include_str!("fixtures/mms_named_type_vectors.txt")
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}=")))
        .ok_or("named-type vector absent")?;
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| Ok(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?))
        .collect()
}

#[test]
fn independent_named_type_requests_retain_three_exact_name_scopes() -> Result<(), Box<dyn Error>> {
    for scope in ["vmd", "domain", "association"] {
        let wire = vector(&format!("request_{scope}"))?;
        let Pdu::Request { invoke_id, service } = codec::decode(
            &wire,
            codec::Limits::default(),
            &mut DecodeBudget::new(DecodeLimits::default())?,
        )?
        else {
            return Err("named-type vector is not a request".into());
        };
        assert_eq!(invoke_id, 7);
        assert_eq!(service.service().tag(), 15);
        let Request::GetNamedTypeAttributes(name) = &service else {
            return Err("named-type request decoded as another service".into());
        };
        assert_scope(name, scope)?;
        let encoded = codec::encode_request(
            invoke_id,
            &service,
            codec::Limits::default(),
            EncodeLimits::default(),
            &mut DecodeBudget::new(DecodeLimits::default())?,
        )?;
        assert_eq!(encoded.as_ref(), wire);
    }
    Ok(())
}

#[test]
fn independent_named_type_responses_preserve_aliases_and_direct_types() -> Result<(), Box<dyn Error>>
{
    for scope in ["vmd", "domain", "association", "unsigned"] {
        let wire = vector(&format!("response_{scope}"))?;
        let Pdu::Response { invoke_id, service } = codec::decode(
            &wire,
            codec::Limits::default(),
            &mut DecodeBudget::new(DecodeLimits::default())?,
        )?
        else {
            return Err("named-type vector is not a response".into());
        };
        assert_eq!(invoke_id, 7);
        assert_eq!(service.service().tag(), 15);
        let Response::GetNamedTypeAttributes {
            deletable,
            specification,
        } = service
        else {
            return Err("named-type response decoded as another service".into());
        };
        if scope == "unsigned" {
            assert!(deletable);
            assert_eq!(specification, TypeSpecification::Unsigned(32));
        } else {
            assert!(!deletable);
            let TypeSpecification::Named(name) = specification else {
                return Err("named-type alias was lost".into());
            };
            assert_scope(&name, scope)?;
        }
    }
    Ok(())
}

/// Exact scope participates in type identity even when the item identifier is equal.
fn assert_scope(name: &ObjectName<'_>, scope: &str) -> Result<(), Box<dyn Error>> {
    match (name, scope) {
        (ObjectName::Vmd(item), "vmd") | (ObjectName::Association(item), "association") => {
            assert_eq!(item.as_ref(), "UInt32");
        }
        (ObjectName::Domain { domain, item }, "domain") => {
            assert_eq!(domain.as_ref(), "PlantDomain");
            assert_eq!(item.as_ref(), "UInt32");
        }
        _ => return Err("named-type scope changed".into()),
    }
    Ok(())
}

#[test]
fn named_type_wire_rejects_missing_extra_or_wrapped_fields_and_enforces_identifier_bound(
) -> Result<(), Box<dyn Error>> {
    for wire in [
        "a106020107af0180",                 // Truncated BOOLEAN; no type.
        "a108020107af03800100",             // Missing type.
        "a10e020107af09800100860120800100", // Extra attribute.
        "a10d020107af08800100a203860120",   // Variable-attributes wrapper is invalid here.
        "a00d0201078f08800655496e743332",   // CHOICE requires a constructed service wrapper.
    ] {
        let bytes = wire
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| Ok(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?))
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
        assert!(codec::decode(
            &bytes,
            codec::Limits::default(),
            &mut DecodeBudget::new(DecodeLimits::default())?
        )
        .is_err());
    }
    assert!(codec::decode(
        &vector("request_vmd")?,
        codec::Limits {
            max_identifier_bytes: 5,
            ..codec::Limits::default()
        },
        &mut DecodeBudget::new(DecodeLimits::default())?,
    )
    .is_err());
    Ok(())
}
