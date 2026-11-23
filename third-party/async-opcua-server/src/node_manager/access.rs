use crate::node_manager::{ParsedReadValueId, ParsedWriteValue, RequestContext};
use opcua_nodes::TypeTree;
use opcua_types::admission::{DecodeScope, Decoded};
use opcua_types::numeric_range::NumericRange;
use opcua_types::EncodingResult;
use opcua_types::{
    AttributeId, DataEncoding, DataTypeId, DataValue, DateTime, StatusCode, TimestampsToReturn,
    Variant, WriteMask,
};
use tracing::debug;

use opcua_nodes::address_space::AddressSpace;
use opcua_nodes::{AccessLevel, HasNodeId, NodeType, Variable};

/// Validate that the user given by `context` can read the value
/// of the given node.
pub fn is_readable(context: &RequestContext, node: &NodeType) -> Result<(), StatusCode> {
    if !user_access_level(context, node).contains(AccessLevel::CURRENT_READ) {
        Err(StatusCode::BadUserAccessDenied)
    } else {
        Ok(())
    }
}

/// Validate that the user given by `context` can write to the
/// attribute given by `attribute_id`.
pub fn is_writable(
    context: &RequestContext,
    node: &NodeType,
    attribute_id: AttributeId,
) -> Result<(), StatusCode> {
    if let (NodeType::Variable(_), AttributeId::Value) = (node, attribute_id) {
        if !user_access_level(context, node).contains(AccessLevel::CURRENT_WRITE) {
            return Err(StatusCode::BadUserAccessDenied);
        }

        Ok(())
    } else {
        let mask_value = match attribute_id {
            // The default address space does not support modifying node class or node id,
            // Custom node managers are allowed to.
            AttributeId::BrowseName => WriteMask::BROWSE_NAME,
            AttributeId::DisplayName => WriteMask::DISPLAY_NAME,
            AttributeId::Description => WriteMask::DESCRIPTION,
            AttributeId::WriteMask => WriteMask::WRITE_MASK,
            AttributeId::UserWriteMask => WriteMask::USER_WRITE_MASK,
            AttributeId::IsAbstract => WriteMask::IS_ABSTRACT,
            AttributeId::Symmetric => WriteMask::SYMMETRIC,
            AttributeId::InverseName => WriteMask::INVERSE_NAME,
            AttributeId::ContainsNoLoops => WriteMask::CONTAINS_NO_LOOPS,
            AttributeId::EventNotifier => WriteMask::EVENT_NOTIFIER,
            AttributeId::Value => WriteMask::VALUE_FOR_VARIABLE_TYPE,
            AttributeId::DataType => WriteMask::DATA_TYPE,
            AttributeId::ValueRank => WriteMask::VALUE_RANK,
            AttributeId::ArrayDimensions => WriteMask::ARRAY_DIMENSIONS,
            AttributeId::AccessLevel => WriteMask::ACCESS_LEVEL,
            AttributeId::UserAccessLevel => WriteMask::USER_ACCESS_LEVEL,
            AttributeId::MinimumSamplingInterval => WriteMask::MINIMUM_SAMPLING_INTERVAL,
            AttributeId::Historizing => WriteMask::HISTORIZING,
            AttributeId::Executable => WriteMask::EXECUTABLE,
            AttributeId::UserExecutable => WriteMask::USER_EXECUTABLE,
            AttributeId::DataTypeDefinition => WriteMask::DATA_TYPE_DEFINITION,
            AttributeId::RolePermissions => WriteMask::ROLE_PERMISSIONS,
            AttributeId::AccessRestrictions => WriteMask::ACCESS_RESTRICTIONS,
            AttributeId::AccessLevelEx => WriteMask::ACCESS_LEVEL_EX,
            _ => return Err(StatusCode::BadNotWritable),
        };

        let write_mask = node.as_node().write_mask();
        if write_mask.is_none() || write_mask.is_some_and(|wm| !wm.contains(mask_value)) {
            return Err(StatusCode::BadNotWritable);
        }
        Ok(())
    }
}

/// Get the effective user access level for `node`.
pub fn user_access_level(context: &RequestContext, node: &NodeType) -> AccessLevel {
    let user_access_level = if let NodeType::Variable(ref node) = node {
        node.user_access_level()
    } else {
        AccessLevel::CURRENT_READ
    };
    context.authenticator.effective_user_access_level(
        &context.token,
        user_access_level,
        node.node_id(),
    )
}

