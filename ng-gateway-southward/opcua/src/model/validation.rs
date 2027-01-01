//! Validation of the portable Method dictionary. Only exactly reachable definitions
//! are accepted. Foreign declarations must not cause unrelated preflight traffic.

use super::{
    codec, invalid, scalar,
    schema::{MAX_DEPTH, MAX_FIELDS, MAX_TYPES},
    MAX_RANK,
};
use crate::node_ref::OpcUaNodeRef;
use ng_gateway_models::{
    control::method::{Argument, Definition, Dependency, Method},
    value::data_type::DataType,
};
use ng_gateway_sdk::{error::DriverResult, ffi::wire};
use opcua_types::{DataTypeId, NodeId};
use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
};

fn text(name: &str) -> bool {
    !name.is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
}

fn custom(id: &str) -> DriverResult<()> {
    if id.len() > 4096 || !id.starts_with("nsu=") || OpcUaNodeRef::from_str(id)?.to_string() != id {
        return Err(invalid(
            "expected a canonical namespace-qualified type or encoding ID",
        ));
    }
    Ok(())
}

/// Binary search keeps the persisted wire order deterministic and avoids a duplicate graph.
pub(super) fn definition<'a>(types: &'a [Dependency], id: &str) -> Option<&'a Definition> {
    types
        .binary_search_by(|entry| entry.type_id.as_str().cmp(id))
        .ok()
        .map(|n| &types[n].definition)
}

fn built_in(id: &str) -> Option<DataType> {
    let node = NodeId::from_str(id).ok()?;
    (node.to_string() == id).then(|| scalar(&node)).flatten()
}

struct Walk<'a> {
    types: &'a [Dependency],
    height: HashMap<&'a str, usize>,
    visiting: HashSet<&'a str>,
}

impl<'a> Walk<'a> {
    fn field(&mut self, arg: &'a Argument, depth: usize) -> DriverResult<usize> {
        if !text(&arg.name)
            || !(-3..=MAX_RANK).contains(&arg.value_rank)
            || arg.dimensions.len() != arg.value_rank.max(0) as usize
            || arg.type_id.len() > 4096
        {
            return Err(invalid(
                "invalid Method field name, value rank or dimensions",
            ));
        }
        let Some(body) = definition(self.types, &arg.type_id) else {
            if arg.data_type.is_none() || arg.data_type != built_in(&arg.type_id) {
                return Err(invalid(
                    "Method field has an unresolved or conflicting type",
                ));
            }
            return Ok(0);
        };
        let representation = match body {
            Definition::Scalar { data_type } => Some(*data_type),
            Definition::Enumeration { .. } => Some(DataType::Int32),
            Definition::Structure { .. } => None,
        };
        if arg.data_type != representation {
            return Err(invalid("Method field carrier differs from its definition"));
        }
        self.visit(&arg.type_id, depth)
    }

    fn visit(&mut self, id: &'a str, depth: usize) -> DriverResult<usize> {
        if depth >= MAX_DEPTH || !self.visiting.insert(id) {
            return Err(invalid("recursive or excessive Method dependency depth"));
        }
        if let Some(&len) = self.height.get(id) {
            self.visiting.remove(id);
            if depth + len > MAX_DEPTH {
                return Err(invalid("Method dependency depth exceeded"));
            }
            return Ok(len);
        }
        let pos = self
            .types
            .binary_search_by(|item| item.type_id.as_str().cmp(id))
            .map_err(|_| invalid("missing Method dependency"))?;
        let entry = &self.types[pos];
        let mut len = 1;
        if let Definition::Structure {
            fields,
            optional_fields,
            ..
        } = &entry.definition
        {
            if entry.base_type_id != NodeId::from(DataTypeId::Structure).to_string() {
                let Some(Definition::Structure {
                    fields: inherited, ..
                }) = definition(self.types, &entry.base_type_id)
                else {
                    return Err(invalid("missing base structure"));
                };
                if !fields.starts_with(inherited) {
                    return Err(invalid("inherited structure fields changed"));
                }
                len = 1 + self.visit(&entry.base_type_id, depth + 1)?;
            }
            let mut names = HashSet::new();
            let mut optional = 0;
            for member in fields {
                let field = &member.field;
                if !names.insert(field.name.as_str())
                    || field.value_rank < -1
                    || field.value_rank == 0
                    || member.max_string_length != 0
                        && !matches!(field.data_type, Some(DataType::String | DataType::Binary))
                {
                    return Err(invalid("invalid structure member or length constraint"));
                }
                optional += usize::from(field.optional);
                len = len.max(1 + self.field(field, depth + 1)?);
            }
            if optional > 32 || !optional_fields && optional != 0 {
                return Err(invalid("invalid optional-field mask declaration"));
            }
        }
        self.visiting.remove(id);
        self.height.insert(id, len);
        Ok(len)
    }
}

