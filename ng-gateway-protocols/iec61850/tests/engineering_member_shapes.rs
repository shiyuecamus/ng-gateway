//! Complete ordered subscription types must come from actual, FC-specific evidence.

use ng_proto_iec61850::{
    engineering::{
        observation::{Fcd, Input, Limits as ObservationLimits, ObservedDataSet},
        work::Work,
        FunctionalConstraint, Model,
    },
    mms::{
        alternate::{AlternateAccess, Entry, Selection},
        codec::{ObjectName, TypeComponent, TypeSpecification, VariableDefinition},
        model::{Limits, Shape},
    },
};
use std::{borrow::Cow, error::Error};

/// Explicit complete wire-order evidence; semantic unions may have another order.
fn structure<const N: usize>(
    names: [(&str, TypeSpecification<'static>); N],
) -> TypeSpecification<'static> {
    TypeSpecification::Structure {
        packed: false,
        components: names
            .into_iter()
            .map(|(name, specification)| TypeComponent {
                name: Some(Cow::Owned(name.into())),
                specification,
            })
            .collect(),
    }
}

/// One MMS member retains its actual FC and zero-based access tree.
fn member(
    item: &str,
    alternate_access: Option<AlternateAccess<'static>>,
) -> VariableDefinition<'static> {
    VariableDefinition {
        name: ObjectName::Domain {
            domain: Cow::Borrowed("Plant"),
            item: Cow::Owned(item.into()),
        },
        alternate_access,
    }
}

/// Compile one immutable observation with two independently ordered FC projections.
fn model(
    st: &TypeSpecification<'_>,
    mx: &TypeSpecification<'_>,
    members: &[VariableDefinition<'_>],
) -> Result<Model, Box<dyn Error>> {
    let fcds = [
        Fcd {
            read: None,
            domain: "Plant",
            logical_node: "GGIO1",
            object: "Ind",
            functional_constraint: FunctionalConstraint::St,
            specification: st,
        },
        Fcd {
            read: None,
            domain: "Plant",
            logical_node: "GGIO1",
            object: "Ind",
            functional_constraint: FunctionalConstraint::Mx,
            specification: mx,
        },
    ];
    let sets = [ObservedDataSet {
        domain: "Plant",
        logical_node: "GGIO1",
        name: "events",
        deletable: false,
        members,
    }];
    Ok(Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &[],
            domains: &["Plant"],
            fcds: &fcds,
            data_sets: &sets,
            reports: &[],
        },
        ObservationLimits::default(),
    )?)
}

/// Bound both temporary closure work and retained member descriptions.
fn limits() -> Limits {
    Limits {
        max_depth: 12,
        max_array_elements: 4096,
        max_bytes: 1024 * 1024,
    }
}

#[test]
fn complete_member_shapes_preserve_repetition_and_each_fc_wire_order() -> Result<(), Box<dyn Error>>
{
    let st = structure([
        ("stVal", TypeSpecification::Boolean),
        ("q", TypeSpecification::BitString(14)),
        ("t", TypeSpecification::UtcTime),
    ]);
    let mx = structure([
        ("t", TypeSpecification::UtcTime),
        ("mag", TypeSpecification::Integer(32)),
        ("q", TypeSpecification::BitString(14)),
    ]);
    let members = [
        member("GGIO1$MX$Ind", None),
        member("GGIO1$ST$Ind", None),
        member("GGIO1$ST$Ind", None),
    ];
    let model = model(&st, &mx, &members)?;
    let server = &model.servers()[0];
    let set = &server
        .device("Plant")
        .ok_or("device")?
        .node("GGIO1")
        .ok_or("node")?
        .data_sets[0];
    let mut charged = 0;
    let shapes = set.compile_member_shapes(
        server,
        limits(),
        &mut charged,
        &mut Work::new(100_000, &mut || Ok(()))?,
    )?;
    assert_eq!(shapes.len(), 3);
    assert_eq!(shapes[1], shapes[2]);
    let Shape::Structure(fields) = &shapes[0] else {
        return Err("MX structure lost".into());
    };
    assert_eq!(
        fields
            .iter()
            .map(|(name, _)| name.as_deref())
            .collect::<Vec<_>>(),
        [Some("t"), Some("mag"), Some("q")]
    );
    assert!(charged > 0);
    Ok(())
}

