//! Shared wire-schema generation for the development tool.

use ng_gateway_models::value::data_type::DataType;
use schemars::{generate::SchemaSettings, json_schema, JsonSchema, Schema, SchemaGenerator};
use serde_json::{json, Result as JsonResult, Value};
use std::{borrow::Cow, error::Error, fs, path::Path};

/// Describe all recursively representable `serde_json::Value` variants.
pub(super) struct JsonValue;

impl JsonSchema for JsonValue {
    fn schema_name() -> Cow<'static, str> {
        "JsonValue".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let value = generator.subschema_for::<Self>();
        json_schema!({
            "anyOf": [
                {"type": "null"},
                {"type": "boolean"},
                {"type": "number"},
                {"type": "string"},
                {"type": "array", "items": value},
                {"type": "object", "additionalProperties": value},
            ],
        })
    }
}

/// JSON numbers serve narrow fields. Wide limits are canonical decimal text.
pub(super) struct NumericBound;

impl JsonSchema for NumericBound {
    fn schema_name() -> Cow<'static, str> {
        "NumericBound".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"oneOf":[
            {"type":"number"},
            {"type":"string","pattern":"^(0|-?[1-9][0-9]{0,38})$"}
        ]})
    }
}

/// Canonical configured value type shared by point and action contracts.
pub(super) struct DataTypeCode;

impl JsonSchema for DataTypeCode {
    fn schema_name() -> Cow<'static, str> {
        "DataTypeCode".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let codes: Vec<_> = (0..=DataType::Int128 as i16)
            .filter(|&code| DataType::try_from(code).is_ok())
            .collect();
        schemars::json_schema!({"type": "integer", "enum": codes})
    }
}

/// Describe the exact wire type of an unsigned count.
pub(super) fn count_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "type": "string",
        "pattern": "^(0|[1-9][0-9]{0,19})$",
        "format": "gateway-uint64-decimal",
    })
}

/// Describe the canonical signed decimal form of a persisted byte length.
pub(super) fn size_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "type": "string",
        "pattern": "^(0|-?[1-9][0-9]{0,18})$",
        "format": "gateway-int64-decimal",
    })
}

/// Describe the UUID spellings accepted by the native Serde receiver.
pub(super) fn uuid_text_schema(_: &mut SchemaGenerator) -> Schema {
    let hyphenated = "[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}";
    json_schema!({
        "type": "string",
        "pattern": format!(r"^([0-9a-fA-F]{{32}}|{hyphenated}|\{{{hyphenated}\}}|[uU][rR][nN]:[uU][uU][iI][dD]:{hyphenated})$"),
    })
}

/// Describe an optional signed 32-bit filter decoded from a number or decimal text.
pub(super) fn numeric_filter_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "anyOf": [
            {"type": "string", "pattern": "^([+-]?[0-9]+)?$"},
            {"type": "integer", "minimum": i32::MIN, "maximum": i32::MAX},
            {"type": "null"},
        ],
    })
}

/// Describe the named JSON request in its deserialization direction.
pub(super) fn request<Request: JsonSchema>() -> JsonResult<Value> {
    let schema = SchemaSettings::draft2020_12()
        .for_deserialize()
        .into_generator()
        .into_root_schema_for::<Request>();
    serde_json::to_value(schema)
}

/// Generate each named root with its own Serde direction.
pub(super) fn roots<Request: JsonSchema, View: JsonSchema>() -> JsonResult<(Value, Value)> {
    let output = SchemaSettings::draft2020_12()
        .for_serialize()
        .into_generator()
        .into_root_schema_for::<View>();
    Ok((request::<Request>()?, serde_json::to_value(output)?))
}

