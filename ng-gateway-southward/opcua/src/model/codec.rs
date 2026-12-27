//! Lossless scalar, array and matrix values at the Method boundary.

use super::{
    invalid,
    schema::{Schema, MAX_DEPTH},
    validation::definition,
};
use crate::{node_ref::OpcUaNodeRef, value_codec::OpcUaCodec};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::{DateTime, SecondsFormat, Utc};
use ng_gateway_models::{
    control::method::{Argument, Definition, Dependency, Member},
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::error::{DriverError, DriverResult};
use opcua_types::{
    admission::{cloning::AdmittedClone, DecodeScope},
    array::{values::Values, Array},
    custom::DynamicStructure,
    extension_object::ExtensionObject,
    type_loader::ByteStringBody,
    ByteString, UAString, Variant,
};
use serde_json::{json, Value};

fn shape(arg: &Argument, dimensions: &[u32]) -> DriverResult<()> {
    let rank = dimensions.len();
    let valid = match arg.value_rank {
        -3 => rank <= 1,
        -2 => true,
        -1 => rank == 0,
        0 => rank > 0,
        n => usize::try_from(n) == Ok(rank),
    };
    if !valid
        || rank > 16
        || (rank > 1 && dimensions.contains(&0))
        || dimensions
            .iter()
            .zip(&arg.dimensions)
            .any(|(n, max)| *max != 0 && n > max)
    {
        return Err(invalid(
            "method argument rank or dimensions do not match the signature",
        ));
    }
    Ok(())
}

fn scalar(kind: DataType, value: &Value) -> DriverResult<Variant> {
    let wrong = || invalid("the supplied method scalar is not losslessly representable");
    match kind {
        DataType::String if value.is_null() => Ok(Variant::String(UAString::null())),
        DataType::Binary if value.is_null() => Ok(Variant::ByteString(ByteString::null())),
        DataType::Binary => {
            let bytes = STANDARD
                .decode(value.as_str().ok_or_else(wrong)?)
                .map_err(|_| wrong())?;
            Ok(Variant::ByteString(ByteString::from(bytes)))
        }
        DataType::Timestamp => {
            let time = DateTime::parse_from_rfc3339(value.as_str().ok_or_else(wrong)?)
                .map_err(|_| wrong())?
                .with_timezone(&Utc);
            if !time.timestamp_subsec_nanos().is_multiple_of(100) {
                return Err(wrong());
            }
            let native = opcua_types::DateTime::from(time);
            if native.as_chrono() != time {
                return Err(wrong());
            }
            Ok(Variant::DateTime(Box::new(native)))
        }
        DataType::Float32 => {
            let number = value.as_f64().ok_or_else(wrong)?;
            let wire = number as f32;
            if !wire.is_finite() || wire.to_string().parse::<f64>().ok() != Some(number) {
                return Err(wrong());
            }
            Ok(Variant::Float(wire))
        }
        DataType::Float64
            if value
                .as_i64()
                .is_some_and(|n| n.unsigned_abs() > 9_007_199_254_740_991)
                || value.as_u64().is_some_and(|n| n > 9_007_199_254_740_991) =>
        {
            Err(wrong())
        }
        DataType::Int128 => Err(wrong()),
        _ => {
            let logical = NGValue::try_from_json_scalar(kind, value).ok_or_else(wrong)?;
            OpcUaCodec::value_to_variant(&logical, kind).ok_or_else(wrong)
        }
    }
}

fn homogeneous(kind: DataType, values: &[Value]) -> DriverResult<Values> {
    macro_rules! collect {
        ($ty:ident) => {{
            let mut elements = Vec::with_capacity(values.len());
            for value in values {
                let Variant::$ty(inner) = scalar(kind, value)? else {
                    return Err(invalid("array element type changed"));
                };
                elements.push(inner);
            }
            Values::$ty(elements)
        }};
    }
    Ok(match kind {
        DataType::Boolean => collect!(Boolean),
        DataType::Int8 => collect!(SByte),
        DataType::UInt8 => collect!(Byte),
        DataType::Int16 => collect!(Int16),
        DataType::UInt16 => collect!(UInt16),
        DataType::Int32 => collect!(Int32),
        DataType::UInt32 => collect!(UInt32),
        DataType::Int64 => collect!(Int64),
        DataType::UInt64 => collect!(UInt64),
        DataType::Float32 => collect!(Float),
        DataType::Float64 => collect!(Double),
        DataType::String => collect!(String),
        DataType::Binary => collect!(ByteString),
        DataType::Timestamp => {
            let mut times = Vec::with_capacity(values.len());
            for value in values {
                let Variant::DateTime(time) = scalar(kind, value)? else {
                    return Err(invalid("invalid DateTime array"));
                };
                times.push(*time);
            }
            Values::DateTime(times)
        }
        DataType::Int128 => return Err(invalid("unsupported method array element type")),
    })
}

fn matrix_dimensions(argument: &Argument, axes: &Value, count: usize) -> DriverResult<Vec<u32>> {
    let dimensions = axes
        .as_array()
        .filter(|v| (2..=16).contains(&v.len()))
        .ok_or_else(|| invalid("expected matrix dimensions"))?
        .iter()
        .map(|v| {
            v.as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| invalid("invalid matrix extent"))
        })
        .collect::<DriverResult<Vec<_>>>()?;
    shape(argument, &dimensions)?;
    if dimensions
        .iter()
        .try_fold(1usize, |total, n| total.checked_mul(*n as usize))
        != Some(count)
    {
        return Err(invalid("matrix length does not match dimensions"));
    }
    Ok(dimensions)
}

