//! Structural admission for the JSON produced by the Method output codec.

use super::{definition, Argument, Definition, Dependency, MAX_DEPTH, MAX_RANK};
use ng_gateway_models::control::method::MethodBinding;
use ng_gateway_sdk::error::{DriverError, DriverResult};
use serde_json::Value;
use std::{collections::HashMap, ops::RangeInclusive};

pub(crate) const OUTPUT_BYTES: RangeInclusive<u32> = 64..=65536;

#[derive(Clone, Copy)]
struct Shape {
    nodes: usize,
    depth: usize,
}

impl Shape {
    const SCALAR: Self = Self { nodes: 1, depth: 1 };

    fn include(&mut self, child: Self) {
        self.nodes = self.nodes.saturating_add(child.nodes);
        self.depth = self.depth.max(child.depth + 1);
    }

    fn ranked(self, field: &Argument) -> Self {
        // A matrix is a single object with a dimensions array and a flat values array.
        let axes = match field.value_rank {
            -1 => return self,
            -3 | 1 => 1,
            -2 | 0 => MAX_RANK as usize,
            _ => field.dimensions.len(),
        };
        let count = if field.dimensions.is_empty() || field.dimensions.contains(&0) {
            usize::MAX
        } else {
            field
                .dimensions
                .iter()
                .fold(1usize, |n, &d| n.saturating_mul(d as usize))
        };
        let mut values = Self {
            nodes: self.nodes.saturating_mul(count).saturating_add(1),
            depth: self.depth + 1,
        };
        if axes > 1 {
            values.nodes = values.nodes.saturating_add(2 + axes);
            values.depth += 1;
        }
        values
    }

    /// Compact JSON with N value nodes needs at least 2N-1 bytes. Bound even
    /// unknown array extents by the same byte ceiling checked by the classifier.
    fn exemplar(self, limit: usize) -> Value {
        let nodes = self.nodes.min(limit.div_ceil(2));
        let depth = self.depth.min(nodes);
        // Keep the original quoted byte reservation. Each extra array frame
        // costs two bytes, as does each sibling zero with its separator.
        let mut path = Value::String("x".repeat(limit - 2 * (nodes - 1)));
        for _ in 2..depth {
            path = Value::Array(vec![path]);
        }
        let mut values = Vec::with_capacity(nodes - depth + 1);
        values.push(path);
        values.resize_with(nodes - depth + 1, || Value::from(0));
        Value::Array(values)
    }
}

struct Projection<'a> {
    types: &'a [Dependency],
    records: HashMap<&'a str, Shape>,
}

impl<'a> Projection<'a> {
    fn field(&mut self, field: &'a Argument, depth: usize) -> DriverResult<Shape> {
        let id = field.type_id.as_str();
        let Some(Definition::Structure { fields, .. }) = definition(self.types, id) else {
            return Ok(Shape::SCALAR.ranked(field));
        };
        if depth >= MAX_DEPTH {
            return Err(DriverError::DataAdmission);
        }
        if let Some(record) = self.records.get(id) {
            return Ok(record.ranked(field));
        }
        // Include every optional field. Memoize the unranked element, since the
        // same structure can be both a scalar and an array in one signature.
        let mut record = Shape::SCALAR;
        for member in fields {
            record.include(self.field(&member.field, depth + 1)?);
        }
        self.records.insert(id, record);
        Ok(record.ranked(field))
    }
}

/// Declare a single response dominating the encoded bytes, value count and
/// nesting of every accepted output. This value is never stored as evidence.
pub(crate) fn response(binding: &MethodBinding) -> DriverResult<Value> {
    if !OUTPUT_BYTES.contains(&binding.output_limit) {
        return Err(DriverError::DataAdmission);
    }
    let mut projection = Projection {
        types: &binding.signature.types,
        records: HashMap::new(),
    };
    let mut outputs = Shape::SCALAR;
    for arg in &binding.signature.outputs {
        // One output record contains name, type_id and the projected value.
        let mut item = Shape { nodes: 3, depth: 2 };
        item.include(projection.field(arg, 0)?);
        outputs.include(item);
    }
    let mut response = Shape::SCALAR;
    response.include(outputs);
    Ok(response.exemplar(binding.output_limit as usize))
}
