use crate::diagnostics::namespace::{NamespaceMetadata, VisibleNamespaces};
use crate::node_manager::{
    metadata::{ExternalReferenceRequest, NodeMetadata},
    ParsedReadValueId,
};
use ng_gateway_runtime::admission::{future::AdmittedFuture, ByteBudget};
use opcua_types::{
    admission::{cloning::AdmittedClone, DecodeScope, Decoded},
    array::Array,
    EncodingResult, Error, UAString,
};
use std::{fmt::Write, sync::Arc, time::Duration};

use async_trait::async_trait;
use opcua_core::trace_read_lock;
use opcua_nodes::DefaultTypeTree;
use serde::{Deserialize, Serialize};

use crate::node_manager::{
    impl_translate_browse_paths_using_browse, BrowseNode, BrowsePathItem, DynNodeManager,
    NodeManager, NodeManagerBuilder, NodeManagersRef, ReadNode, RequestContext, ServerContext,
    SyncSampler,
};
use opcua_nodes::AccessLevel;
use opcua_types::extension_object::ExtensionObject;
use opcua_types::{
    AccessLevelExType, AttributeId, BrowseDirection, DataTypeId, DataValue, DateTime,
    ExpandedNodeId, IdType, LocalizedText, NodeClass, NodeId, ObjectId, ObjectTypeId,
    QualifiedName, ReferenceDescription, ReferenceTypeId, StatusCode, TimestampsToReturn,
    VariableTypeId, Variant,
};

/// Node manager handling nodes in the server hierarchy that are not part of the
/// core namespace, and that are somehow dynamic. This includes the node for each namespace,
/// session diagnostics, etc.
pub struct DiagnosticsNodeManager {
    sampler: SyncSampler,
    node_managers: NodeManagersRef,
    namespace_index: u16,
}

/*
The diagnostics node manager is a simple example of a node manager that
obtains its structure from somewhere else. Specifically in this case,
the structure is virtual, and obtained from the current server state.

In order to allow this the node manager cannot be based on the in-memory node manager,
which allows for static hierarchies only.

We want to produce consistent node IDs without a cache, so we use opaque node IDs to
make identifiers that describe where to find the data. That way we can handle Read's
of nodes without explicitly storing each node ID.
*/

use crate::node_manager::reference_queue::ReferenceQueue;

/// Borrow namespace facts directly from the original opaque NodeId backing.
#[derive(Serialize, Deserialize, Debug)]
struct NamespaceNode<'a> {
    /// Exact URI borrowed from the original admitted request or provider facts.
    #[serde(borrow)]
    namespace: &'a str,
    /// Optional exact property name, without a separate deserialization allocation.
    #[serde(borrow)]
    property: Option<&'a str>,
}

/// Preserve the original postcard variant and field order for stable diagnostics identities.
#[derive(Serialize, Deserialize, Debug)]
enum DiagnosticsNode<'a> {
    /// A namespace or its fixed named property.
    Namespace(#[serde(borrow)] NamespaceNode<'a>),
}

impl DiagnosticsNode<'_> {
    /// Admit exact official postcard output before encoding into its real retained backing.
    fn encode(&self, namespace: u16, scope: DecodeScope) -> EncodingResult<Decoded<NodeId>> {
        let Self::Namespace(value) = self;
        let bound = value
            .namespace
            .len()
            .checked_add(value.property.map_or(0, str::len))
            .and_then(|length| length.checked_add(32))
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let size = postcard::experimental::serialized_size(self)
            .map_err(|_| StatusCode::BadEncodingError)?;
        if size > bound {
            return Err(StatusCode::BadInternalError.into());
        }
        let mut bytes = scope.vector::<u8>(size)?;
        bytes.resize(size, 0);
        let written =
            postcard::to_slice(self, &mut bytes).map_err(|_| StatusCode::BadEncodingError)?;
        if written.len() != size {
            return Err(StatusCode::BadInternalError.into());
        }
        Ok(scope.finish(NodeId {
            namespace,
            identifier: opcua_types::Identifier::ByteString(opcua_types::ByteString::from(bytes)),
        }))
    }
}

impl<'a> TryFrom<&'a NodeId> for DiagnosticsNode<'a> {
    type Error = StatusCode;
    /// Validate a complete borrowed identity without allocating decoded strings.
    fn try_from(id: &'a NodeId) -> Result<Self, Self::Error> {
        let opcua_types::Identifier::ByteString(value) = &id.identifier else {
            return Err(StatusCode::BadNodeIdUnknown);
        };
        let bytes = value.value.as_deref().ok_or(StatusCode::BadNodeIdUnknown)?;
        let (value, remaining) =
            postcard::take_from_bytes::<Self>(bytes).map_err(|_| StatusCode::BadNodeIdUnknown)?;
        if !remaining.is_empty() {
            return Err(StatusCode::BadNodeIdUnknown);
        }
        Ok(value)
    }
}