fn primitive(argument: &Argument, value: &Value) -> DriverResult<Variant> {
    let kind = argument
        .data_type
        .ok_or_else(|| invalid("method type unavailable"))?;
    match value {
        Value::Array(values) => {
            let width = u32::try_from(values.len()).map_err(|_| DriverError::DataAdmission)?;
            shape(argument, &[width])?;
            Ok(Variant::Array(Box::new(Array::from(homogeneous(
                kind, values,
            )?))))
        }
        Value::Object(object) if object.len() == 2 => {
            let values = object
                .get("values")
                .and_then(Value::as_array)
                .ok_or_else(|| invalid("expected flat matrix values"))?;
            let dimensions = matrix_dimensions(
                argument,
                object
                    .get("dimensions")
                    .ok_or_else(|| invalid("expected matrix dimensions"))?,
                values.len(),
            )?;
            let array = Array::try_from((homogeneous(kind, values)?, dimensions))
                .map_err(|_| invalid("matrix length does not match dimensions"))?;
            Ok(Variant::Array(Box::new(array)))
        }
        _ => {
            shape(argument, &[])?;
            scalar(kind, value)
        }
    }
}

fn result_scalar(kind: DataType, value: &Variant) -> DriverResult<Value> {
    Ok(match (kind, value) {
        (DataType::Boolean, Variant::Boolean(v)) => json!(v),
        (DataType::Int8, Variant::SByte(v)) => json!(v),
        (DataType::UInt8, Variant::Byte(v)) => json!(v),
        (DataType::Int16, Variant::Int16(v)) => json!(v),
        (DataType::UInt16, Variant::UInt16(v)) => json!(v),
        (DataType::Int32, Variant::Int32(v)) => json!(v),
        (DataType::UInt32, Variant::UInt32(v)) => json!(v),
        (DataType::Int64, Variant::Int64(v)) => Value::String(v.to_string()),
        (DataType::UInt64, Variant::UInt64(v)) => Value::String(v.to_string()),
        (DataType::Float32, Variant::Float(v)) if v.is_finite() => json!(v),
        (DataType::Float64, Variant::Double(v)) if v.is_finite() => json!(v),
        (DataType::String, Variant::String(v)) if v.is_null() => Value::Null,
        (DataType::String, Variant::String(v)) => Value::String(v.as_ref().to_owned()),
        (DataType::Binary, Variant::ByteString(v)) if v.is_null() => Value::Null,
        (DataType::Binary, Variant::ByteString(v)) => Value::String(STANDARD.encode(v.as_ref())),
        (DataType::Timestamp, Variant::DateTime(v)) => {
            Value::String(v.as_chrono().to_rfc3339_opts(SecondsFormat::AutoSi, true))
        }
        _ => {
            return Err(invalid(
                "method result differs from the declared scalar type",
            ))
        }
    })
}

