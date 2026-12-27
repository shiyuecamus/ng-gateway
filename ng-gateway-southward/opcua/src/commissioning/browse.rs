//! Expand only one selected branch. Never create a subscription or read process values here.

use super::{invalid, Connection};
use crate::model::{scalar, value, Model};
use ng_gateway_models::commissioning::{Entry, EntryKind};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::commissioning::{directory::Directory, opcua_method_identity, Context, Limits},
};
use opcua_client::{browser::BrowseFilter, Session};
use opcua_types::{
    AttributeId, DataValue, NodeClass, NodeId, ReadValueId, ReferenceDescription, ReferenceTypeId,
    VariableId, Variant,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use tokio_util::sync::CancellationToken;

/// One outstanding Browse and at most one continuation are retained for this session.
/// Absent or zero operation limits leave the conservative client ceiling in effect.
#[derive(Default)]
pub(super) struct OperationLimits {
    max_read: usize,
    max_browse: Option<u32>,
    continuations: Option<u16>,
}

impl OperationLimits {
    pub(super) async fn read(session: &Session, context: &Context) -> DriverResult<Self> {
        let mut model = Model::new(session, context.deadline, CancellationToken::new(), 3, 1, 1)?;
        let items = [
            VariableId::ServerServerCapabilitiesOperationLimitsMaxNodesPerRead,
            VariableId::ServerServerCapabilitiesOperationLimitsMaxNodesPerBrowse,
            VariableId::ServerServerCapabilitiesMaxBrowseContinuationPoints,
        ]
        .into_iter()
        .map(|node| ReadValueId::new_value(node.into()))
        .collect();
        let results = model.read(items).await?;
        let mut rows = results.iter();
        let max_read = match rows.next().and_then(value) {
            Some(Variant::UInt32(n)) if *n != 0 => (*n as usize).min(256),
            _ => 64,
        };
        let max_browse = match rows.next().and_then(value) {
            Some(Variant::UInt32(n)) if *n != 0 => Some(*n),
            _ => None,
        };
        let continuations = match rows.next().and_then(value) {
            Some(Variant::UInt16(n)) if *n != 0 => Some(*n),
            _ => None,
        };
        Ok(Self {
            max_read,
            max_browse,
            continuations,
        })
    }
}

fn identifier(label: &str, id: &str) -> String {
    let prefix: String = label
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
        .take(40)
        .collect();
    if !prefix.is_empty() && prefix.len() == label.len() {
        return prefix;
    }
    let digest = Sha256::digest(id.as_bytes());
    format!("ua_{}_{}", prefix, hex::encode(&digest[..8]))
}

fn branch(id: String, label: String, parent: &str) -> Entry {
    Entry {
        native_id: id,
        parent: parent.into(),
        label,
        purpose: EntryKind::Branch,
        key: None,
        data_type: None,
        unit: None,
        readable: false,
        writable: false,
        configuration: json!({}),
        sample: None,
        unavailable: None,
    }
}

const VARIABLE: [AttributeId; 6] = [
    AttributeId::DataType,
    AttributeId::ValueRank,
    AttributeId::AccessLevel,
    AttributeId::UserAccessLevel,
    AttributeId::MinimumSamplingInterval,
    AttributeId::ArrayDimensions,
];

/// Server capability and this user's permission are separate. Neither enables control.
fn variable(model: &Model<'_>, entry: &mut Entry, attributes: &[&DataValue]) -> DriverResult<()> {
    let kind = match value(attributes[0]) {
        Some(Variant::NodeId(node)) => Some(node.as_ref()),
        _ => None,
    };
    let rank = match value(attributes[1]) {
        Some(Variant::Int32(rank)) => Some(*rank),
        _ => None,
    };
    let bits = |item: &DataValue| match value(item) {
        Some(Variant::Byte(level)) => Some(*level),
        _ => None,
    };
    let native = bits(attributes[2]);
    let user = bits(attributes[3]);
    let granted = native.zip(user).map_or(0, |(a, b)| a & b);
    let sampling = match value(attributes[4]) {
        Some(Variant::Double(v)) if v.is_finite() => Some(*v),
        _ => None,
    };
    let dimensions = match value(attributes[5]) {
        Some(Variant::Array(array)) => match array.values() {
            opcua_types::array::values::Values::UInt32(axis) if axis.len() <= 16 => {
                Some(axis.as_slice())
            }
            _ => None,
        },
        _ => None,
    };
    entry.purpose = EntryKind::Point;
    entry.key = Some(identifier(&entry.label, &entry.native_id));
    entry.data_type = kind.and_then(scalar);
    entry.readable = granted & 1 != 0;
    entry.writable = granted & 2 != 0;
    entry.configuration = json!({"nodeId":entry.native_id,"typeId":kind.map(|id|model.stable(id)).transpose()?,
        "valueRank":rank,"dimensions":dimensions,"accessLevel":native,"userAccessLevel":user,"minimumSamplingInterval":sampling});
    entry.unavailable = if rank != Some(-1) {
        Some("unsupported_variable_rank".into())
    } else if entry.data_type.is_none() {
        Some("unsupported_native_type".into())
    } else if !entry.readable && !entry.writable {
        Some("no_effective_access".into())
    } else {
        None
    };
    Ok(())
}

async fn inspect(
    connection: &Connection,
    model: &mut Model<'_>,
    root: &NodeId,
    refs: &[&ReferenceDescription],
    context: &Context,
    output: &mut Directory,
) -> DriverResult<()> {
    let parent = model.stable(root)?;
    let mut reads = Vec::with_capacity(refs.len() * VARIABLE.len());
    let mut rows = Vec::with_capacity(refs.len());
    for reference in refs {
        let Some(id) = model.local(&reference.node_id) else {
            let mut remote = branch(
                reference.node_id.to_string(),
                reference.display_name.text.as_ref().to_owned(),
                &parent,
            );
            if remote.label.is_empty() {
                remote.label = remote.native_id.clone();
            }
            remote.unavailable = Some("external_or_unresolved_namespace".into());
            output.push(remote, 8192, context)?;
            continue;
        };
        let native = model.stable(&id)?;
        let name = reference.display_name.text.as_ref();
        let name = if name.is_empty() {
            reference.browse_name.name.as_ref()
        } else {
            name
        };
        let mut row = branch(
            native,
            name.chars().filter(|c| !c.is_control()).take(256).collect(),
            &parent,
        );
        if row.label.is_empty() {
            row.label = row.native_id.chars().take(256).collect();
        }
        if reference.node_class == NodeClass::Variable {
            reads.extend(
                VARIABLE
                    .iter()
                    .map(|&attr| ReadValueId::new(id.clone(), attr)),
            );
        }
        rows.push((row, id, *reference));
    }
    let values = model.read(reads).await?;
    let mut fields = values.iter();
    for (mut entry, id, reference) in rows {
        context.remaining()?;
        match reference.node_class {
            NodeClass::Variable => {
                let attrs: Vec<_> = fields.by_ref().take(VARIABLE.len()).collect();
                if attrs.len() != VARIABLE.len() {
                    return Err(invalid("missing variable attributes"));
                }
                variable(model, &mut entry, &attrs)?;
                entry.configuration["serverUri"] = json!(connection.server);
            }
            NodeClass::Object | NodeClass::ObjectType => {
                let class = model
                    .local(&reference.type_definition)
                    .filter(|id| !id.is_null())
                    .map(|node| model.stable(&node))
                    .transpose()?;
                let device = class
                    .as_deref()
                    .is_some_and(|value| value == "nsu=http://opcfoundation.org/UA/DI/;i=1002");
                if device {
                    entry.purpose = EntryKind::Device;
                }
                entry.configuration = json!({"nodeId":entry.native_id,"nodeClass":format!("{:?}",reference.node_class),
                    "typeDefinition":class,"maxNodesPerBrowse":connection.limits.max_browse,"maxBrowseContinuations":connection.limits.continuations});
            }
            NodeClass::Method => {
                entry.purpose = EntryKind::Action;
                entry.native_id =
                    opcua_method_identity(&connection.server, &parent, &entry.native_id);
                entry.key = Some(identifier(&entry.label, &entry.native_id));
                if reference.reference_type_id != ReferenceTypeId::HasComponent {
                    entry.unavailable = Some("unverified_component_relationship".into());
                } else {
                    match model.signature(&connection.server, root, &id).await {
                        Ok((signature, permitted)) => {
                            entry.configuration = json!({"kind":"opcua_method","signature":signature,"userExecutable":permitted});
                            entry.writable = permitted;
                            entry.unavailable = if !permitted {
                                Some("method_execution_denied".into())
                            } else {
                                None
                            };
                        }
                        Err(DriverError::ValidationError(reason)) => {
                            entry.unavailable = Some(reason)
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            _ => entry.unavailable = Some("not_an_instance".into()),
        }
        let heap = entry.parent.capacity()
            + entry.native_id.capacity()
            + entry.label.capacity()
            + ng_gateway_sdk::ffi::wire::encoded_len(131072, &entry.configuration)
                .map_err(|_| DriverError::DataAdmission)?
                .saturating_mul(12)
            + 1024;
        output.push(entry, heap, context)?;
    }
    Ok(())
}

pub(super) async fn children(
    connection: &Connection,
    parent: &str,
    context: &Context,
    limits: Limits,
    used: &mut u32,
    output: &mut Directory,
) -> DriverResult<()> {
    let remaining = limits
        .work
        .checked_sub(*used)
        .ok_or(DriverError::DataAdmission)?;
    let cancel = CancellationToken::new();
    let mut model = Model::new(
        &connection.session,
        context.deadline,
        cancel.clone(),
        remaining,
        connection.limits.max_read,
        limits.page,
    )?;
    let parent = if parent.is_empty() { "i=85" } else { parent };
    let root = model.resolve(parent)?;
    let execute = async {
        let refs = model
            .browse(&root, BrowseFilter::new_hierarchical())
            .await?;
        let mut seen = HashSet::new();
        let mut chunk = Vec::with_capacity(32);
        for reference in refs.iter() {
            if !reference.is_forward
                || reference.node_id.node_id == root && reference.node_id.server_index == 0
            {
                continue;
            }
            if !seen.insert((&reference.node_id, &reference.reference_type_id)) {
                continue;
            }
            chunk.push(reference);
            if chunk.len() == 32 {
                inspect(connection, &mut model, &root, &chunk, context, output).await?;
                chunk.clear();
            }
        }
        if !chunk.is_empty() {
            inspect(connection, &mut model, &root, &chunk, context, output).await?;
        }
        Ok::<_, DriverError>(())
    };
    {
        tokio::pin!(execute);
        tokio::select! {
            biased;
            _=context.cancel.cancelled()=>{cancel.cancel();let _retired=execute.await;return Err(DriverError::ServiceUnavailable);}
            result=&mut execute=>result?,
        }
    }
    *used = limits.work - model.remaining();
    Ok(())
}
