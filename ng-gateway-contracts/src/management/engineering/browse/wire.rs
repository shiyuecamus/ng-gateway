//! Independently check the named and positional browse wire and its admitted view schema.

use super::{
    declaration::{
        AccessEntryView, AccessSelectionView, AlternateAccessView, AlternateSchema as Alternate,
        ArrayDimensionView, CountReferenceView, CountResolutionView, DataDeclarationView,
        ObjectNameView, ObservedProjectionView, VariableView,
    },
    location::{BrowseComponent, BrowseLocation, BrowseRequest},
    BrowseDeclarationView, BrowseNodeView, BrowsePageView,
};
use crate::management::{channel::Sha256Digest, schema};
use serde_json::json;
use std::{env, error::Error, path::Path};

type InputLocation = BrowseLocation<String, Vec<BrowseComponent<String, Vec<u32>>>>;
type Input = BrowseRequest<InputLocation>;
type Components<'a> = Vec<BrowseComponent<&'a str, &'a [u32]>>;
type Location<'a> = BrowseLocation<&'a str, Components<'a>>;
type Dimensions<'a> = Vec<ArrayDimensionView<'a>>;
type Projections<'a> = Vec<ObservedProjectionView<'a, Dimensions<'a>>>;
type Declaration<'a> =
    BrowseDeclarationView<'a, Components<'a>, Projections<'a>, Dimensions<'a>, Alternate<'a>>;
type Page<'a> =
    BrowsePageView<Location<'a>, Vec<BrowseNodeView<'a, Declaration<'a>, Location<'a>>>>;

#[test]
fn browse_matches_wire() -> Result<(), Box<dyn Error>> {
    let location = json!({
        "kind":"data","server":0,"domain":"MeterLD0","logical_node":"GGIO1",
        "path":[{"name":"Sample","indices":[0]}],
    });
    let named = json!({"location":location,"offset":0,"limit":1});
    let tuple = json!([location, 0, 1]);
    for vector in [named, tuple] {
        let input: Input = serde_json::from_value(vector)?;
        let BrowseLocation::Data {
            logical_node, path, ..
        } = input.location
        else {
            return Err("expected a data location".into());
        };
        assert_eq!(logical_node, "GGIO1");
        assert_eq!(path[0].indices, [0]);
    }
    for vector in [
        json!({"location":{"kind":"access_points","server":0,"future":true},"offset":0,"limit":1}),
        json!({"location":{"kind":"accessPoints","server":0},"offset":0,"limit":1}),
        json!({"location":{"kind":"logical_nodes","server":0,"domain":"Meter","logicalNode":"GGIO1"},"offset":0,"limit":1}),
    ] {
        assert!(serde_json::from_value::<Input>(vector).is_err());
    }
    let data: Page<'_> = BrowsePageView {
        digest: Sha256Digest([0xa1; 32]),
        location: BrowseLocation::Data {
            server: 0,
            domain: "MeterLD0",
            logical_node: "GGIO1",
            path: vec![],
        },
        total: 1,
        offset: 0,
        nodes: vec![BrowseNodeView {
            name: "Sample",
            child_count: Some(3),
            target: Some(BrowseLocation::Data {
                server: 0,
                domain: "MeterLD0",
                logical_node: "GGIO1",
                path: vec![BrowseComponent {
                    name: "Sample",
                    indices: &[],
                }],
            }),
            declaration: BrowseDeclarationView::Data {
                domain: "MeterLD0",
                path: vec![BrowseComponent {
                    name: "Sample",
                    indices: &[],
                }],
                functional_constraint: Some("MX"),
                functional_constraints: &[],
                definition: DataDeclarationView::Structure,
                array_dimensions: vec![ArrayDimensionView {
                    count: Some(3),
                    packed: None,
                    count_reference: Some(CountReferenceView {
                        name: "numOfSamples",
                        resolution: CountResolutionView::InstanceOverride,
                        value_kind: Some("RO"),
                    }),
                }],
                projections: vec![ObservedProjectionView {
                    functional_constraint: "MX",
                    array_dimensions: vec![],
                    structure_packed: Some(false),
                    component_count: 600,
                }],
                indices: &[],
            },
        }],
    };
    let members: Page<'_> = BrowsePageView {
        digest: Sha256Digest([0xa1; 32]),
        location: BrowseLocation::DataSetMembers {
            server: 0,
            domain: "MeterLD0",
            logical_node: "LLN0",
            data_set: "Measures",
        },
        total: 1,
        offset: 0,
        nodes: vec![BrowseNodeView {
            name: "1",
            child_count: None,
            target: None,
            declaration: BrowseDeclarationView::DataSetMember {
                member_index: 0,
                variable: VariableView {
                    name: ObjectNameView::Domain {
                        domain: "MeterLD0",
                        item: "GGIO1$MX$Sample",
                    },
                    alternate_access: Some(Alternate(AlternateAccessView {
                        entries: vec![AccessEntryView {
                            component_name: None,
                            selection: AccessSelectionView::IndexRange {
                                low_index: 0,
                                count: 3,
                            },
                            nested: Some(Alternate(AlternateAccessView {
                                entries: vec![AccessEntryView {
                                    component_name: None,
                                    selection: AccessSelectionView::Component { name: "f" },
                                    nested: None,
                                }],
                            })),
                        }],
                    })),
                },
            },
        }],
    };
    let data = serde_json::to_value(data)?;
    let members = serde_json::to_value(members)?;
    let declaration = &data["nodes"][0]["declaration"];
    assert_eq!(
        declaration["array_dimensions"][0]["count_reference"]["resolution"],
        "instance_override"
    );
    assert_eq!(declaration["projections"][0]["component_count"], 600);
    assert!(declaration["projections"][0].get("child_order").is_none());
    assert_eq!(
        members["nodes"][0]["declaration"]["variable"]["alternate_access"]["entries"][0]
            ["selection"]["kind"],
        "index_range"
    );
    let (mut input, mut output) = schema::roots::<Input, Page<'_>>()?;
    let component = input
        .pointer_mut("/$defs/BrowseComponent")
        .ok_or("path component schema")?;
    schema::allow_positional(component, &["name", "indices"], 2)?;
    schema::allow_positional(&mut input, &["location", "offset", "limit"], 3)?;
    input["title"] = json!("EngineeringBrowseRequest");
    output["title"] = json!("EngineeringBrowseView");
    if let Some(path) = env::var_os("NG_GATEWAY_ENGINEERING_BROWSE_SCHEMA_OUTPUT") {
        schema::write(Path::new(&path), &input, &output, &json!([data, members]))?;
    }
    Ok(())
}