fn primitive_output(argument: &Argument, value: &Variant, limit: usize) -> DriverResult<Value> {
    let kind = argument
        .data_type
        .ok_or_else(|| invalid("unavailable result type"))?;
    if let Variant::Array(array) = value {
        let width = [u32::try_from(array.len()).map_err(|_| DriverError::DataAdmission)?];
        shape(argument, array.dimensions().unwrap_or(&width))?;
        if array.values().value_type() != homogeneous(kind, &[])?.value_type()
            || array.len() > limit
        {
            return Err(invalid("invalid or excessive result array"));
        }
        let values = array
            .values()
            .iter()
            .map(|v| result_scalar(kind, &Variant::from(v)))
            .collect::<DriverResult<Vec<_>>>()?;
        Ok(if let Some(dimensions) = array.dimensions() {
            json!({"dimensions":dimensions,"values":values})
        } else {
            Value::Array(values)
        })
    } else {
        shape(argument, &[])?;
        result_scalar(kind, value)
    }
}

/// The offline validation pass has no session or namespace table. Convert to native
/// objects only after the target's exact dictionary has been re-established.
pub(crate) enum Parsed<'a> {
    Native(Variant),
    Structure {
        type_id: &'a str,
        fields: Vec<Parsed<'a>>,
    },
    Records {
        items: Vec<Parsed<'a>>,
        dimensions: Option<Vec<u32>>,
    },
}

impl Parsed<'_> {
    pub(crate) fn materialize(self, owner: Option<&Schema>) -> DriverResult<Variant> {
        match self {
            Self::Native(value) => Ok(value),
            Self::Structure { type_id, fields } => {
                let schema = owner.ok_or_else(|| invalid("no live Method type dictionary"))?;
                let id = type_id
                    .parse::<OpcUaNodeRef>()?
                    .resolve(schema.context.namespaces())?;
                let info = schema
                    .tree
                    .get_struct_type(&id)
                    .ok_or_else(|| invalid("no native structure binding"))?;
                let values = fields
                    .into_iter()
                    .map(|child| child.materialize(owner))
                    .collect::<DriverResult<Vec<_>>>()?;
                let body = ExtensionObject::build(
                    DecodeScope::new(schema.tree.allocation_budget()),
                    |scope| {
                        let mut admitted = scope.vector::<Variant>(values.len())?;
                        for item in &values {
                            admitted.push(item.try_clone(scope)?);
                        }
                        DynamicStructure::new_struct(info.clone(), schema.tree.clone(), admitted)
                    },
                )
                .map_err(|_| invalid("cannot encode Method structure under this declaration"))?;
                Ok(Variant::ExtensionObject(body))
            }
            Self::Records { items, dimensions } => {
                let mut records = Vec::with_capacity(items.len());
                for item in items {
                    let Variant::ExtensionObject(value) = item.materialize(owner)? else {
                        return Err(invalid("expected structure element"));
                    };
                    records.push(value);
                }
                let data = Values::ExtensionObject(records);
                let array = match dimensions {
                    Some(axes) => Array::try_from((data, axes))
                        .map_err(|_| invalid("invalid structure matrix"))?,
                    None => Array::from(data),
                };
                Ok(Variant::Array(Box::new(array)))
            }
        }
    }
}

/// A compact JSON object can omit multiple optional fields. Charge the expanded
/// dictionary slots independently from the number of JSON members supplied.
const MAX_SLOTS: usize = 16384;

fn take(remaining: &mut usize, count: usize) -> DriverResult<()> {
    *remaining = remaining
        .checked_sub(count)
        .ok_or(DriverError::DataAdmission)?;
    Ok(())
}

fn check_scalar(
    definition: Option<&Definition>,
    value: &Variant,
    maximum: u32,
) -> DriverResult<()> {
    if let Some(Definition::Enumeration { literals }) = definition {
        let Variant::Int32(code) = value else {
            return Err(invalid("expected enumeration Int32"));
        };
        if literals.binary_search_by_key(code, |v| v.value).is_err() {
            return Err(invalid("undeclared enumeration code"));
        }
    }
    if maximum > 0 {
        let width = match value {
            Variant::String(text) => text.as_ref().chars().count(),
            Variant::ByteString(bytes) => bytes.as_ref().len(),
            _ => return Err(invalid("invalid string extent constraint")),
        };
        if width > maximum as usize {
            return Err(invalid("Method member exceeds MaxStringLength"));
        }
    }
    Ok(())
}

