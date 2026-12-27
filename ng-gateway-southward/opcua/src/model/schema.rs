//! Build an invocation-local type tree. Do not browse DataTypesFolder or replace a
//! session-global type loader while other subscriptions or controls are outstanding.

use super::{invalid, scalar, value, Model};
use ng_gateway_models::{
    control::method::{Argument, Definition, Dependency, Literal, Member},
    value::data_type::DataType,
};
use ng_gateway_runtime::admission::ByteLease;
use ng_gateway_sdk::error::{DriverError, DriverResult};
use opcua_client::browser::BrowseFilter;
use opcua_types::{
    admission::DecodeScope,
    custom::{
        DataTypeTree, EncodingIds, EnumTypeInfo, GenericTypeInfo, ParentIds, StructTypeInfo,
        TypeInfo, TypeTreeBuilder,
    },
    AttributeId, BrowseDirection, ContextOwned, DataTypeDefinition, DataTypeId, NodeClass, NodeId,
    ReadValueId, ReferenceTypeId, StructureType, Variant,
};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

pub(crate) const MAX_TYPES: usize = 64;
pub(crate) const MAX_FIELDS: usize = 512;
pub(crate) const MAX_DEPTH: usize = 12;

/// One dictionary is pinned to the namespace map used by the actual service request.
pub(crate) struct Schema {
    pub tree: DataTypeTree,
    pub context: ContextOwned,
    _charge: ByteLease,
}

struct Row {
    id: NodeId,
    parent: NodeId,
    name: String,
    definition: Option<DataTypeDefinition>,
}

fn charge(lease: &mut ByteLease, size: usize) -> DriverResult<()> {
    if lease.grow(size) {
        Ok(())
    } else {
        Err(DriverError::DataAdmission)
    }
}

fn native(error: opcua_types::Error) -> DriverError {
    match error.status() {
        opcua_types::StatusCode::BadEncodingLimitsExceeded
        | opcua_types::StatusCode::BadOutOfMemory => DriverError::DataAdmission,
        _ => invalid("invalid DataTypeDefinition or Default Binary encoding"),
    }
}

fn name(text: &str) -> DriverResult<String> {
    if text.is_empty() || text.len() > 256 || text.chars().any(char::is_control) {
        return Err(invalid("invalid OPC UA symbolic field name"));
    }
    Ok(text.to_owned())
}

