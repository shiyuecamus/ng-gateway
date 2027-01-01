//! Arbitrary-precision inputs must reach the real Method codec without a
//! preliminary JSON-to-f64 conversion. The numbers below are wire literals.

use super::{parse, scalar};
use ng_gateway_models::{
    control::method::{Argument, Definition, Dependency, Member},
    value::data_type::DataType,
};
use opcua_types::Variant;
use serde_json::Value;
use std::error::Error;

fn field(kind: DataType, rank: i32) -> Argument {
    Argument {
        name: "reading".into(),
        type_id: "i=10".into(),
        data_type: Some(kind),
        value_rank: rank,
        dimensions: vec![],
        optional: false,
    }
}

#[test]
fn method_number_tokens_cover_scalar_array_matrix_and_nested_fields() -> Result<(), Box<dyn Error>>
{
    let mut mismatches = Vec::new();
    for (kind, specimens) in [
        (
            DataType::Float32,
            &[
                ("0.1", true),
                ("0.5", true),
                ("16777216.0", true),
                ("-0.0", true),
                ("0.100000001490116119384765625", true),
                ("1e-500", false),
                ("1.00000000000000001", false),
                ("0.10000000000000001", false),
                ("16777217.0", false),
                ("-1e-50", false),
                ("1.6777217e7", false),
            ][..],
        ),
        (
            DataType::Float64,
            &[
                ("9007199254740992", true),
                ("9007199254740992.0", true),
                ("9007199254740993.0", false),
                ("1e-500", false),
                ("1.00000000000000001", false),
                ("0.1", true),
                ("-0.0", true),
            ][..],
        ),
        (
            DataType::Int32,
            &[
                ("1.00000000000000001", false),
                ("1.0", true),
                ("100e-2", true),
                ("1e-500", false),
                ("2147483648", false),
            ][..],
        ),
    ] {
        let input = field(kind, -1);
        let types = [Dependency {
            type_id: "custom".into(),
            base_type_id: "i=22".into(),
            name: "nested".into(),
            definition: Definition::Structure {
                encoding_id: "i=999".into(),
                optional_fields: false,
                fields: vec![Member {
                    field: input.clone(),
                    max_string_length: 0,
                }],
            },
        }];
        let nested = Argument {
            type_id: "custom".into(),
            data_type: None,
            ..input.clone()
        };
        for &(raw, ok) in specimens {
            let mut results = Vec::new();
            for (arg, json) in [
                (input.clone(), raw.to_owned()),
                (field(kind, 1), format!("[{raw}]")),
                (
                    field(kind, 2),
                    format!(r#"{{"dimensions":[1,1],"values":[{raw}]}}"#),
                ),
                (nested.clone(), format!(r#"{{"reading":{raw}}}"#)),
            ] {
                let value = serde_json::from_str::<Value>(&json)?;
                results.push(parse(&types, &arg, &value).is_ok());
            }
            if results != [ok; 4] {
                mismatches.push((kind, raw, results));
            }
        }
    }
    assert!(mismatches.is_empty());
    let zero = serde_json::from_str("-0.0")?;
    assert!(
        matches!(scalar(DataType::Float32,&zero)?,Variant::Float(x) if x.is_sign_negative() && x==0.0)
    );
    assert!(
        matches!(scalar(DataType::Float64,&zero)?,Variant::Double(x) if x.is_sign_negative() && x==0.0)
    );
    Ok(())
}