/// Validate that the user given by `context` is allowed to read
/// the value of `node`.
pub fn validate_node_read(
    node: &NodeType,
    context: &RequestContext,
    node_to_read: &ParsedReadValueId,
) -> Result<(), StatusCode> {
    is_readable(context, node)?;

    if node_to_read.attribute_id != AttributeId::Value
        && node_to_read.index_range != NumericRange::default()
    {
        return Err(StatusCode::BadIndexRangeDataMismatch);
    }

    if !is_supported_data_encoding(&node_to_read.data_encoding) {
        debug!(
            "read_node_value result for read node id {}, attribute {:?} is invalid data encoding",
            node_to_read.node_id, node_to_read.attribute_id
        );
        return Err(StatusCode::BadDataEncodingInvalid);
    }

    Ok(())
}

/// Validate `value`, verifying that it can be written as the value of
/// `variable`.
pub fn validate_value_to_write(
    variable: &Variable,
    value: &Variant,
    type_tree: &dyn TypeTree,
) -> Result<(), StatusCode> {
    let value_rank = variable.value_rank();
    let node_data_type = variable.data_type();

    if matches!(value, Variant::Empty) {
        return Ok(());
    }

    if let Some(value_data_type) = value.data_type() {
        let Some(data_type) = value_data_type.try_resolve(type_tree.namespaces()) else {
            return Err(StatusCode::BadTypeMismatch);
        };
        // Value is scalar, check if the data type matches
        let data_type_matches = type_tree.is_subtype_of(&data_type, node_data_type);

        if !data_type_matches {
            if value.is_array() {
                return Err(StatusCode::BadTypeMismatch);
            }
            // Check if the value to write is a byte string and the receiving node type a byte array.
            // This code is a mess just for some weird edge case in the spec that a write from
            // a byte string to a byte array should succeed
            match value {
                Variant::ByteString(_) => {
                    if node_data_type == &DataTypeId::Byte {
                        match value_rank {
                            -2 | -3 | 1 => Ok(()),
                            _ => Err(StatusCode::BadTypeMismatch),
                        }
                    } else {
                        Err(StatusCode::BadTypeMismatch)
                    }
                }
                _ => Ok(()),
            }
        } else {
            Ok(())
        }
    } else {
        Err(StatusCode::BadTypeMismatch)
    }
}

/// Validate that the user given by `context` can write to the attribute given
/// by `node_to_write` on `node`.
pub fn validate_node_write(
    node: &NodeType,
    context: &RequestContext,
    node_to_write: &ParsedWriteValue,
    type_tree: &dyn TypeTree,
) -> Result<(), StatusCode> {
    is_writable(context, node, node_to_write.attribute_id)?;

    if node_to_write.attribute_id != AttributeId::Value && !node_to_write.index_range.is_none() {
        return Err(StatusCode::BadWriteNotSupported);
    }

    let Some(value) = node_to_write.value.value.as_ref() else {
        return Err(StatusCode::BadTypeMismatch);
    };

    // TODO: We should do type validation for every attribute, not just value.
    if let (NodeType::Variable(var), AttributeId::Value) = (node, node_to_write.attribute_id) {
        validate_value_to_write(var, value, type_tree)?;
    }

    Ok(())
}

/// Return `true` if we support the given data encoding.
///
/// We currently only support `Binary`.
pub fn is_supported_data_encoding(data_encoding: &DataEncoding) -> bool {
    matches!(data_encoding, DataEncoding::Binary)
}

