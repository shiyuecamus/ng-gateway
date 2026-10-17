//! Native source bindings retain FC, array indices and explicit semantic relationships.
use ng_proto_iec61850::{
    engineering::{
        selection::{Error, FieldPath, ReadBinding, Step},
        DataSetMember, PathComponent,
    },
    mms::{
        alternate::{AlternateAccess, Entry, Selection},
        codec::{ObjectName, VariableDefinition},
    },
    scl::{Document, Limits},
};
use std::{borrow::Cow, error::Error as StdError};

const SOURCE: &str = include_str!("fixtures/scl/engineering.scd");
fn path(parts: &[(&str, Option<u32>)]) -> Vec<PathComponent> {
    parts
        .iter()
        .map(|(name, index)| PathComponent {
            name: (*name).into(),
            indices: index.iter().copied().collect(),
        })
        .collect()
}
fn target(path: &[PathComponent]) -> FieldPath<'_> {
    FieldPath {
        domain: "PlantDomain",
        logical_node: "GGIO1",
        functional_constraint: None,
        path,
    }
}

#[test]
fn effective_domain_is_the_only_selection_identity_and_declaration_stays_separate(
) -> Result<(), Box<dyn StdError>> {
    let model = Document::parse(SOURCE.as_bytes(), Limits::default())?.compile()?;
    let server = &model.servers()[0];
    assert!(server.device("LD0").is_none());
    let device = server
        .device("PlantDomain")
        .ok_or("missing effective domain")?;
    assert_eq!(device.declared_instance.as_deref(), Some("LD0"));
    let node = device.node("GGIO1").ok_or("missing LN")?;
    assert_eq!(node.declared_class.as_deref(), Some("GGIO"));
    let value = path(&[("Ind", None), ("stVal", None)]);
    assert!(server.resolve(target(&value)).is_ok());
    assert!(matches!(
        server.resolve(FieldPath {
            domain: "LD0",
            logical_node: "GGIO1",
            functional_constraint: None,
            path: &value
        }),
        Err(Error::Missing)
    ));
    Ok(())
}

#[test]
fn explicit_value_quality_time_and_array_zero_bind_without_values_or_guessing(
) -> Result<(), Box<dyn StdError>> {
    let model = Document::parse(SOURCE.as_bytes(), Limits::default())?.compile()?;
    let server = &model.servers()[0];
    let value = path(&[("Ind", None), ("stVal", None)]);
    let quality = path(&[("Ind", None), ("q", None)]);
    let time = path(&[("Ind", None), ("t", None)]);
    let binding = ReadBinding::new(
        server,
        target(&value),
        Some(target(&quality)),
        Some(target(&time)),
    )?;
    assert_eq!(binding.value.device.domain.as_ref(), "PlantDomain");
    assert_eq!(
        binding.value.steps().collect::<Vec<_>>(),
        [Step::Component("stVal")]
    );
    let array = path(&[("Vector", None), ("mag", Some(0)), ("f", None)]);
    let selected = ReadBinding::new(server, target(&array), None, None)?;
    assert_eq!(
        selected.value.steps().collect::<Vec<_>>(),
        [Step::Component("mag"), Step::Index(0), Step::Component("f")]
    );
    assert!(selected.quality.is_none());
    Ok(())
}

#[test]
fn different_fcd_wrong_companion_type_and_ambiguous_array_are_rejected(
) -> Result<(), Box<dyn StdError>> {
    let model = Document::parse(SOURCE.as_bytes(), Limits::default())?.compile()?;
    let server = &model.servers()[0];
    let value = path(&[("Ind", None), ("stVal", None)]);
    let other = path(&[("Vector", None), ("mag", Some(0)), ("f", None)]);
    assert!(matches!(
        ReadBinding::new(server, target(&value), Some(target(&other)), None),
        Err(Error::FieldRelationship)
    ));
    assert!(matches!(
        ReadBinding::new(server, target(&value), Some(target(&value)), None),
        Err(Error::FieldType)
    ));
    let unindexed = path(&[("Vector", None), ("mag", None), ("f", None)]);
    assert!(matches!(
        server.resolve(target(&unindexed)),
        Err(Error::WholeArray)
    ));
    let scalar_index = path(&[("Ind", None), ("stVal", Some(0))]);
    assert!(matches!(
        server.resolve(target(&scalar_index)),
        Err(Error::Index)
    ));
    let out_of_range = path(&[("Vector", None), ("mag", Some(3)), ("f", None)]);
    assert!(matches!(
        server.resolve(target(&out_of_range)),
        Err(Error::Index)
    ));
    Ok(())
}