/// Reject duplicated encodings, type substitutions, spare dependencies and invalid defaults.
pub(crate) fn check(signature: &Method) -> DriverResult<()> {
    if signature.types.len() > MAX_TYPES
        || signature.inputs.len() > 256
        || signature.outputs.len() > 256
        || signature.defaults.len() > signature.inputs.len()
        || signature
            .types
            .windows(2)
            .any(|pair| pair[0].type_id >= pair[1].type_id)
        || wire::encoded_len(96 * 1024, signature).is_err()
    {
        return Err(invalid("invalid, unsorted or excessive Method signature"));
    }
    let mut encodings = HashSet::new();
    let mut count = 0usize;
    for entry in &signature.types {
        custom(&entry.type_id)?;
        if !text(&entry.name) || entry.base_type_id.len() > 4096 {
            return Err(invalid("invalid Method type name or parent"));
        }
        match &entry.definition {
            Definition::Scalar { data_type } => {
                if built_in(&entry.base_type_id) != Some(*data_type) {
                    return Err(invalid("invalid scalar subtype"));
                }
            }
            Definition::Enumeration { literals } => {
                let mut names = HashSet::new();
                count = count.saturating_add(literals.len());
                if entry.base_type_id != NodeId::from(DataTypeId::Enumeration).to_string()
                    || literals.is_empty()
                    || literals
                        .windows(2)
                        .any(|pair| pair[0].value >= pair[1].value)
                    || literals
                        .iter()
                        .any(|v| !text(&v.name) || !names.insert(v.name.as_str()))
                {
                    return Err(invalid(
                        "duplicate, unordered or invalid enumeration literal",
                    ));
                }
            }
            Definition::Structure {
                encoding_id,
                fields,
                ..
            } => {
                custom(encoding_id)?;
                count = count.saturating_add(fields.len());
                if !encodings.insert(encoding_id)
                    || definition(&signature.types, encoding_id).is_some()
                {
                    return Err(invalid("ambiguous structure encoding ID"));
                }
            }
        }
        if count > MAX_FIELDS {
            return Err(invalid("Method declaration field budget exceeded"));
        }
    }
    let mut walk = Walk {
        types: &signature.types,
        height: HashMap::new(),
        visiting: HashSet::new(),
    };
    let mut defaults = signature.defaults.iter().peekable();
    for (input, arguments) in [(true, &signature.inputs), (false, &signature.outputs)] {
        let mut names = HashSet::new();
        let mut trailing = false;
        for field in arguments {
            if (!input && field.optional)
                || trailing && !field.optional
                || !names.insert(&field.name)
            {
                return Err(invalid(
                    "Method argument order, name or optionality is invalid",
                ));
            }
            trailing |= field.optional;
            walk.field(field, 0)?;
            if input && field.optional {
                let Some(fixed) = defaults.next_if(|v| v.name == field.name) else {
                    return Err(invalid("optional argument has no verified default"));
                };
                let value = serde_json::from_str(fixed.value.get())
                    .map_err(|_| invalid("invalid Method default"))?;
                codec::parse(&signature.types, field, &value)?;
            }
        }
    }
    if defaults.next().is_some() || walk.height.len() != signature.types.len() {
        return Err(invalid("unreferenced Method default or type definition"));
    }
    Ok(())
}