/// Invoke `Read` for the given `node_to_read` on `node`.
///
/// This can return a data value containing an error if validation failed.
pub fn read_node_value(
    node: &NodeType,
    context: &RequestContext,
    node_to_read: &ParsedReadValueId,
    max_age: f64,
    timestamps_to_return: TimestampsToReturn,
) -> EncodingResult<Decoded<DataValue>> {
    let Some(attribute) = node.as_node().get_attribute_max_age(
        timestamps_to_return,
        node_to_read.attribute_id,
        &node_to_read.index_range,
        &node_to_read.data_encoding,
        max_age,
    )?
    else {
        return Ok(
            DecodeScope::new(node.as_node().allocation_budget()).finish(DataValue {
                status: Some(StatusCode::BadAttributeIdInvalid),
                ..Default::default()
            }),
        );
    };

    // Authorization changes only inline scalar facts; the actual sampled payload keeps its owner.
    Ok(attribute.map(|mut attribute| {
        if node_to_read.attribute_id == AttributeId::UserAccessLevel {
            if let Some(Variant::Byte(value)) = attribute.value.as_mut() {
                *value = context
                    .authenticator
                    .effective_user_access_level(
                        &context.token,
                        AccessLevel::from_bits_truncate(*value),
                        node.node_id(),
                    )
                    .bits();
            }
        }
        if node_to_read.attribute_id == AttributeId::UserExecutable {
            if let Some(Variant::Boolean(value)) = attribute.value.as_mut() {
                *value &= context
                    .authenticator
                    .is_user_executable(&context.token, node.node_id());
            }
        }
        let value_attribute = matches!(node, NodeType::Variable(_))
            && node_to_read.attribute_id == AttributeId::Value;
        if !value_attribute
            || !matches!(
                timestamps_to_return,
                TimestampsToReturn::Source | TimestampsToReturn::Both
            )
        {
            attribute.source_timestamp = None;
            attribute.source_picoseconds = None;
        }
        if !value_attribute
            || !matches!(
                timestamps_to_return,
                TimestampsToReturn::Server | TimestampsToReturn::Both
            )
        {
            attribute.server_timestamp = None;
            attribute.server_picoseconds = None;
        }
        attribute
    }))
}

/// Invoke `Write` for the given `node_to_write` on `node`.
pub fn write_node_value(
    node: &mut NodeType,
    node_to_write: &ParsedWriteValue,
) -> Result<(), StatusCode> {
    if node_to_write.attribute_id == AttributeId::Value {
        let scope = DecodeScope::new(node.as_node().allocation_budget());
        if let NodeType::Variable(variable) = node {
            let value = Decoded::cloned(&node_to_write.value, scope).map_err(StatusCode::from)?;
            let value = value.map(|mut value| {
                if value.server_timestamp.is_none() {
                    value.server_timestamp = Some(DateTime::now());
                    value.server_picoseconds = None;
                }
                value
            });
            return variable
                .set_data_value_range(value, &node_to_write.index_range)
                .map_err(StatusCode::from);
        }
    }
    node.as_mut_node().set_attribute(
        node_to_write.attribute_id,
        node_to_write
            .value
            .value
            .as_ref()
            .ok_or(StatusCode::BadTypeMismatch)?,
    )
}

/// Resolve and authorize a read in the actual request context, independently of native storage.
pub fn readable_node<'a>(
    space: &'a AddressSpace,
    context: &RequestContext,
    item: &ParsedReadValueId,
) -> Result<&'a NodeType, StatusCode> {
    let node = space
        .find_node(&item.node_id)
        .ok_or(StatusCode::BadNodeIdUnknown)?;
    validate_node_read(node, context, item)?;
    Ok(node)
}

/// Resolve and authorize a mutation before exposing its guarded native fields.
pub fn writable_node<'a>(
    space: &'a mut AddressSpace,
    context: &RequestContext,
    item: &ParsedWriteValue,
    tree: &dyn TypeTree,
) -> Result<&'a mut NodeType, StatusCode> {
    let node = space
        .find_node_mut(&item.node_id)
        .ok_or(StatusCode::BadNodeIdUnknown)?;
    validate_node_write(node, context, item, tree)?;
    Ok(node)
}

/// Apply Server access semantics to a native read; fixed-size error facts allocate no payload.
pub fn read_node(
    space: &AddressSpace,
    context: &RequestContext,
    item: &ParsedReadValueId,
    max_age: f64,
    timestamps: TimestampsToReturn,
) -> EncodingResult<Decoded<DataValue>> {
    match readable_node(space, context, item) {
        Ok(node) => read_node_value(node, context, item, max_age, timestamps),
        Err(status) => Ok(
            DecodeScope::new(space.allocation_budget()).finish(DataValue {
                status: Some(status),
                ..Default::default()
            }),
        ),
    }
}