/// Builder for the diagnostics node manager.
pub struct DiagnosticsNodeManagerBuilder;

impl NodeManagerBuilder for DiagnosticsNodeManagerBuilder {
    fn build(self: Box<Self>, context: ServerContext) -> EncodingResult<Arc<DynNodeManager>> {
        Ok(Arc::new(DiagnosticsNodeManager::new(context)?))
    }
}

impl DiagnosticsNodeManager {
    pub(crate) fn new(context: ServerContext) -> EncodingResult<Self> {
        let namespace_index = {
            let mut type_tree = context.type_tree.write();
            type_tree
                .namespaces_mut()
                .add_namespace(context.info.application_uri.as_ref())?
        };
        Ok(Self {
            sampler: SyncSampler::new(&context.info.allocation_budget)?,
            node_managers: context.node_managers.clone(),
            namespace_index,
        })
    }

    /// Build one actual namespace-node result directly in the original request domain.
    fn namespace_node_metadata(
        &self,
        ns: &NamespaceMetadata,
        mask: opcua_types::BrowseDescriptionResultMask,
        budget: &ByteBudget,
    ) -> EncodingResult<Decoded<NodeMetadata>> {
        let node = DiagnosticsNode::Namespace(NamespaceNode {
            namespace: &ns.namespace_uri,
            property: None,
        })
        .encode(self.namespace_index, DecodeScope::new(budget))?;
        let scope = DecodeScope::new(budget);
        let browse_name =
            if mask.contains(opcua_types::BrowseDescriptionResultMask::RESULT_MASK_BROWSE_NAME) {
                QualifiedName {
                    namespace_index: ns.namespace_index,
                    name: UAString::copy_from(&ns.namespace_uri, &scope)?,
                }
            } else {
                QualifiedName::null()
            };
        let display_name =
            if mask.contains(opcua_types::BrowseDescriptionResultMask::RESULT_MASK_DISPLAY_NAME) {
                LocalizedText {
                    locale: UAString::from(""),
                    text: UAString::copy_from(&ns.namespace_uri, &scope)?,
                }
            } else {
                LocalizedText::null()
            };
        let metadata = NodeMetadata {
            node_id: ExpandedNodeId::new(scope.adopt(node)?),
            type_definition: ExpandedNodeId::new(ObjectTypeId::NamespaceMetadataType),
            browse_name,
            display_name,
            node_class: NodeClass::Object,
        };
        Ok(scope.finish(metadata))
    }

    /// Encode the original property identity and admit requested variable facts before construction.
    fn property_node_metadata(
        &self,
        namespace: &str,
        name: &str,
        mask: opcua_types::BrowseDescriptionResultMask,
        budget: &ByteBudget,
    ) -> EncodingResult<Decoded<NodeMetadata>> {
        let node = DiagnosticsNode::Namespace(NamespaceNode {
            namespace,
            property: Some(name),
        })
        .encode(self.namespace_index, DecodeScope::new(budget))?;
        let scope = DecodeScope::new(budget);
        let browse_name =
            if mask.contains(opcua_types::BrowseDescriptionResultMask::RESULT_MASK_BROWSE_NAME) {
                QualifiedName {
                    namespace_index: 0,
                    name: UAString::copy_from(name, &scope)?,
                }
            } else {
                QualifiedName::null()
            };
        let display_name =
            if mask.contains(opcua_types::BrowseDescriptionResultMask::RESULT_MASK_DISPLAY_NAME) {
                LocalizedText {
                    locale: UAString::from(""),
                    text: UAString::copy_from(name, &scope)?,
                }
            } else {
                LocalizedText::null()
            };
        let metadata = NodeMetadata {
            node_id: ExpandedNodeId::new(scope.adopt(node)?),
            type_definition: VariableTypeId::PropertyType.into(),
            browse_name,
            display_name,
            node_class: NodeClass::Variable,
        };
        Ok(scope.finish(metadata))
    }