fn parse_member<'a>(
    types: &'a [Dependency],
    argument: &'a Argument,
    maximum: u32,
    value: &Value,
    depth: usize,
    left: &mut usize,
) -> DriverResult<Parsed<'a>> {
    if depth > MAX_DEPTH {
        return Err(invalid("excessive Method type depth"));
    }
    let layout = definition(types, &argument.type_id);
    if let Some(Definition::Structure { fields, .. }) = layout {
        let mut element = |value: &Value| -> DriverResult<Parsed<'a>> {
            let expected = value
                .as_object()
                .ok_or_else(|| invalid("expected named structure fields"))?;
            if expected.len() > fields.len() {
                return Err(invalid("unknown structure field"));
            }
            take(left, fields.len() + 1)?;
            let mut ordered = Vec::with_capacity(fields.len());
            let mut present = 0;
            for Member {
                field,
                max_string_length,
            } in fields
            {
                if let Some(member) = expected.get(&field.name) {
                    present += 1;
                    ordered.push(parse_member(
                        types,
                        field,
                        *max_string_length,
                        member,
                        depth + 1,
                        left,
                    )?);
                } else if field.optional {
                    ordered.push(Parsed::Native(Variant::Empty));
                } else {
                    return Err(invalid("missing required structure field"));
                }
            }
            if present != expected.len() {
                return Err(invalid("unrecognized structure field"));
            }
            Ok(Parsed::Structure {
                type_id: &argument.type_id,
                fields: ordered,
            })
        };
        let (values, axes) = match value {
            Value::Array(values) => {
                shape(
                    argument,
                    &[u32::try_from(values.len()).map_err(|_| DriverError::DataAdmission)?],
                )?;
                (values, None)
            }
            Value::Object(object)
                if (argument.value_rank > 1 || matches!(argument.value_rank, 0 | -2))
                    && object.len() == 2
                    && object.contains_key("dimensions")
                    && object.contains_key("values") =>
            {
                let values = object["values"]
                    .as_array()
                    .ok_or_else(|| invalid("missing structure matrix members"))?;
                let axes = matrix_dimensions(argument, &object["dimensions"], values.len())?;
                (values, Some(axes))
            }
            _ => {
                shape(argument, &[])?;
                return element(value);
            }
        };
        if values.len() > MAX_SLOTS {
            return Err(DriverError::DataAdmission);
        }
        let items = values
            .iter()
            .map(element)
            .collect::<DriverResult<Vec<_>>>()?;
        return Ok(Parsed::Records {
            items,
            dimensions: axes,
        });
    }
    let typed = primitive(argument, value)?;
    match &typed {
        Variant::Array(array) => {
            take(left, array.len())?;
            if maximum != 0 || matches!(layout, Some(Definition::Enumeration { .. })) {
                for item in array.values().iter() {
                    check_scalar(layout, &Variant::from(item), maximum)?;
                }
            }
        }
        _ => check_scalar(layout, &typed, maximum)?,
    }
    Ok(Parsed::Native(typed))
}

pub(crate) fn parse<'a>(
    types: &'a [Dependency],
    argument: &'a Argument,
    value: &Value,
) -> DriverResult<Parsed<'a>> {
    let mut remaining = MAX_SLOTS;
    parse_member(types, argument, 0, value, 0, &mut remaining)
}

/// Decode a fallback body with the selected request's own tree. A different
/// encoding ID, trailing bytes or omitted required field never becomes success.
fn decode_record(
    schema: &Schema,
    object: &ExtensionObject,
    field: &Argument,
) -> DriverResult<ExtensionObject> {
    let id = field
        .type_id
        .parse::<OpcUaNodeRef>()?
        .resolve(schema.context.namespaces())?;
    let expected = schema
        .tree
        .get_struct_type(&id)
        .ok_or_else(|| invalid("unknown structure type"))?;
    let actual = object.binary_type_id();
    if actual.server_index != 0
        || schema
            .context
            .namespaces()
            .resolve_node_id(&actual)
            .is_none_or(|node| *node != expected.encoding_ids.binary_id)
    {
        return Err(invalid("unexpected Method binary encoding identity"));
    }
    if object.inner_is::<DynamicStructure>() {
        return Ok(object.clone());
    }
    let opaque = object
        .inner_as::<ByteStringBody>()
        .ok_or_else(|| invalid("unsupported ExtensionObject body"))?;
    let bytes = opaque.raw_body().as_ref();
    let mut input = bytes;
    let owner = DecodeScope::new(schema.tree.allocation_budget());
    let ctx = schema.context.context();
    let decoded = ctx
        .with_decode_scope(&owner)
        .load_from_binary(
            &expected.encoding_ids.binary_id,
            &mut input,
            Some(bytes.len()),
        )
        .map_err(|error| {
            DriverError::ValidationError(format!(
                "invalid or excessive structured Method result ({})",
                error.status()
            ))
        })?;
    if !input.is_empty() {
        return Err(invalid("trailing structured Method output bytes"));
    }
    Ok(decoded)
}

