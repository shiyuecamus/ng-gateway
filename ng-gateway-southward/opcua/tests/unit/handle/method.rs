//! Check the complete response emitted by the native Method classifier.

use super::{classify, completion_bound, validate};
use ng_gateway_models::{
    control::method::{Argument, Definition, Dependency, Effect, Member, Method, MethodBinding},
    value::data_type::DataType,
};
use opcua_types::{
    array::{values::Values, Array},
    CallMethodResult, StatusCode, Variant,
};
use serde_json::{json, Value};
use std::error::Error;

fn method(rank: i32, dimensions: Vec<u32>) -> MethodBinding {
    MethodBinding {
        signature: Method {
            server_uri: "urn:example:cell".into(),
            object_id: "nsu=urn:example:cell;i=1".into(),
            declaration: "nsu=urn:example:cell;i=2".into(),
            method_id: "nsu=urn:example:cell;i=3".into(),
            inputs: vec![],
            outputs: vec![Argument {
                name: "reading".into(),
                type_id: "i=6".into(),
                data_type: Some(DataType::Int32),
                value_rank: rank,
                dimensions,
                optional: false,
            }],
            types: vec![],
            defaults: vec![],
        },
        effect: Effect::Authority,
        output_limit: 1024,
    }
}

// Count real JSON values independently of the host's streaming probe.
fn shape(value: &Value) -> (usize, usize) {
    let visit = |(nodes, depth): (usize, usize), child| {
        let (count, height) = shape(child);
        (nodes + count, depth.max(height + 1))
    };
    match value {
        Value::Object(fields) => fields.values().fold((1, 1), visit),
        Value::Array(items) => items.iter().fold((1, 1), visit),
        _ => (1, 1),
    }
}

#[test]
fn method_preflight_covers_actual_matrix_nodes_and_depth() -> Result<(), Box<dyn Error>> {
    let binding = method(2, vec![20, 20]);
    validate(&binding)?;
    let matrix = Array::try_from((Values::Int32(vec![0; 400]), vec![20, 20]))?;
    let output = CallMethodResult {
        status_code: StatusCode::Good,
        output_arguments: Some(vec![Variant::Array(Box::new(matrix))]),
        ..Default::default()
    };
    let actual = json!({"driverCompletion":classify(None, &binding, 0, u32::MAX, &output)?});
    let bound = completion_bound(&binding, 0)?;
    assert_eq!(
        actual["driverCompletion"]["response"]["outputs"][0]["value"]["dimensions"],
        json!([20, 20])
    );
    assert!(serde_json::to_vec(&actual)?.len() <= serde_json::to_vec(&bound)?.len());
    let (nodes, depth) = shape(&actual);
    let (admitted_nodes, admitted_depth) = shape(&bound);
    assert!(
        admitted_nodes >= nodes && admitted_depth >= depth,
        "admitted ({admitted_nodes}, {admitted_depth}) vs actual ({nodes}, {depth})"
    );
    Ok(())
}

#[test]
fn response_bound_respects_declared_ranks_and_saturates_at_the_wire_limit(
) -> Result<(), Box<dyn Error>> {
    for (rank, dims, expected) in [
        (-1, vec![], (6, 4)),
        (-3, vec![], (513, 5)),
        (-2, vec![], (513, 6)),
        (0, vec![], (513, 6)),
        (1, vec![3], (9, 5)),
        (2, vec![2, 3], (16, 6)),
        (16, vec![u32::MAX; 16], (513, 6)),
    ] {
        let mut binding = method(rank, dims);
        binding.output_limit = 1025;
        validate(&binding)?;
        let bound = completion_bound(&binding, 0)?;
        let response = &bound["driverCompletion"]["response"];
        assert_eq!(shape(response), expected, "rank {rank}");
        assert_eq!(serde_json::to_vec(response)?.len(), 1027);
    }
    let mut binding = method(-1, vec![]);
    binding.signature.outputs.clear();
    let bound = completion_bound(&binding, 0)?;
    assert_eq!(shape(&bound["driverCompletion"]["response"]), (2, 2));
    for limit in [0, 63, 65537, u32::MAX] {
        binding.output_limit = limit;
        assert!(validate(&binding).is_err());
        assert!(completion_bound(&binding, 0).is_err());
    }
    Ok(())
}

#[test]
fn shared_optional_record_bounds_scalar_and_vector_separately() -> Result<(), Box<dyn Error>> {
    let mut binding = method(1, vec![3]);
    binding.signature.outputs[0].optional = true;
    let record = Argument {
        name: "one".into(),
        type_id: "nsu=urn:example:cell;i=4".into(),
        data_type: None,
        value_rank: -1,
        dimensions: vec![],
        optional: false,
    };
    binding.signature.types.push(Dependency {
        type_id: record.type_id.clone(),
        name: "sample".into(),
        base_type_id: "i=22".into(),
        definition: Definition::Structure {
            encoding_id: "nsu=urn:example:cell;i=5".into(),
            optional_fields: true,
            fields: vec![Member {
                field: binding.signature.outputs.remove(0),
                max_string_length: 0,
            }],
        },
    });
    binding.signature.outputs = vec![
        record.clone(),
        Argument {
            name: "many".into(),
            value_rank: 1,
            dimensions: vec![2],
            ..record
        },
    ];
    validate(&binding)?;
    let full = json!({"reading": [1, 2, 3]});
    let expected = json!({"outputs":[
        {"name":"one","type_id":"nsu=urn:example:cell;i=4","value":full},
        {"name":"many","type_id":"nsu=urn:example:cell;i=4","value":[full,full]}
    ]});
    let bound = completion_bound(&binding, 0)?;
    assert_eq!(
        shape(&bound["driverCompletion"]["response"]),
        shape(&expected)
    );
    Ok(())
}