    fn browse_namespaces(
        &self,
        node_to_browse: &mut BrowseNode,
        type_tree: &DefaultTypeTree,
        namespaces: &VisibleNamespaces,
    ) -> EncodingResult<()> {
        // Only hierarchical references in this case, so we can check for that first.
        if !matches!(
            node_to_browse.browse_direction(),
            BrowseDirection::Forward | BrowseDirection::Both
        ) {
            return Ok(());
        }

        if !node_to_browse.allows_reference_type(&ReferenceTypeId::HasComponent.into(), type_tree) {
            return Ok(());
        }

        let budget = node_to_browse.allocation_budget().clone();
        let mut cp = ReferenceQueue::new(&budget)?;

        let ordered = namespaces.ordered()?;
        for namespace in ordered.as_ref() {
            if namespace.namespace_index == 0 {
                continue;
            }
            let scope = DecodeScope::new(&budget);
            let metadata = scope.adopt(self.namespace_node_metadata(
                namespace,
                node_to_browse.result_mask(),
                &budget,
            )?)?;
            let reference = ReferenceDescription {
                reference_type_id: ReferenceTypeId::HasComponent.into(),
                is_forward: true,
                node_id: metadata.node_id,
                browse_name: metadata.browse_name,
                display_name: metadata.display_name,
                node_class: metadata.node_class,
                type_definition: metadata.type_definition,
            };
            if let Some(remainder) = node_to_browse.add(type_tree, scope.finish(reference))? {
                cp.push(remainder)?;
            }
        }

        if !cp.is_empty() {
            node_to_browse.set_next_continuation_point(DecodeScope::new(&budget).finish(cp))?;
        }
        Ok(())
    }

    fn is_valid_property(prop: &str) -> bool {
        matches!(
            prop,
            "DefaultAccessRestrictions"
                | "DefaultRolePermissions"
                | "DefaultUserRolePermissions"
                | "IsNamespaceSubset"
                | "NamespacePublicationDate"
                | "NamespaceUri"
                | "NamespaceVersion"
                | "StaticNodeIdTypes"
                | "StaticNumericNodeIdRange"
                | "StaticStringNodeIdPattern"
        )
    }

    fn browse_namespace_metadata_node(
        &self,
        node_to_browse: &mut BrowseNode,
        type_tree: &DefaultTypeTree,
        meta: &NamespaceMetadata,
    ) -> EncodingResult<()> {
        let budget = node_to_browse.allocation_budget().clone();
        let mut cp = ReferenceQueue::new(&budget)?;

        if matches!(
            node_to_browse.browse_direction(),
            BrowseDirection::Forward | BrowseDirection::Both
        ) {
            if node_to_browse.allows_reference_type(&ReferenceTypeId::HasProperty.into(), type_tree)
                && node_to_browse.allows_node_class(NodeClass::Variable)
            {
                for prop in [
                    "DefaultAccessRestrictions",
                    "DefaultRolePermissions",
                    "DefaultUserRolePermissions",
                    "IsNamespaceSubset",
                    "NamespacePublicationDate",
                    "NamespaceUri",
                    "NamespaceVersion",
                    "StaticNodeIdTypes",
                    "StaticNumericNodeIdRange",
                    "StaticStringNodeIdPattern",
                ] {
                    let scope = DecodeScope::new(&budget);
                    let metadata = scope.adopt(self.property_node_metadata(
                        &meta.namespace_uri,
                        prop,
                        node_to_browse.result_mask(),
                        &budget,
                    )?)?;
                    let reference = ReferenceDescription {
                        reference_type_id: ReferenceTypeId::HasProperty.into(),
                        is_forward: true,
                        node_id: metadata.node_id,
                        browse_name: metadata.browse_name,
                        display_name: metadata.display_name,
                        node_class: metadata.node_class,
                        type_definition: metadata.type_definition,
                    };
                    if let Some(remainder) =
                        node_to_browse.add(type_tree, scope.finish(reference))?
                    {
                        cp.push(remainder)?;
                    }
                }
            }

            if node_to_browse
                .allows_reference_type(&ReferenceTypeId::HasTypeDefinition.into(), type_tree)
            {
                let scope = DecodeScope::new(&budget);
                let ref_desc = ReferenceDescription {
                    reference_type_id: ReferenceTypeId::HasTypeDefinition.into(),
                    is_forward: true,
                    node_id: ObjectTypeId::NamespaceMetadataType.into(),
                    browse_name: QualifiedName {
                        namespace_index: 0,
                        name: UAString::copy_from("NamespaceMetadataType", &scope)?,
                    },
                    display_name: LocalizedText {
                        locale: UAString::from(""),
                        text: UAString::copy_from("NamespaceMetadataType", &scope)?,
                    },
                    node_class: NodeClass::ObjectType,
                    type_definition: ExpandedNodeId::null(),
                };
                if let Some(c) = node_to_browse.add(type_tree, scope.finish(ref_desc))? {
                    cp.push(c)?;
                }
            }
        }

        if matches!(
            node_to_browse.browse_direction(),
            BrowseDirection::Inverse | BrowseDirection::Both
        ) {
            let scope = DecodeScope::new(&budget);
            let ref_desc = ReferenceDescription {
                reference_type_id: ReferenceTypeId::HasComponent.into(),
                is_forward: false,
                node_id: ObjectId::ServerNamespaces.into(),
                browse_name: QualifiedName {
                    namespace_index: 0,
                    name: UAString::copy_from("Namespaces", &scope)?,
                },
                display_name: LocalizedText {
                    locale: UAString::from(""),
                    text: UAString::copy_from("Namespaces", &scope)?,
                },
                node_class: NodeClass::Object,
                type_definition: ObjectTypeId::NamespacesType.into(),
            };
            if let Some(c) = node_to_browse.add(type_tree, scope.finish(ref_desc))? {
                cp.push(c)?;
            }
        }

        if !cp.is_empty() {
            node_to_browse.set_next_continuation_point(DecodeScope::new(&budget).finish(cp))?;
        }
        Ok(())
    }

