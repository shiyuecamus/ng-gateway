//! Protocol-owned OPC UA Method identities. Parameter order is part of the contract.

use crate::value::data_type::DataType;
use serde::{de::Error as DeserializeError, Deserialize, Deserializer, Serialize};
use serde_json::{
    value::{self, RawValue},
    Value as JsonValue,
};
use std::sync::Arc;

/// Exact Method argument, identified independently of the server namespace table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Argument {
    /// Case-sensitive name in the declared position.
    pub name: String,
    /// Canonical DataType NodeId with namespace URI.
    pub type_id: String,
    /// Supported scalar representation of each element.
    pub data_type: Option<DataType>,
    /// OPC UA ValueRank, including negative scalar and variable rank declarations.
    pub value_rank: i32,
    /// Declared upper extent of each axis. Zero means unknown.
    pub dimensions: Vec<u32>,
    /// Only a verified trailing optional input can be omitted.
    pub optional: bool,
}

/// An enumeration uses signed Int32 values on the wire. Names are symbolic names,
/// independent of translated DisplayName and Description attributes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Literal {
    /// Native symbolic field name.
    pub name: String,
    /// Exact, potentially sparse signed value.
    pub value: i32,
}

/// A named field occupies this position in the native binary body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Member {
    /// Type, rank, dimensions and optionality of this member.
    pub field: Argument,
    /// Zero means no declared maximum. Units depend on the native scalar type.
    pub max_string_length: u32,
}

/// The bounded set of definitions that this client can encode and independently verify.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Definition {
    /// A custom simple subtype with a verified built-in representation.
    Scalar { data_type: DataType },
    /// All accepted symbolic values, ordered by their actual native code.
    Enumeration { literals: Vec<Literal> },
    /// A concrete Structure or StructureWithOptionalFields encoded as Default Binary.
    Structure {
        /// The actual Default Binary encoding node in the server namespace.
        encoding_id: String,
        /// The wire body includes the native optional fields mask.
        optional_fields: bool,
        /// Native encoding order, including any inherited prefix.
        fields: Vec<Member>,
    },
}

/// Persist only the transitive closure of data types used by one declaration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dependency {
    /// Stable, URI-qualified DataType identity.
    pub type_id: String,
    /// Immediate HasSubtype parent.
    pub base_type_id: String,
    /// Native BrowseName, never a translated display label.
    pub name: String,
    /// Concrete representation verified with this Method.
    pub definition: Definition,
}

/// Value of a readable HasOptionalInputArgumentDescription. Omitting an argument
/// remains a wire omission. The client must never silently supply a default.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultInput {
    /// Exact optional input argument name.
    pub name: String,
    /// Lossless canonical value, preserving the distinction between absence and null.
    #[serde(deserialize_with = "canonical_default")]
    pub value: Box<RawValue>,
}

/// An internally tagged ActionTarget can be deserialized from a buffered Serde map,
/// which does not lend the raw JSON token. Canonicalize that map under the same
/// lossless number convention used by the method codec before retaining the value.
fn canonical_default<'de, D: Deserializer<'de>>(input: D) -> Result<Box<RawValue>, D::Error> {
    let value = JsonValue::deserialize(input)?;
    value::to_raw_value(&value).map_err(DeserializeError::custom)
}

impl PartialEq for DefaultInput {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.value.get() == other.value.get()
    }
}
impl Eq for DefaultInput {}

impl Argument {
    /// Variable-width storage in addition to the argument slot.
    fn backing(&self) -> usize {
        self.name.capacity()
            + self.type_id.capacity()
            + self.dimensions.capacity() * size_of::<u32>()
    }
}

/// Method and object identities are independent; labels never participate in equality.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Method {
    /// Server's application identity, separately protected by the channel trust policy.
    pub server_uri: String,
    /// Concrete Object or ObjectType on which the method is invoked.
    pub object_id: String,
    /// Actual source of the component relationship.
    pub declaration: String,
    /// Exact target of the component relationship.
    pub method_id: String,
    /// Ordered input signature.
    pub inputs: Vec<Argument>,
    /// Ordered return signature.
    pub outputs: Vec<Argument>,
    /// Ordered by canonical type identity. An empty set explicitly means built-ins only.
    pub types: Vec<Dependency>,
    /// Confirmed defaults in input argument order.
    pub defaults: Vec<DefaultInput>,
}

/// Control coverage must be chosen by the engineer, never inferred from an action name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Effect {
    /// An explicit device-wide operation such as a restart.
    Authority,
    /// All value coordinates that the selected operation may change.
    Nodes {
        /// Canonical, distinct node addresses in this authority.
        nodes: Vec<String>,
    },
}

/// Limits and physical intent accompanying a frozen, typed signature.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MethodBinding {
    /// Object-qualified native contract.
    pub signature: Method,
    /// Explicitly declared affected coordinates.
    pub effect: Effect,
    /// Maximum serialized output evidence for one authorized command.
    pub output_limit: u32,
}

/// Source of the native destination. Every new action declares exactly one kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActionTarget {
    /// The individual parameters carry their protocol write targets.
    Parameters,
    /// A single object-qualified Method, including a genuine zero-argument Method.
    OpcuaMethod(Box<MethodBinding>),
}

impl ActionTarget {
    /// Account for owned signature strings, arrays and the concrete optional Box.
    pub fn retained_bytes(&self) -> usize {
        let Self::OpcuaMethod(binding) = self else {
            return 0;
        };
        binding.retained_bytes()
    }
}

impl MethodBinding {
    /// Dynamic backing of the complete boxed method descriptor.
    pub fn retained_bytes(&self) -> usize {
        let signature = &self.signature;
        let mut size = size_of::<MethodBinding>()
            + signature.server_uri.capacity()
            + signature.object_id.capacity()
            + signature.method_id.capacity()
            + signature.declaration.capacity();
        for fields in [&signature.inputs, &signature.outputs] {
            size += fields.capacity() * size_of::<Argument>();
            for field in fields {
                size += field.backing();
            }
        }
        size += signature.defaults.capacity() * size_of::<DefaultInput>()
            + signature.types.capacity() * size_of::<Dependency>();
        for fixed in &signature.defaults {
            size += fixed.name.capacity() + fixed.value.get().len();
        }
        for dependency in &signature.types {
            size += dependency.name.capacity()
                + dependency.type_id.capacity()
                + dependency.base_type_id.capacity();
            size += match &dependency.definition {
                Definition::Scalar { .. } => 0,
                Definition::Enumeration { literals } => {
                    literals.capacity() * size_of::<Literal>()
                        + literals
                            .iter()
                            .map(|literal| literal.name.capacity())
                            .sum::<usize>()
                }
                Definition::Structure {
                    encoding_id,
                    fields,
                    ..
                } => {
                    encoding_id.capacity()
                        + fields.capacity() * size_of::<Member>()
                        + fields
                            .iter()
                            .map(|value| value.field.backing())
                            .sum::<usize>()
                }
            };
        }
        if let Effect::Nodes { nodes } = &self.effect {
            size += nodes.capacity() * size_of::<String>()
                + nodes.iter().map(String::capacity).sum::<usize>();
        }
        size
    }
}

/// An admitted argument retains exact JSON, including explicit null, wide integers,
/// structured field names and array dimensions. Omitted trailing inputs have no row.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MethodInput {
    /// Ordered name checked against the frozen signature.
    pub key: String,
    /// The protocol adapter interprets the same token kept in the immutable journal.
    pub value: Arc<RawValue>,
}
