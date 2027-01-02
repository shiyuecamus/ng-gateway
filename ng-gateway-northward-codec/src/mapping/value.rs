//! Convert public JSON variants directly. A user's object keys never enter
//! Serde's private arbitrary-precision number representation.
use super::{control::MappingControl, MappingError, MappingLimits};
use jaq_json::{Map as JaqMap, Num, Val};
use serde_json::{Map, Number, Value};
use std::str;

/// The caller has already admitted the entire input against the event limits.
pub(super) fn to_jaq(input: &Value, control: &MappingControl) -> Result<Val, MappingError> {
    control.check()?;
    Ok(match input {
        Value::Null => Val::Null,
        Value::Bool(b) => Val::Bool(*b),
        Value::String(text) => Val::from(text.clone()),
        Value::Number(n) => {
            // Parsing the raw token -0 as an integer would discard its sign. Keep
            // decimal and exponent forms verbatim until jq requests arithmetic.
            let text = n.as_str();
            let number = if text == "-0" || text.contains(['.', 'e', 'E']) {
                Num::Dec(text.to_owned().into())
            } else if let Some(i) = n.as_i64() {
                Num::from_integral(i)
            } else if let Some(u) = n.as_u64() {
                Num::from_integral(u)
            } else {
                Num::from_str_radix(text, 10).unwrap_or_else(|| Num::Dec(text.to_owned().into()))
            };
            Val::Num(number)
        }
        Value::Array(values) => {
            let mut array = Vec::new();
            array
                .try_reserve_exact(values.len())
                .map_err(|_| MappingError::Allocation)?;
            for v in values {
                array.push(to_jaq(v, control)?);
            }
            Val::Arr(array.into())
        }
        Value::Object(fields) => {
            let mut object = JaqMap::default();
            object
                .try_reserve(fields.len())
                .map_err(|_| MappingError::Allocation)?;
            for (key, value) in fields {
                object.insert(Val::from(key.clone()), to_jaq(value, control)?);
            }
            Val::obj(object)
        }
    })
}

/// A jaq result can share subtrees. Count logical visits before expanding each
/// one into owned JSON, even if several paths refer to the same allocation.
pub(super) fn to_json(
    value: &Val,
    limits: &MappingLimits,
    control: &MappingControl,
    expr: &str,
) -> Result<Value, MappingError> {
    Output {
        control,
        expr,
        nodes: limits.max_value_nodes,
        bytes: limits.max_value_bytes,
    }
    .convert(value, limits.max_depth)
}

struct Output<'a> {
    control: &'a MappingControl,
    expr: &'a str,
    nodes: usize,
    bytes: usize,
}

impl Output<'_> {
    fn invalid(&self, error: &str) -> MappingError {
        MappingError::Eval {
            expr: self.expr.to_owned(),
            error: error.to_owned(),
        }
    }

    fn charge(&mut self, bytes: usize) -> Result<(), MappingError> {
        self.bytes = self
            .bytes
            .checked_sub(bytes)
            .ok_or(MappingError::Limit("jq result bytes"))?;
        Ok(())
    }

    fn text(&mut self, bytes: &[u8]) -> Result<String, MappingError> {
        self.charge(bytes.len())?;
        let text = str::from_utf8(bytes).map_err(|_| self.invalid("invalid UTF-8 in jq output"))?;
        Ok(text.to_owned())
    }

    fn convert(&mut self, value: &Val, depth: usize) -> Result<Value, MappingError> {
        self.control.check()?;
        let rest = depth
            .checked_sub(1)
            .ok_or(MappingError::Limit("jq result depth"))?;
        self.nodes = self
            .nodes
            .checked_sub(1)
            .ok_or(MappingError::Limit("jq result nodes"))?;
        Ok(match value {
            Val::Null => Value::Null,
            Val::Bool(b) => Value::Bool(*b),
            Val::Num(n) => {
                let number = match n {
                    Num::Int(i) => Number::from(*i),
                    Num::BigInt(big) => big
                        .to_string()
                        .parse()
                        .map_err(|_| self.invalid("invalid jq integer"))?,
                    Num::Dec(s) => s.parse().map_err(|_| self.invalid("invalid jq decimal"))?,
                    Num::Float(f) => {
                        Number::from_f64(*f).ok_or_else(|| self.invalid("non-finite jq number"))?
                    }
                };
                self.charge(number.as_str().len())?;
                Value::Number(number)
            }
            Val::TStr(s) => Value::String(self.text(s)?),
            Val::BStr(_) => return Err(self.invalid("binary string is not JSON")),
            Val::Arr(values) => {
                if values.len() > self.nodes {
                    return Err(MappingError::Limit("jq result nodes"));
                }
                let mut array = Vec::new();
                array
                    .try_reserve_exact(values.len())
                    .map_err(|_| MappingError::Allocation)?;
                for v in values.iter() {
                    array.push(self.convert(v, rest)?);
                }
                Value::Array(array)
            }
            Val::Obj(fields) => {
                if fields.len() > self.nodes {
                    return Err(MappingError::Limit("jq result nodes"));
                }
                let mut object = Map::new();
                for (key, v) in fields.iter() {
                    let Val::TStr(key) = key else {
                        return Err(self.invalid("jq object keys must be strings"));
                    };
                    object.insert(self.text(key)?, self.convert(v, rest)?);
                }
                Value::Object(object)
            }
        })
    }
}