    fn browse_namespace_property_node(
        &self,
        node_to_browse: &mut BrowseNode,
        type_tree: &DefaultTypeTree,
        meta: &NamespaceMetadata,
    ) -> EncodingResult<()> {
        let budget = node_to_browse.allocation_budget().clone();
        let mut cp = ReferenceQueue::new(&budget)?;

        if matches!(
            node_to_browse.browse_direction(),
            BrowseDirection::Forward | BrowseDirection::Both
        ) {
            let scope = DecodeScope::new(&budget);
            let ref_desc = ReferenceDescription {
                reference_type_id: ReferenceTypeId::HasTypeDefinition.into(),
                is_forward: true,
                node_id: VariableTypeId::PropertyType.into(),
                browse_name: QualifiedName {
                    namespace_index: 0,
                    name: UAString::copy_from("PropertyType", &scope)?,
                },
                display_name: LocalizedText {
                    locale: UAString::from(""),
                    text: UAString::copy_from("PropertyType", &scope)?,
                },
                node_class: NodeClass::VariableType,
                type_definition: ExpandedNodeId::null(),
            };
            if let Some(c) = node_to_browse.add(type_tree, scope.finish(ref_desc))? {
                cp.push(c)?;
            }
        }

        if matches!(
            node_to_browse.browse_direction(),
            BrowseDirection::Inverse | BrowseDirection::Both
        ) {
            let scope = DecodeScope::new(&budget);
            let metadata = scope.adopt(self.namespace_node_metadata(
                meta,
                node_to_browse.result_mask(),
                &budget,
            )?)?;
            let reference = ReferenceDescription {
                reference_type_id: ReferenceTypeId::HasComponent.into(),
                is_forward: false,
                node_id: metadata.node_id,
                browse_name: metadata.browse_name,
                display_name: metadata.display_name,
                node_class: metadata.node_class,
                type_definition: metadata.type_definition,
            };
            if let Some(remainder) = node_to_browse.add(type_tree, scope.finish(reference))? {
                cp.push(remainder)?;
            }
        }

        if !cp.is_empty() {
            node_to_browse.set_next_continuation_point(DecodeScope::new(&budget).finish(cp))?;
        }
        Ok(())
    }

    fn browse_namespace_node(
        &self,
        node_to_browse: &mut BrowseNode,
        type_tree: &DefaultTypeTree,
        namespaces: &VisibleNamespaces,
        ns_node: &NamespaceNode<'_>,
    ) -> EncodingResult<()> {
        let Some(namespace) = namespaces.get(ns_node.namespace) else {
            node_to_browse.set_status(StatusCode::BadNodeIdUnknown);
            return Ok(());
        };

        node_to_browse.set_status(StatusCode::Good);
        if ns_node.property.is_some() {
            self.browse_namespace_property_node(node_to_browse, type_tree, namespace)?;
        } else {
            self.browse_namespace_metadata_node(node_to_browse, type_tree, namespace)?;
        }
        Ok(())
    }

    fn read_namespace_metadata_node(
        &self,
        timestamps: TimestampsToReturn,
        node: &ParsedReadValueId,
        namespace: &NamespaceMetadata,
        budget: &ByteBudget,
    ) -> EncodingResult<Decoded<DataValue>> {
        let scope = DecodeScope::new(budget);
        let value = match node.attribute_id {
            AttributeId::NodeId => {
                scope.reserve_array::<NodeId>(1)?;
                Variant::NodeId(Box::new(node.node_id.try_clone(&scope)?))
            }
            AttributeId::NodeClass => Variant::Int32(NodeClass::Object as i32),
            AttributeId::BrowseName => {
                scope.reserve_array::<QualifiedName>(1)?;
                Variant::QualifiedName(Box::new(QualifiedName {
                    namespace_index: namespace.namespace_index,
                    name: UAString::copy_from(&namespace.namespace_uri, &scope)?,
                }))
            }
            AttributeId::DisplayName => {
                scope.reserve_array::<LocalizedText>(1)?;
                Variant::LocalizedText(Box::new(LocalizedText {
                    locale: UAString::from(""),
                    text: UAString::copy_from(&namespace.namespace_uri, &scope)?,
                }))
            }
            AttributeId::EventNotifier => Variant::Byte(0),
            AttributeId::WriteMask | AttributeId::UserWriteMask => Variant::UInt32(0),
            _ => {
                return Err(Error::new(
                    StatusCode::BadAttributeIdInvalid,
                    "Namespace metadata attribute is unavailable",
                ))
            }
        };
        Ok(scope.finish(DataValue {
            value: Some(value),
            status: Some(StatusCode::Good),
            source_timestamp: None,
            server_timestamp: matches!(
                timestamps,
                TimestampsToReturn::Server | TimestampsToReturn::Both
            )
            .then(DateTime::now),
            ..Default::default()
        }))
    }