/// Follow only the immediate parent and an explicit Default Binary record.
impl Model<'_> {
    async fn parent(&mut self, id: &NodeId) -> DriverResult<NodeId> {
        let rows = self
            .browse(
                id,
                BrowseFilter::new(BrowseDirection::Inverse, ReferenceTypeId::HasSubtype, false),
            )
            .await?;
        let mut parents = rows.iter();
        let first = parents
            .next()
            .filter(|v| {
                v.node_class == NodeClass::DataType
                    && !v.is_forward
                    && v.reference_type_id == ReferenceTypeId::HasSubtype
            })
            .and_then(|v| self.local(&v.node_id))
            .ok_or_else(|| invalid("method type has no unambiguous local parent"))?;
        if parents.next().is_some() || first == *id {
            return Err(invalid("ambiguous method type parent"));
        }
        Ok(first)
    }

    async fn verify_encoding(&mut self, id: &NodeId, declared: &NodeId) -> DriverResult<()> {
        let rows = self
            .browse(
                id,
                BrowseFilter::new(
                    BrowseDirection::Forward,
                    ReferenceTypeId::HasEncoding,
                    false,
                ),
            )
            .await?;
        let mut binary = rows.iter().filter(|r| {
            r.browse_name.namespace_index == 0 && r.browse_name.name.as_ref() == "Default Binary"
        });
        let valid = binary
            .next()
            .filter(|r| {
                r.is_forward
                    && r.node_class == NodeClass::Object
                    && r.reference_type_id == ReferenceTypeId::HasEncoding
            })
            .and_then(|r| self.local(&r.node_id))
            .is_some_and(|target| target == *declared);
        if declared.is_null() || !valid || binary.next().is_some() {
            return Err(invalid(
                "Default Binary differs from the declared encoding node",
            ));
        }
        Ok(())
    }

    /// The returned rows keep the native responses alive only through type compilation.
    async fn definition(&mut self, id: NodeId) -> DriverResult<Row> {
        let parent = self.parent(&id).await?;
        let response = self
            .read(vec![
                ReadValueId::new(id.clone(), AttributeId::BrowseName),
                ReadValueId::new(id.clone(), AttributeId::IsAbstract),
                ReadValueId::new(id.clone(), AttributeId::DataTypeDefinition),
            ])
            .await?;
        let mut fields = response.iter();
        let Some(Variant::QualifiedName(label)) = fields.next().and_then(value) else {
            return Err(invalid("missing Method DataType BrowseName"));
        };
        if !matches!(fields.next().and_then(value), Some(Variant::Boolean(false))) {
            return Err(invalid("abstract or unreadable Method DataType"));
        }
        let name = name(label.name.as_ref())?;
        let definition = match fields.next().and_then(value) {
            Some(Variant::ExtensionObject(body)) if !body.is_null() => Some(
                DataTypeDefinition::try_from(body.clone())
                    .map_err(|_| invalid("unknown Method DataTypeDefinition body"))?,
            ),
            _ if scalar(&parent).is_some() => None,
            _ => return Err(invalid("missing Method DataTypeDefinition")),
        };
        if let Some(DataTypeDefinition::Structure(data)) = &definition {
            if data.base_data_type != parent
                || !matches!(
                    data.structure_type,
                    StructureType::Structure | StructureType::StructureWithOptionalFields
                )
            {
                return Err(invalid(
                    "unsupported union, subtyped value or conflicting structure parent",
                ));
            }
            self.verify_encoding(&id, &data.default_encoding_id).await?;
        }
        Ok(Row {
            id,
            parent,
            name,
            definition,
        })
    }

    /// Iterate only the closure rooted in this selected signature. Every reference,
    /// attribute and dependency consumes the original operation's deadline and quota.
    pub(super) async fn types(
        &mut self,
        inputs: &mut [Argument],
        outputs: &mut [Argument],
    ) -> DriverResult<(Vec<Dependency>, Option<Schema>)> {
        let mut queued = HashSet::new();
        let mut todo = VecDeque::new();
        let mut rows = BTreeMap::<String, Row>::new();
        let budget = self
            .session
            .encoding_context()
            .read()
            .allocation_budget()
            .clone();
        let mut lease = ByteLease::new(budget.clone());
        let mut fields = 0usize;
        let push = |id: NodeId,
                    queued: &mut HashSet<NodeId>,
                    todo: &mut VecDeque<NodeId>|
         -> DriverResult<()> {
            if scalar(&id).is_some() || id == DataTypeId::Enumeration || id == DataTypeId::Structure
            {
                return Ok(());
            }
            if id.namespace == 0 {
                return Err(invalid("unsupported built-in Method argument type"));
            }
            if queued.insert(id.clone()) {
                if queued.len() > MAX_TYPES {
                    return Err(invalid("too many Method type dependencies"));
                }
                todo.push_back(id);
            }
            Ok(())
        };
        for item in inputs
            .iter()
            .chain(outputs.iter())
            .filter(|a| a.data_type.is_none())
        {
            push(self.resolve(&item.type_id)?, &mut queued, &mut todo)?;
        }
        if todo.is_empty() {
            if inputs
                .iter()
                .chain(outputs.iter())
                .any(|v| v.data_type.is_none())
            {
                return Err(invalid("abstract Method argument type"));
            }
            return Ok((Vec::new(), None));
        }
        let mut parents = ParentIds::new(&budget);
        charge(&mut lease, 65536)?;
        while let Some(id) = todo.pop_front() {
            let key = self.stable(&id)?;
            let row = self.definition(id).await?;
            let base = self.stable(&row.parent)?;
            parents = parents.add_type(&row.id, &row.parent).map_err(native)?;
            push(row.parent.clone(), &mut queued, &mut todo)?;
            let count = match &row.definition {
                Some(DataTypeDefinition::Structure(value)) => {
                    value.fields.as_ref().map_or(0, Vec::len)
                }
                Some(DataTypeDefinition::Enum(value)) => value.fields.as_ref().map_or(0, Vec::len),
                None => 0,
            };
            fields = fields.saturating_add(count);
            if fields > MAX_FIELDS {
                return Err(invalid("too many Method data fields"));
            }
            self.consume(count)?;
            charge(
                &mut lease,
                4096 + (key.len() + base.len()) * 8 + count * 1024,
            )?;
            if let Some(DataTypeDefinition::Structure(value)) = &row.definition {
                for field in value.fields.iter().flatten() {
                    charge(&mut lease, self.stable(&field.data_type)?.len() * 6)?;
                    push(field.data_type.clone(), &mut queued, &mut todo)?;
                }
            }
            rows.insert(key, row);
        }
        let mut codes = HashMap::new();
        for (key, row) in &rows {
            let primitive = match &row.definition {
                Some(DataTypeDefinition::Enum(_)) if row.parent == DataTypeId::Enumeration => {
                    Some(DataType::Int32)
                }
                Some(DataTypeDefinition::Structure(_)) => None,
                None => scalar(&row.parent),
                _ => {
                    return Err(invalid(
                        "enumeration parent does not match the native declaration",
                    ))
                }
            };
            codes.insert(key.clone(), primitive);
        }
        for item in inputs
            .iter_mut()
            .chain(outputs.iter_mut())
            .filter(|v| v.data_type.is_none())
        {
            item.data_type = *codes
                .get(&item.type_id)
                .ok_or_else(|| invalid("missing argument type"))?;
        }
        let mut builder = TypeTreeBuilder::new(parents);
        let mut definitions = Vec::with_capacity(rows.len());
        for (type_id, row) in rows {
            let base_type_id = self.stable(&row.parent)?;
            let (definition, info): (Definition, TypeInfo) = match row.definition {
                None => (
                    Definition::Scalar {
                        data_type: scalar(&row.parent)
                            .ok_or_else(|| invalid("missing scalar base"))?,
                    },
                    GenericTypeInfo::new(false).into(),
                ),
                Some(DataTypeDefinition::Enum(data)) => {
                    let mut literals = Vec::new();
                    for item in data.fields.iter().flatten() {
                        literals.push(Literal {
                            name: name(item.name.as_ref())?,
                            value: i32::try_from(item.value)
                                .map_err(|_| invalid("enumeration value outside Int32"))?,
                        });
                    }
                    literals.sort_by_key(|item| item.value);
                    if literals.is_empty() {
                        return Err(invalid("empty Method enumeration"));
                    }
                    (
                        Definition::Enumeration { literals },
                        EnumTypeInfo::try_from(data).map_err(native)?.into(),
                    )
                }
                Some(DataTypeDefinition::Structure(data)) => {
                    let optional_fields =
                        data.structure_type == StructureType::StructureWithOptionalFields;
                    let encoding_id = self.stable(&data.default_encoding_id)?;
                    let mut members = Vec::new();
                    for item in data.fields.iter().flatten() {
                        let target = self.stable(&item.data_type)?;
                        let kind = match scalar(&item.data_type) {
                            Some(builtin) => Some(builtin),
                            None => *codes
                                .get(&target)
                                .ok_or_else(|| invalid("missing nested field type"))?,
                        };
                        members.push(Member {
                            field: Argument {
                                name: name(item.name.as_ref())?,
                                type_id: target,
                                data_type: kind,
                                optional: item.is_optional,
                                value_rank: item.value_rank,
                                dimensions: item.array_dimensions.clone().unwrap_or_default(),
                            },
                            max_string_length: item.max_string_length,
                        });
                    }
                    let ids = DecodeScope::new(&budget);
                    let binary_id = data.default_encoding_id.try_clone(&ids).map_err(native)?;
                    let label = DecodeScope::new(&budget);
                    label
                        .reserve_array::<u8>(row.name.capacity())
                        .map_err(native)?;
                    let info = StructTypeInfo::from_definition(
                        data,
                        label.finish(row.name.clone()),
                        ids.finish(EncodingIds {
                            binary_id,
                            ..Default::default()
                        }),
                        false,
                        &row.id,
                        builder.parent_ids(),
                    )
                    .map_err(native)?;
                    (
                        Definition::Structure {
                            encoding_id,
                            optional_fields,
                            fields: members,
                        },
                        info.into(),
                    )
                }
            };
            builder = builder.add_type(&row.id, info).map_err(native)?;
            definitions.push(Dependency {
                type_id,
                base_type_id,
                name: row.name,
                definition,
            });
        }
        let tree = builder.finish().map_err(native)?;
        let mut context = {
            let active = self.session.encoding_context().read();
            if !active.namespaces().preserves_indices_of(&self.namespaces) {
                return Err(invalid("Method type table changed during preflight"));
            }
            ContextOwned::new_default(self.namespaces.clone(), active.options().clone())
        };
        // A nested concrete field calls back into the current context by DataType ID.
        // Register this invocation's tree locally, without touching the live session.
        context.set_dynamic_types(tree.clone()).map_err(native)?;
        self.consume(0)?;
        Ok((
            definitions,
            Some(Schema {
                tree,
                context,
                _charge: lease,
            }),
        ))
    }
}