#[test]
fn member_normalization_retains_repetitions_fcd_and_concrete_alternate_access(
) -> Result<(), Box<dyn StdError>> {
    let model = Document::parse(SOURCE.as_bytes(), Limits::default())?.compile()?;
    let members = &model.servers()[0].logical_devices[0].logical_nodes[0].data_sets[0].members;
    let first = members[1].binding()?;
    let second = members[2].binding()?;
    assert_eq!(first.to_string(), second.to_string());
    let indexed = members[3].binding()?;
    assert_eq!(indexed.item, "GGIO1$MX$Vector$mag");
    assert_eq!(indexed.selection, [Step::Index(1), Step::Component("f")]);
    assert_eq!(indexed.to_string(), "PlantDomain/GGIO1$MX$Vector$mag(1)$f");
    let fcd = members[4].binding()?;
    assert_eq!(fcd.item, "GGIO1$ST$Ind");
    assert!(fcd.selection.is_empty());
    Ok(())
}

#[test]
fn native_member_ancestry_matches_owner_constraint_and_concrete_array_selection(
) -> Result<(), Box<dyn StdError>> {
    let model = Document::parse(SOURCE.as_bytes(), Limits::default())?.compile()?;
    let server = &model.servers()[0];
    let members = &server.logical_devices[0].logical_nodes[0].data_sets[0].members;
    let selected = path(&[("Vector", None), ("mag", Some(1)), ("f", None)]);
    let other = path(&[("Vector", None), ("mag", Some(0)), ("f", None)]);
    assert!(members[3]
        .binding()?
        .contains(&server.resolve(target(&selected))?)?);
    assert!(!members[3]
        .binding()?
        .contains(&server.resolve(target(&other))?)?);
    let status = path(&[("Ind", None), ("stVal", None)]);
    let quality = path(&[("Ind", None), ("q", None)]);
    assert!(members[4]
        .binding()?
        .contains(&server.resolve(target(&status))?)?);
    assert!(members[4]
        .binding()?
        .contains(&server.resolve(target(&quality))?)?);
    assert!(!members[0]
        .binding()?
        .contains(&server.resolve(target(&status))?)?);
    Ok(())
}

#[test]
fn native_aggregate_range_and_named_output_are_retained_and_never_projected_as_scalar_paths() {
    for (selection, component_name, second) in [
        (
            Selection::IndexRange {
                low_index: 0,
                count: 2,
            },
            None,
            false,
        ),
        (Selection::AllElements, None, false),
        (Selection::Index(0), Some(Cow::Borrowed("output")), false),
        (Selection::Index(0), None, true),
    ] {
        let mut entries = vec![Entry {
            selection: selection.clone(),
            component_name: component_name.clone(),
            nested: None,
        }];
        if second {
            entries.push(Entry {
                selection: Selection::Index(1),
                component_name: None,
                nested: None,
            });
        }
        let member = DataSetMember {
            variable: VariableDefinition {
                name: ObjectName::Domain {
                    domain: Cow::Borrowed("PlantDomain"),
                    item: Cow::Borrowed("GGIO1$MX$Vector$mag"),
                },
                alternate_access: Some(AlternateAccess { entries }),
            },
        };
        assert!(matches!(member.binding(), Err(Error::MemberAccess)));
        let actual = member
            .variable
            .alternate_access
            .as_ref()
            .map(|access| &access.entries);
        assert_eq!(
            actual.map(|entries| &entries[0].selection),
            Some(&selection)
        );
        assert_eq!(
            actual.map(|entries| &entries[0].component_name),
            Some(&component_name)
        );
        assert_eq!(actual.map(Vec::len), Some(if second { 2 } else { 1 }));
    }
}