    fn read_namespace_property_node(
        &self,
        timestamps: TimestampsToReturn,
        node: &ParsedReadValueId,
        namespace: &NamespaceMetadata,
        property: &str,
        budget: &ByteBudget,
    ) -> EncodingResult<Decoded<DataValue>> {
        if !Self::is_valid_property(property) {
            return Err(Error::new(
                StatusCode::BadNodeIdUnknown,
                "Unknown namespace metadata property",
            ));
        }
        let scope = DecodeScope::new(budget);
        let is_array = matches!(
            property,
            "DefaultRolePermissions"
                | "DefaultUserRolePermissions"
                | "StaticNodeIdTypes"
                | "StaticNumericNodeIdRange"
        );
        let value = match node.attribute_id {
            AttributeId::NodeId => {
                scope.reserve_array::<NodeId>(1)?;
                Variant::NodeId(Box::new(node.node_id.try_clone(&scope)?))
            }
            AttributeId::NodeClass => Variant::Int32(NodeClass::Variable as i32),
            AttributeId::BrowseName => {
                scope.reserve_array::<QualifiedName>(1)?;
                Variant::QualifiedName(Box::new(QualifiedName {
                    namespace_index: 0,
                    name: UAString::copy_from(property, &scope)?,
                }))
            }
            AttributeId::DisplayName => {
                scope.reserve_array::<LocalizedText>(1)?;
                Variant::LocalizedText(Box::new(LocalizedText {
                    locale: UAString::from(""),
                    text: UAString::copy_from(property, &scope)?,
                }))
            }
            AttributeId::Value => match property {
                "DefaultAccessRestrictions" => namespace.default_access_restrictions.bits().into(),
                "DefaultRolePermissions" | "DefaultUserRolePermissions" => {
                    let roles = if property == "DefaultRolePermissions" {
                        &namespace.default_role_permissions
                    } else {
                        &namespace.default_user_role_permissions
                    };
                    match roles {
                        None => Variant::Empty,
                        Some(roles) => {
                            scope.reserve_array::<Array>(1)?;
                            let mut values = scope.vector::<ExtensionObject>(roles.len())?;
                            for role in roles {
                                values.push(ExtensionObject::build(
                                    DecodeScope::new(budget),
                                    |scope| role.try_clone(scope),
                                )?);
                            }
                            Variant::Array(Box::new(Array::from(values)))
                        }
                    }
                }
                "IsNamespaceSubset" => namespace.is_namespace_subset.into(),
                "NamespacePublicationDate" => match namespace.namespace_publication_date {
                    None => Variant::Empty,
                    Some(value) => {
                        scope.reserve_array::<DateTime>(1)?;
                        Variant::DateTime(Box::new(value))
                    }
                },
                "NamespaceUri" => {
                    Variant::String(UAString::copy_from(&namespace.namespace_uri, &scope)?)
                }
                "NamespaceVersion" | "StaticStringNodeIdPattern" => {
                    let value = if property == "NamespaceVersion" {
                        &namespace.namespace_version
                    } else {
                        &namespace.static_string_node_id_pattern
                    };
                    match value {
                        None => Variant::Empty,
                        Some(value) => Variant::String(UAString::copy_from(value, &scope)?),
                    }
                }
                "StaticNodeIdTypes" => match &namespace.static_node_id_types {
                    None => Variant::Empty,
                    Some(types) => {
                        scope.reserve_array::<Array>(1)?;
                        let mut values = scope.vector::<i32>(types.len())?;
                        values.extend(types.iter().map(|value| *value as i32));
                        Variant::Array(Box::new(Array::from(values)))
                    }
                },
                "StaticNumericNodeIdRange" => match &namespace.static_numeric_node_id_range {
                    None => Variant::Empty,
                    Some(ranges) => {
                        scope.reserve_array::<Array>(1)?;
                        let mut values = scope.vector::<UAString>(ranges.len())?;
                        for range in ranges {
                            let capacity = range.axes().len().checked_mul(22).ok_or_else(|| {
                                Error::new(
                                    StatusCode::BadEncodingLimitsExceeded,
                                    "Numeric range text bound overflow",
                                )
                            })?;
                            scope.reserve_array::<u8>(capacity)?;
                            let mut text = String::new();
                            text.try_reserve_exact(capacity).map_err(|_| {
                                Error::new(
                                    StatusCode::BadOutOfMemory,
                                    "Cannot allocate admitted range text",
                                )
                            })?;
                            if text.capacity() != capacity {
                                return Err(Error::new(
                                    StatusCode::BadInternalError,
                                    "Range text backing differs from its plan",
                                ));
                            }
                            write!(&mut text, "{range}").map_err(|_| {
                                Error::new(
                                    StatusCode::BadEncodingError,
                                    "Cannot format numeric range",
                                )
                            })?;
                            values.push(UAString::from(text));
                        }
                        Variant::Array(Box::new(Array::from(values)))
                    }
                },
                _ => {
                    return Err(Error::new(
                        StatusCode::BadNodeIdUnknown,
                        "Unknown namespace metadata property",
                    ))
                }
            },
            AttributeId::DataType => {
                let data_type = match property {
                    "DefaultAccessRestrictions" => DataTypeId::AccessRestrictionType,
                    "DefaultRolePermissions" | "DefaultUserRolePermissions" => {
                        DataTypeId::RolePermissionType
                    }
                    "IsNamespaceSubset" => DataTypeId::Boolean,
                    "NamespacePublicationDate" => DataTypeId::DateTime,
                    "NamespaceUri" | "NamespaceVersion" | "StaticStringNodeIdPattern" => {
                        DataTypeId::String
                    }
                    "StaticNodeIdTypes" => DataTypeId::IdType,
                    "StaticNumericNodeIdRange" => DataTypeId::NumericRange,
                    _ => {
                        return Err(Error::new(
                            StatusCode::BadNodeIdUnknown,
                            "Unknown namespace metadata data type",
                        ))
                    }
                };
                scope.reserve_array::<NodeId>(1)?;
                Variant::NodeId(Box::new(data_type.into()))
            }
            AttributeId::ValueRank => Variant::Int32(if is_array { 1 } else { -1 }),
            AttributeId::ArrayDimensions if is_array => {
                scope.reserve_array::<Array>(1)?;
                let mut dimensions = scope.vector::<u32>(1)?;
                dimensions.push(0);
                Variant::Array(Box::new(Array::from(dimensions)))
            }
            AttributeId::ArrayDimensions => Variant::Empty,
            AttributeId::AccessLevel | AttributeId::UserAccessLevel => {
                Variant::Byte(AccessLevel::CURRENT_READ.bits())
            }
            AttributeId::AccessLevelEx => {
                Variant::UInt32(AccessLevelExType::CurrentRead.bits() as u32)
            }
            AttributeId::MinimumSamplingInterval => Variant::Double(0.0),
            AttributeId::Historizing => Variant::Boolean(false),
            AttributeId::WriteMask | AttributeId::UserWriteMask => Variant::UInt32(0),
            _ => {
                return Err(Error::new(
                    StatusCode::BadAttributeIdInvalid,
                    "Namespace property attribute is unavailable",
                ))
            }
        };
        Ok(scope.finish(DataValue {
            value: Some(value),
            status: Some(StatusCode::Good),
            source_timestamp: None,
            server_timestamp: matches!(
                timestamps,
                TimestampsToReturn::Server | TimestampsToReturn::Both
            )
            .then(DateTime::now),
            ..Default::default()
        }))
    }