/// Describe Serde's positional form alongside the named fields of a request.
pub(super) fn allow_positional(
    input: &mut Value,
    positions: &[&str],
    minimum: usize,
) -> Result<(), Box<dyn Error>> {
    let root = input
        .as_object_mut()
        .ok_or("request schema is not an object")?;
    let fields = root
        .get("properties")
        .ok_or("request schema has no fields")?;
    let prefix = positions
        .iter()
        .map(|name| {
            fields
                .get(name)
                .cloned()
                .ok_or("positional request field is missing")
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut named = root.clone();
    named.remove("$schema");
    named.remove("$defs");
    named.remove("title");
    root.retain(|name, _| matches!(name.as_str(), "$schema" | "$defs" | "title" | "description"));
    let mut alternatives = vec![Value::Object(named)];
    alternatives.extend((minimum..=positions.len()).map(|length| {
        let mut tuple = json!({
            "type": "array", "items": false,
            "minItems": length, "maxItems": length,
        });
        if length > 0 {
            tuple["prefixItems"] = json!(prefix[..length]);
        }
        tuple
    }));
    root.insert("oneOf".into(), Value::Array(alternatives));
    Ok(())
}

/// Preserve both directional schemas and a payload from the Rust serializer.
pub(super) fn write(
    directory: &Path,
    input: &Value,
    output: &Value,
    response: &Value,
) -> Result<(), Box<dyn Error>> {
    fs::create_dir(directory)?;
    for (name, value) in [
        ("input.schema.json", input),
        ("output.schema.json", output),
        ("response.json", response),
    ] {
        fs::write(directory.join(name), serde_json::to_vec_pretty(value)?)?;
    }
    Ok(())
}

/// Named Method arguments are distinct from per-parameter write bindings.
pub(super) fn action_target(generator: &mut SchemaGenerator) -> Schema {
    let scalar = generator.subschema_for::<DataTypeCode>();
    let argument = json!({"type":"object","additionalProperties":false,
        "required":["name","type_id","data_type","value_rank","dimensions","optional"],
        "properties":{"name":{"type":"string"},"type_id":{"type":"string"},"data_type":{"anyOf":[scalar,{"type":"null"}]},
        "value_rank":{"type":"integer"},"dimensions":{"type":"array","items":{"type":"integer","minimum":0}},"optional":{"type":"boolean"}}});
    let definition = json!({"oneOf":[
        {"type":"object","additionalProperties":false,"required":["kind","data_type"],
            "properties":{"kind":{"const":"scalar"},"data_type":scalar}},
        {"type":"object","additionalProperties":false,"required":["kind","literals"],
            "properties":{"kind":{"const":"enumeration"},"literals":{"type":"array","items":{"type":"object","additionalProperties":false,
            "required":["name","value"],"properties":{"name":{"type":"string"},"value":{"type":"integer"}}}}}},
        {"type":"object","additionalProperties":false,"required":["kind","encoding_id","optional_fields","fields"],
            "properties":{"kind":{"const":"structure"},"encoding_id":{"type":"string"},"optional_fields":{"type":"boolean"},
                "fields":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["field","max_string_length"],
                    "properties":{"field":argument,"max_string_length":{"type":"integer","minimum":0}}}}}}
    ]});
    let dependency = json!({"type":"object","additionalProperties":false,"required":["type_id","base_type_id","name","definition"],
        "properties":{"type_id":{"type":"string"},"base_type_id":{"type":"string"},"name":{"type":"string"},"definition":definition}});
    let default_input = json!({"type":"object","additionalProperties":false,"required":["name","value"],
        "properties":{"name":{"type":"string"},"value":generator.subschema_for::<JsonValue>()}});
    json_schema!({"oneOf":[
        {"type":"object","additionalProperties":false,"required":["kind"],"properties":{"kind":{"const":"parameters"}}},
        {"type":"object","additionalProperties":false,"required":["kind","signature","effect","output_limit"],
        "properties":{"kind":{"const":"opcua_method"},"output_limit":{"type":"integer","minimum":1},
            "effect":{"oneOf":[{"type":"object","additionalProperties":false,"required":["kind"],"properties":{"kind":{"const":"authority"}}},
            {"type":"object","additionalProperties":false,"required":["kind","nodes"],"properties":{"kind":{"const":"nodes"},"nodes":{"type":"array","items":{"type":"string"},"minItems":1,"uniqueItems":true}}}]},
            "signature":{"type":"object","additionalProperties":false,"required":["server_uri","object_id","method_id","declaration","inputs","outputs","types","defaults"],
               "properties":{"server_uri":{"type":"string"},"object_id":{"type":"string"},"method_id":{"type":"string"},"declaration":{"type":"string"},
                "types":{"type":"array","items":dependency},"defaults":{"type":"array","items":default_input},"inputs":{"type":"array","items":argument},"outputs":{"type":"array","items":argument}}}
        }}
    ]})
}