#[test]
fn complete_member_shapes_select_every_anonymous_axis_without_unrolling(
) -> Result<(), Box<dyn Error>> {
    let st = TypeSpecification::Array {
        packed: false,
        elements: 2,
        element: Box::new(TypeSpecification::Array {
            packed: false,
            elements: 3,
            element: Box::new(structure([("stVal", TypeSpecification::Boolean)])),
        }),
    };
    let access = AlternateAccess {
        entries: vec![Entry {
            component_name: None,
            selection: Selection::Index(0),
            nested: Some(AlternateAccess {
                entries: vec![Entry {
                    component_name: None,
                    selection: Selection::Index(2),
                    nested: Some(AlternateAccess {
                        entries: vec![Entry {
                            component_name: None,
                            selection: Selection::Component(Cow::Borrowed("stVal")),
                            nested: None,
                        }],
                    }),
                }],
            }),
        }],
    };
    let members = [member("GGIO1$ST$Ind", Some(access))];
    let mx = TypeSpecification::Array {
        packed: false,
        elements: 2,
        element: Box::new(TypeSpecification::Array {
            packed: false,
            elements: 3,
            element: Box::new(structure([("mag", TypeSpecification::Integer(32))])),
        }),
    };
    let model = model(&st, &mx, &members)?;
    let server = &model.servers()[0];
    let set = &server.logical_devices[0].logical_nodes[0].data_sets[0];
    assert_eq!(
        set.compile_member_shapes(
            server,
            limits(),
            &mut 0,
            &mut Work::new(100_000, &mut || Ok(()))?
        )?,
        [Shape::Boolean]
    );
    Ok(())
}

#[test]
fn complete_member_shapes_cannot_ignore_an_unsupported_unselected_sibling(
) -> Result<(), Box<dyn Error>> {
    let st = structure([
        ("stVal", TypeSpecification::Boolean),
        ("unselected", TypeSpecification::GeneralizedTime),
    ]);
    let mx = structure([("mag", TypeSpecification::Integer(32))]);
    let members = [member("GGIO1$ST$Ind$stVal", None)];
    let model = model(&st, &mx, &members)?;
    let server = &model.servers()[0];
    assert!(server.logical_devices[0].logical_nodes[0].data_sets[0]
        .compile_member_shapes(
            server,
            limits(),
            &mut 0,
            &mut Work::new(100_000, &mut || Ok(()))?
        )
        .is_err());
    Ok(())
}

#[test]
fn complete_member_shapes_reject_packed_or_missing_type_evidence() -> Result<(), Box<dyn Error>> {
    let mut st = structure([("stVal", TypeSpecification::Boolean)]);
    if let TypeSpecification::Structure { packed, .. } = &mut st {
        *packed = true;
    }
    let mx = structure([("mag", TypeSpecification::Integer(32))]);
    for members in [
        [member("GGIO1$ST$Ind", None)],
        [member("GGIO1$ST$Missing", None)],
    ] {
        let model = model(&st, &mx, &members)?;
        let server = &model.servers()[0];
        assert!(server.logical_devices[0].logical_nodes[0].data_sets[0]
            .compile_member_shapes(
                server,
                limits(),
                &mut 0,
                &mut Work::new(100_000, &mut || Ok(()))?
            )
            .is_err());
    }
    Ok(())
}

#[test]
fn complete_member_shapes_enforce_cumulative_bytes_and_depth() -> Result<(), Box<dyn Error>> {
    let st = structure([("stVal", TypeSpecification::Boolean)]);
    let mx = structure([("mag", TypeSpecification::Integer(32))]);
    let members = [member("GGIO1$ST$Ind", None), member("GGIO1$ST$Ind", None)];
    let model = model(&st, &mx, &members)?;
    let server = &model.servers()[0];
    let set = &server.logical_devices[0].logical_nodes[0].data_sets[0];
    assert!(set
        .compile_member_shapes(
            server,
            Limits {
                max_depth: 0,
                ..limits()
            },
            &mut 0,
            &mut Work::new(100_000, &mut || Ok(()))?
        )
        .is_err());
    assert!(set
        .compile_member_shapes(
            server,
            Limits {
                max_bytes: 1,
                ..limits()
            },
            &mut 0,
            &mut Work::new(100_000, &mut || Ok(()))?
        )
        .is_err());
    Ok(())
}

/// An SCL template is a declaration, even when all primitive bTypes are recognizable.
#[test]
fn complete_member_shapes_reject_declaration_only_as_observed_wire_evidence(
) -> Result<(), Box<dyn Error>> {
    let model = ng_proto_iec61850::scl::Document::parse(
        include_bytes!("fixtures/scl/engineering.scd"),
        ng_proto_iec61850::scl::Limits::default(),
    )?
    .compile()?;
    let server = &model.servers()[0];
    let set = &server.logical_devices[0].logical_nodes[0].data_sets[0];
    assert!(set
        .compile_member_shapes(
            server,
            limits(),
            &mut 0,
            &mut Work::new(100_000, &mut || Ok(()))?
        )
        .is_err());
    Ok(())
}