    fn read_namespace_node(
        &self,
        timestamps: TimestampsToReturn,
        node: &ParsedReadValueId,
        namespaces: &VisibleNamespaces,
        ns_node: &NamespaceNode<'_>,
        budget: &ByteBudget,
    ) -> EncodingResult<Decoded<DataValue>> {
        let namespace = namespaces
            .get(ns_node.namespace)
            .ok_or(StatusCode::BadNodeIdUnknown)?;
        if let Some(property) = ns_node.property {
            self.read_namespace_property_node(timestamps, node, namespace, property, budget)
        } else {
            self.read_namespace_metadata_node(timestamps, node, namespace, budget)
        }
    }
}

#[async_trait]
impl NodeManager for DiagnosticsNodeManager {
    async fn shutdown(&self) -> opcua_types::EncodingResult<()> {
        self.sampler.shutdown().await
    }

    fn owns_node(&self, id: &NodeId) -> bool {
        id.namespace == self.namespace_index
    }

    fn name(&self) -> &str {
        "diagnostics"
    }

    fn namespaces_for_user(
        &self,
        context: &RequestContext,
    ) -> EncodingResult<opcua_types::admission::buffer::StagedVec<Decoded<NamespaceMetadata>>> {
        let budget = &context.info.allocation_budget;
        let mut values =
            opcua_types::admission::buffer::StagedVec::new(&DecodeScope::new(budget), 1)?;
        values.push_with(|| {
            let scope = DecodeScope::new(budget);
            let mut kinds = scope.vector::<IdType>(1)?;
            kinds.push(IdType::Opaque);
            let value = NamespaceMetadata {
                namespace_uri: String::from(UAString::copy_from(
                    context.info.application_uri.as_ref(),
                    &scope,
                )?),
                is_namespace_subset: Some(false),
                static_node_id_types: Some(kinds),
                namespace_index: self.namespace_index,
                ..Default::default()
            };
            Ok(scope.finish(value))
        })?;
        Ok(values)
    }