struct Results<'a> {
    types: &'a [Dependency],
    owner: Option<&'a Schema>,
    left: usize,
}

impl Results<'_> {
    fn record(
        &mut self,
        object: &ExtensionObject,
        arg: &Argument,
        fields: &[Member],
        depth: usize,
    ) -> DriverResult<Value> {
        take(&mut self.left, 2)?;
        let schema = self
            .owner
            .ok_or_else(|| invalid("missing native structure dictionary"))?;
        let record = decode_record(schema, object, arg)?;
        let data = record
            .inner_as::<DynamicStructure>()
            .ok_or_else(|| invalid("missing decoded fields"))?
            .values();
        if data.len() != fields.len() {
            return Err(invalid("different structure field count"));
        }
        let mut result = serde_json::Map::new();
        for (entry, value) in fields.iter().zip(data) {
            if entry.field.optional && matches!(value, Variant::Empty) {
                continue;
            }
            take(&mut self.left, entry.field.name.len() + 3)?;
            let value = self.project(&entry.field, entry.max_string_length, value, depth + 1)?;
            result.insert(entry.field.name.clone(), value);
        }
        Ok(Value::Object(result))
    }

    fn project(
        &mut self,
        argument: &Argument,
        maximum: u32,
        value: &Variant,
        depth: usize,
    ) -> DriverResult<Value> {
        if depth > MAX_DEPTH {
            return Err(invalid("excessive structured Method output depth"));
        }
        let layout = definition(self.types, &argument.type_id);
        if let Some(Definition::Structure { fields, .. }) = layout {
            return match value {
                Variant::ExtensionObject(object) => {
                    shape(argument, &[])?;
                    self.record(object, argument, fields, depth)
                }
                Variant::Array(array) => {
                    let width =
                        [u32::try_from(array.len()).map_err(|_| DriverError::DataAdmission)?];
                    shape(argument, array.dimensions().unwrap_or(&width))?;
                    let Values::ExtensionObject(objects) = array.values() else {
                        return Err(invalid("expected structure array"));
                    };
                    if objects.len() > self.left / 2 {
                        return Err(DriverError::DataAdmission);
                    }
                    let mut data = Vec::with_capacity(objects.len());
                    for object in objects {
                        data.push(self.record(object, argument, fields, depth)?);
                    }
                    if let Some(dimensions) = array.dimensions() {
                        Ok(json!({"dimensions":dimensions,"values":data}))
                    } else {
                        Ok(Value::Array(data))
                    }
                }
                _ => Err(invalid("expected structured output")),
            };
        }
        ensure_bounded(value, self.left)?;
        if let Variant::Array(array) = value {
            if maximum != 0 || matches!(layout, Some(Definition::Enumeration { .. })) {
                for item in array.values().iter() {
                    check_scalar(layout, &Variant::from(item), maximum)?;
                }
            }
        } else {
            check_scalar(layout, value, maximum)?;
        }
        let data = primitive_output(argument, value, self.left)?;
        let encoded = ng_gateway_sdk::ffi::wire::encoded_len(self.left, &data)
            .map_err(|_| DriverError::DataAdmission)?;
        take(&mut self.left, encoded)?;
        Ok(data)
    }
}

/// Bound variable elements before cloning or base64-expanding a native response.
fn ensure_bounded(value: &Variant, limit: usize) -> DriverResult<()> {
    let mut remaining = limit;
    let encoded = |size: usize| size.div_ceil(3).saturating_mul(4);
    match value {
        Variant::String(text) => take(&mut remaining, text.as_ref().len())?,
        Variant::ByteString(bytes) => take(&mut remaining, encoded(bytes.as_ref().len()))?,
        Variant::Array(array) => {
            take(&mut remaining, array.len())?;
            match array.values() {
                Values::String(values) => {
                    for text in values {
                        take(&mut remaining, text.as_ref().len())?;
                    }
                }
                Values::ByteString(values) => {
                    for bytes in values {
                        take(&mut remaining, encoded(bytes.as_ref().len()))?;
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn output(
    types: &[Dependency],
    owner: Option<&Schema>,
    argument: &Argument,
    value: &Variant,
    limit: usize,
) -> DriverResult<Value> {
    Results {
        types,
        owner,
        left: limit,
    }
    .project(argument, 0, value, 0)
}