    async fn init(
        &self,
        _type_tree: &mut DefaultTypeTree,
        context: ServerContext,
    ) -> opcua_types::EncodingResult<()> {
        let configured = context
            .info
            .config
            .limits
            .subscriptions
            .min_sampling_interval_ms;
        if !configured.is_finite() || configured < 0.0 {
            return Err(opcua_types::Error::new(
                StatusCode::BadOutOfRange,
                "Sampling minimum must be finite and nonnegative",
            ));
        }
        let period = if configured == 0.0 {
            Duration::from_millis(100)
        } else {
            Duration::try_from_secs_f64(configured / 1000.0).map_err(|_| {
                opcua_types::Error::new(
                    StatusCode::BadOutOfRange,
                    "Sampling cadence exceeds the duration domain",
                )
            })?
        };
        self.sampler
            .run(period, Arc::clone(&context.subscriptions))?;
        Ok(())
    }

    fn resolve_external_references<'call, 'item>(
        &'call self,
        context: &'call RequestContext,
        items: &'call mut (dyn Iterator<Item = &'item mut ExternalReferenceRequest> + Send + 'call),
    ) -> EncodingResult<AdmittedFuture<'call, EncodingResult<()>>>
    where
        'item: 'call,
    {
        AdmittedFuture::new(&context.info.allocation_budget, move || async move {
            let mut visible = None;
            for request in items {
                let Ok(DiagnosticsNode::Namespace(node)) =
                    DiagnosticsNode::try_from(request.node_id())
                else {
                    continue;
                };
                if visible.is_none() {
                    visible = Some(VisibleNamespaces::for_user(context, &self.node_managers)?);
                }
                let Some(namespaces) = visible.as_ref() else {
                    return Err(StatusCode::BadInternalError.into());
                };
                let Some(namespace) = namespaces.get(node.namespace) else {
                    continue;
                };
                let metadata = if let Some(property) = node.property {
                    if !Self::is_valid_property(property) {
                        continue;
                    }
                    self.property_node_metadata(
                        node.namespace,
                        property,
                        request.result_mask(),
                        request.allocation_budget(),
                    )?
                } else {
                    self.namespace_node_metadata(
                        namespace,
                        request.result_mask(),
                        request.allocation_budget(),
                    )?
                };
                request.set(metadata)?;
            }
            Ok(())
        })
        .ok_or_else(|| StatusCode::BadEncodingLimitsExceeded.into())
    }

    async fn browse(
        &self,
        context: &RequestContext,
        nodes_to_browse: &mut [BrowseNode],
    ) -> Result<(), StatusCode> {
        let mut visible = None;
        for node in nodes_to_browse {
            if let Some(point) = node.take_continuation_point::<ReferenceQueue>() {
                node.set_status(StatusCode::Good);
                let point = point.try_map(|mut queue| {
                    while node.remaining() > 0 {
                        let Some(value) = queue.pop_back() else {
                            break;
                        };
                        node.add_unchecked(value).map_err(|error| error.status())?;
                    }
                    Ok::<_, StatusCode>(queue)
                })?;
                if !point.is_empty() {
                    node.set_next_continuation_point(point)
                        .map_err(|error| error.status())?;
                }
                continue;
            }
            let description = node.description().clone();
            let id = &description.node_id;
            if id.namespace == 0 {
                if id.as_object_id().ok() != Some(ObjectId::ServerNamespaces) {
                    continue;
                }
                if visible.is_none() {
                    visible = Some(VisibleNamespaces::for_user(context, &self.node_managers)?);
                }
                let Some(namespaces) = visible.as_ref() else {
                    return Err(StatusCode::BadInternalError);
                };
                // No user namespace factory runs while this actual type-tree guard is held.
                let type_tree = trace_read_lock!(context.type_tree);
                node.set_status(StatusCode::Good);
                self.browse_namespaces(node, &type_tree, namespaces)?;
            } else if id.namespace == self.namespace_index {
                let Ok(DiagnosticsNode::Namespace(namespace)) = DiagnosticsNode::try_from(id)
                else {
                    node.set_status(StatusCode::BadNodeIdUnknown);
                    continue;
                };
                if visible.is_none() {
                    visible = Some(VisibleNamespaces::for_user(context, &self.node_managers)?);
                }
                let Some(namespaces) = visible.as_ref() else {
                    return Err(StatusCode::BadInternalError);
                };
                let type_tree = trace_read_lock!(context.type_tree);
                self.browse_namespace_node(node, &type_tree, namespaces, &namespace)?;
            }
        }
        Ok(())
    }

    async fn read(
        &self,
        context: &RequestContext,
        _max_age: f64,
        timestamps_to_return: TimestampsToReturn,
        nodes_to_read: &mut [&mut ReadNode],
    ) -> Result<(), StatusCode> {
        let mut visible = None;
        for node in nodes_to_read {
            let budget = node.result.allocation_budget().clone();
            let value = {
                let Ok(DiagnosticsNode::Namespace(namespace)) =
                    DiagnosticsNode::try_from(&node.node().node_id)
                else {
                    node.set_error(StatusCode::BadNodeIdUnknown);
                    continue;
                };
                if visible.is_none() {
                    visible = Some(VisibleNamespaces::for_user(context, &self.node_managers)?);
                }
                let Some(namespaces) = visible.as_ref() else {
                    return Err(StatusCode::BadInternalError);
                };
                self.read_namespace_node(
                    timestamps_to_return,
                    node.node(),
                    namespaces,
                    &namespace,
                    &budget,
                )
            };
            match value {
                Ok(value) => node.set_result(value)?,
                Err(error) => node.set_error(error.status()),
            }
        }
        Ok(())
    }

    async fn translate_browse_paths_to_node_ids(
        &self,
        context: &RequestContext,
        nodes: &mut [&mut BrowsePathItem],
    ) -> Result<(), StatusCode> {
        impl_translate_browse_paths_using_browse(self, context, nodes).await
    }
}

#[cfg(test)]
mod diagnostic_identity_contract_tests {
    use super::*;

    /// The original postcard bytes survive quota refusal/recovery and borrow the actual backing.
    #[test]
    fn diagnostics_identity_preserves_original_wire_borrows_input_and_recovers_quota(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(12).expect("test quota total"))
                .expect("test budget admission")
        };
        let descriptor = DiagnosticsNode::Namespace(NamespaceNode {
            namespace: "urn:fixed",
            property: None,
        });
        let full = budget
            .reserve(12)
            .ok_or("fill exact original identity quota")?;
        let error = descriptor
            .encode(7, DecodeScope::new(&budget))
            .err()
            .ok_or("full original domain encoded new identity backing")?;
        assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
        drop(error);
        drop(full);
        let node = descriptor.encode(7, DecodeScope::new(&budget))?;
        assert_eq!(node.namespace, 7);
        {
            let opcua_types::Identifier::ByteString(value) = &node.identifier else {
                return Err("diagnostics identity changed wire kind".into());
            };
            let bytes = value.value.as_deref().ok_or("missing identity bytes")?;
            assert_eq!(
                bytes,
                &[0, 9, b'u', b'r', b'n', b':', b'f', b'i', b'x', b'e', b'd', 0]
            );
            let DiagnosticsNode::Namespace(value) = DiagnosticsNode::try_from(node.as_ref())?;
            assert_eq!(value.namespace, "urn:fixed");
            assert_eq!(value.property, None);
            let begin = bytes.as_ptr() as usize;
            let actual = value.namespace.as_ptr() as usize;
            assert!(actual >= begin && actual + value.namespace.len() <= begin + bytes.len());
        }
        assert_eq!(
            budget.used_bytes(),
            12 + ByteBudget::control_bytes().expect("root layout")
        );
        drop(node);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Complete identity parsing rejects suffixes, invalid UTF8 and unsupported variants.
    #[test]
    fn diagnostics_identity_rejects_incomplete_or_trailing_input_without_owned_strings() {
        let invalid: &[&[u8]] = &[
            &[
                0, 9, b'u', b'r', b'n', b':', b'f', b'i', b'x', b'e', b'd', 0, 0xa5,
            ],
            &[0, 1, 0xff, 0],
            &[0, 9, b'u'],
            &[1],
        ];
        for bytes in invalid {
            let node = NodeId {
                namespace: 7,
                identifier: opcua_types::Identifier::ByteString(opcua_types::ByteString::from(
                    bytes.to_vec(),
                )),
            };
            assert!(matches!(
                DiagnosticsNode::try_from(&node),
                Err(StatusCode::BadNodeIdUnknown)
            ));
        }
    }
}
