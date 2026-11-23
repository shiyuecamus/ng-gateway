//! The implementation of [InMemoryNodeManager], a generic node manager that keeps
//! all its nodes in memory, and delegates implementing
//! details to a type implementing [InMemoryNodeManagerImpl].

use opcua_types::admission::{DecodeScope, Decoded};

mod memory_mgr_impl;
mod simple;

#[cfg(feature = "generated-address-space")]
mod core;

#[cfg(feature = "generated-address-space")]
pub use core::{CoreNodeManager, CoreNodeManagerBuilder, CoreNodeManagerImpl};

pub use memory_mgr_impl::*;
use opcua_core::{trace_read_lock, trace_write_lock};
pub use simple::*;
use tracing::warn;

use std::{collections::HashSet, sync::Arc};

use async_trait::async_trait;

use crate::{
    diagnostics::namespace::NamespaceMetadata,
    node_manager::access::{read_node_value, user_access_level},
    subscriptions::CreateMonitoredItem,
    SubscriptionCache,
};
use opcua_core::sync::RwLock;
use opcua_nodes::{AccessLevel, EventNotifier, NodeType, ReferenceDirection};
use opcua_types::numeric_range::NumericRange;
use opcua_types::{
    argument::Argument, AttributeId, BrowseDirection, DataEncoding, DataValue, EncodingResult,
    ExpandedNodeId, MonitoringMode, NodeId, ReadAnnotationDataDetails, ReadAtTimeDetails,
    ReadEventDetails, ReadProcessedDetails, ReadRawModifiedDetails, ReferenceDescription,
    ReferenceTypeId, StatusCode, TimestampsToReturn, Variant,
};

use super::{
    build::NodeManagerBuilder,
    metadata::{ExternalReferenceRequest, NodeMetadata},
    view::ExternalReference,
    AddNodeItem, AddReferenceItem, BrowseNode, BrowsePathItem, DefaultTypeTree, DeleteNodeItem,
    DeleteReferenceItem, DynNodeManager, HistoryNode, HistoryUpdateDetails, HistoryUpdateNode,
    MethodCall, MonitoredItemRef, MonitoredItemUpdateRef, NodeManager, ParsedReadValueId, ReadNode,
    RegisterNodeItem, RequestContext, ServerContext, WriteNode,
};

use opcua_nodes::address_space::AddressSpace;

use super::reference_queue::ReferenceQueue;

/// A node manager that stores its nodes in an in-memory [AddressSpace]. This
/// only supports a static list of namespaces, and a attributes stored in memory.
///
/// Implementations of custom behavior are provided with a type implementing
/// [InMemoryNodeManagerImpl].
pub struct InMemoryNodeManager<TImpl> {
    address_space: Arc<RwLock<AddressSpace>>,
    namespaces: opcua_nodes::address_space::namespaces::NamespaceOwnership,
    inner: TImpl,
}

/// Builder for the in-memory node manager.
pub struct InMemoryNodeManagerBuilder<T> {
    impl_builder: T,
}

impl<T: InMemoryNodeManagerImplBuilder> InMemoryNodeManagerBuilder<T> {
    /// Create a new in memory node manager builder with the given
    /// builder for the [InMemoryNodeManagerImpl].
    pub fn new(impl_builder: T) -> Self {
        Self { impl_builder }
    }
}

impl<T: InMemoryNodeManagerImplBuilder> NodeManagerBuilder for InMemoryNodeManagerBuilder<T> {
    fn build(self: Box<Self>, context: ServerContext) -> EncodingResult<Arc<DynNodeManager>> {
        let mut address_space = AddressSpace::new(&context.info.allocation_budget);
        let inner = self.impl_builder.build(context, &mut address_space)?;
        Ok(Arc::new(InMemoryNodeManager::new(inner, address_space)))
    }
}

impl<TImpl: InMemoryNodeManagerImpl> InMemoryNodeManager<TImpl> {
    pub(crate) fn new(inner: TImpl, address_space: AddressSpace) -> Self {
        Self {
            namespaces: address_space.namespaces().clone(),
            address_space: Arc::new(RwLock::new(address_space)),
            inner,
        }
    }

    /// Return the inner [InMemoryNodeManagerImpl].
    pub fn inner(&self) -> &TImpl {
        &self.inner
    }

    /// Get the address space.
    pub fn address_space(&self) -> &Arc<RwLock<AddressSpace>> {
        &self.address_space
    }

    /// Get a reference to the namespaces managed by this node manager,
    /// by namespace index.
    pub fn namespaces(&self) -> &opcua_nodes::address_space::namespaces::NamespaceOwnership {
        &self.namespaces
    }

    /// Set the attributes given in `values` and notify any subscriptions
    /// about the changes.
    ///
    /// To set values, use [InMemoryNodeManager::set_values].
    pub fn set_attributes<'a>(
        &self,
        subscriptions: &SubscriptionCache,
        values: impl Iterator<Item = (&'a NodeId, AttributeId, Variant)>,
    ) -> Result<(), StatusCode> {
        let mut address_space = trace_write_lock!(self.address_space);
        let mut output = Vec::new();

        for (id, attribute_id, value) in values {
            let Some(node) = address_space.find_node_mut(id) else {
                return Err(StatusCode::BadNodeIdUnknown);
            };

            let node_mut = node.as_mut_node();
            node_mut.set_attribute(attribute_id, &value)?;
            // Don't notify on changes to event notifier, subscribing to that
            // specific attribute means subscribing to events.
            if attribute_id != AttributeId::EventNotifier {
                output.push((id, attribute_id));
            }
        }

        subscriptions.maybe_notify_source(
            output.into_iter(),
            |node_id, attribute_id, data_encoding| {
                let Some(node) = address_space.find_node(node_id) else {
                    return Ok(None);
                };
                let node_ref = node.as_node();

                node_ref.get_attribute(
                    TimestampsToReturn::Both,
                    attribute_id,
                    &NumericRange::default(),
                    data_encoding,
                )
            },
        )?;

        Ok(())
    }

    /// Apply borrowed source samples in order, admitting complete native copies before retention.
    /// A later failure can leave the successful prefix applied; that prefix is always notified.
    /// Notification failure is reported after the authoritative values have changed.
    pub fn set_values(
        &self,
        subscriptions: &SubscriptionCache,
        values: &[(&NodeId, Option<&NumericRange>, &DataValue)],
    ) -> Result<(), StatusCode> {
        let mut address_space = trace_write_lock!(self.address_space);
        let budget = address_space.allocation_budget().clone();
        let scope = DecodeScope::new(&budget);
        let mut output = scope
            .vector::<(&NodeId, AttributeId)>(values.len())
            .map_err(StatusCode::from)?;
        let mut failure = None;
        for &(id, index_range, value) in values {
            let result = (|| {
                let node = address_space
                    .find_node_mut(id)
                    .ok_or(StatusCode::BadNodeIdUnknown)?;
                match node {
                    NodeType::Variable(variable) => {
                        let sample = Decoded::cloned(value, DecodeScope::new(&budget))
                            .map_err(StatusCode::from)?;
                        variable
                            .set_data_value_range(
                                sample,
                                index_range.unwrap_or(&NumericRange::default()),
                            )
                            .map_err(StatusCode::from)
                    }
                    NodeType::VariableType(variable) => {
                        if index_range.is_some_and(|range| !range.is_none()) {
                            return Err(StatusCode::BadWriteNotSupported);
                        }
                        let sample = Decoded::cloned(value, DecodeScope::new(&budget))
                            .map_err(StatusCode::from)?;
                        variable
                            .set_data_value(Some(sample))
                            .map_err(StatusCode::from)
                    }
                    _ => Err(StatusCode::BadAttributeIdInvalid),
                }
            })();
            match result {
                Ok(()) => output.push((id, AttributeId::Value)),
                Err(status) => {
                    failure = Some(status);
                    break;
                }
            }
        }
        let notified =
            subscriptions.maybe_notify_source(output.into_iter(), |id, attribute, encoding| {
                let Some(node) = address_space.find_node(id) else {
                    return Ok(None);
                };
                node.as_node().get_attribute(
                    TimestampsToReturn::Both,
                    attribute,
                    &NumericRange::default(),
                    encoding,
                )
            });
        if let Some(status) = failure {
            if let Err(notification_status) = notified {
                warn!(%status, %notification_status, "Source batch prefix applied; notification also failed; preserving original update failure");
            }
            return Err(status);
        }
        notified
    }

    /// Browses a single node, returns any external references found.
    fn browse_node(
        address_space: &AddressSpace,
        type_tree: &DefaultTypeTree,
        node: &mut BrowseNode,
        namespaces: &opcua_nodes::address_space::namespaces::NamespaceOwnership,
    ) -> EncodingResult<()> {
        let reference_type = node
            .reference_type_id()
            .as_reference_type_id()
            .ok()
            .map(NodeId::from);
        let reference_type_id = reference_type
            .as_ref()
            .map(|id| (id, node.include_subtypes()));

        let budget = node.allocation_budget().clone();
        let mut cont_point = ReferenceQueue::new(&budget)?;

        let description = node.description().clone();
        let source_node_id = &description.node_id;

        for reference in address_space.reference_graph().find_references(
            source_node_id,
            reference_type_id,
            type_tree,
            node.browse_direction(),
        ) {
            if reference.target_node.is_null() {
                warn!(
                    "Target node in reference from {} of type {} is null",
                    node.node_id(),
                    reference.reference_type
                );
                continue;
            }
            let target_node = address_space.find_node(reference.target_node);
            let Some(target_node) = target_node else {
                if namespaces.uri(reference.target_node.namespace).is_some() {
                    warn!(
                        "Target node {} in reference from {} of type {} does not exist",
                        reference.target_node,
                        node.node_id(),
                        reference.reference_type
                    );
                } else {
                    node.push_external_reference(|scope| {
                        let target = ExpandedNodeId::new(reference.target_node.try_clone(&scope)?);
                        let target = scope.finish(target);
                        let reference_scope = DecodeScope::new(&budget);
                        let reference_type =
                            reference.reference_type.try_clone(&reference_scope)?;
                        ExternalReference::new(
                            target,
                            reference_scope.finish(reference_type),
                            reference.direction,
                        )
                    })?
                }

                continue;
            };

            let scope = DecodeScope::new(&budget);
            let metadata = scope.adopt(NodeMetadata::from_node(
                address_space,
                type_tree,
                target_node,
                node.result_mask(),
                DecodeScope::new(&budget),
            )?)?;
            let ref_desc = ReferenceDescription {
                reference_type_id: reference.reference_type.try_clone(&scope)?,
                is_forward: matches!(reference.direction, ReferenceDirection::Forward),
                node_id: metadata.node_id,
                browse_name: metadata.browse_name,
                display_name: metadata.display_name,
                node_class: metadata.node_class,
                type_definition: metadata.type_definition,
            };
            if let Some(remainder) = node.add(type_tree, scope.finish(ref_desc))? {
                cont_point.push(remainder)?;
            }
        }

        if !cont_point.is_empty() {
            node.set_next_continuation_point(DecodeScope::new(&budget).finish(cont_point))?;
        }
        Ok(())
    }

    fn translate_browse_paths(
        address_space: &AddressSpace,
        type_tree: &DefaultTypeTree,
        context: &RequestContext,
        namespaces: &opcua_nodes::address_space::namespaces::NamespaceOwnership,
        item: &mut BrowsePathItem,
    ) -> EncodingResult<()> {
        if let Some(name) = item.unmatched_browse_name() {
            let is_full_match = address_space
                .find_node(item.node_id())
                .is_some_and(|n| name.is_null() || n.as_node().browse_name() == name);
            if !is_full_match {
                return Ok(());
            } else {
                item.set_browse_name_matched(context.current_node_manager_index);
            }
        }

        let mut matching_nodes = HashSet::new();
        matching_nodes.insert(item.node_id());
        let mut next_matching_nodes = HashSet::new();
        let scope = DecodeScope::new(&context.info.allocation_budget);
        let mut results = opcua_types::admission::buffer::StagedVec::new(
            &scope,
            context.info.allocation_budget.limit(),
        )?;

        for (offset, element) in item.path().iter().enumerate() {
            let depth = offset + 1;
            for node_id in matching_nodes.drain() {
                let reference_filter = {
                    if element.reference_type_id.is_null() {
                        None
                    } else {
                        Some((&element.reference_type_id, element.include_subtypes))
                    }
                };

                for rf in address_space.reference_graph().find_references(
                    node_id,
                    reference_filter,
                    type_tree,
                    if element.is_inverse {
                        BrowseDirection::Inverse
                    } else {
                        BrowseDirection::Forward
                    },
                ) {
                    if !next_matching_nodes.contains(rf.target_node) {
                        let Some(node) = address_space.find_node(rf.target_node) else {
                            if namespaces.uri(rf.target_node.namespace).is_none() {
                                results.push_with(|| {
                                    Ok((rf.target_node, depth, Some(&element.target_name)))
                                })?;
                            }
                            continue;
                        };

                        if element.target_name.is_null()
                            || node.as_node().browse_name() == &element.target_name
                        {
                            next_matching_nodes.insert(rf.target_node);
                            results.push_with(|| Ok((rf.target_node, depth, None)))?;
                        }
                    }
                }
            }
            std::mem::swap(&mut matching_nodes, &mut next_matching_nodes);
        }

        for res in results {
            item.add_element(res.0, res.1, res.2)?;
        }
        Ok(())
    }

    fn validate_history_read_nodes<'a, 'b>(
        &self,
        context: &RequestContext,
        nodes: &'b mut [&'a mut HistoryNode],
        is_for_events: bool,
    ) -> Vec<&'b mut &'a mut HistoryNode> {
        let address_space = trace_read_lock!(self.address_space);
        let mut valid = Vec::with_capacity(nodes.len());

        for history_node in nodes {
            let Some(node) = address_space.find_node(history_node.node_id()) else {
                history_node.set_status(StatusCode::BadNodeIdUnknown);
                continue;
            };

            if is_for_events {
                let NodeType::Object(object) = node else {
                    history_node.set_status(StatusCode::BadHistoryOperationUnsupported);
                    continue;
                };

                if !object
                    .event_notifier()
                    .contains(EventNotifier::HISTORY_READ)
                {
                    history_node.set_status(StatusCode::BadHistoryOperationUnsupported);
                    continue;
                }
            } else {
                let NodeType::Variable(_) = node else {
                    history_node.set_status(StatusCode::BadHistoryOperationUnsupported);
                    continue;
                };

                let user_access_level = user_access_level(context, node);

                if !user_access_level.contains(AccessLevel::HISTORY_READ) {
                    history_node.set_status(StatusCode::BadUserAccessDenied);
                    continue;
                }
            }

            valid.push(history_node);
        }

        valid
    }

    fn validate_history_write_nodes<'a, 'b>(
        &self,
        context: &RequestContext,
        nodes: &'b mut [&'a mut HistoryUpdateNode],
    ) -> Vec<&'b mut &'a mut HistoryUpdateNode> {
        let address_space = trace_read_lock!(self.address_space);
        let mut valid = Vec::with_capacity(nodes.len());

        for history_node in nodes {
            let Some(details) = history_node.details() else {
                history_node.set_status(StatusCode::BadHistoryOperationInvalid);
                continue;
            };
            let Some(node) = address_space.find_node(details.node_id()) else {
                history_node.set_status(StatusCode::BadNodeIdUnknown);
                continue;
            };

            let is_for_events = matches!(
                details,
                HistoryUpdateDetails::DeleteEvent(_) | HistoryUpdateDetails::UpdateEvent(_)
            );

            if is_for_events {
                let NodeType::Object(object) = node else {
                    history_node.set_status(StatusCode::BadHistoryOperationUnsupported);
                    continue;
                };

                if !object
                    .event_notifier()
                    .contains(EventNotifier::HISTORY_WRITE)
                {
                    history_node.set_status(StatusCode::BadHistoryOperationUnsupported);
                    continue;
                }
            } else {
                let NodeType::Variable(_) = node else {
                    history_node.set_status(StatusCode::BadHistoryOperationUnsupported);
                    continue;
                };

                let user_access_level = user_access_level(context, node);

                if !user_access_level.contains(AccessLevel::HISTORY_WRITE) {
                    history_node.set_status(StatusCode::BadUserAccessDenied);
                    continue;
                }
            }

            valid.push(history_node);
        }

        valid
    }

    fn validate_method_calls<'a, 'b, 'request>(
        &self,
        context: &RequestContext,
        methods: &'b mut [&'a mut MethodCall<'request>],
    ) -> EncodingResult<Decoded<Vec<&'b mut &'a mut MethodCall<'request>>>> {
        let address_space = trace_read_lock!(self.address_space);
        let type_tree = trace_read_lock!(context.type_tree);
        let scope = DecodeScope::new(&context.info.allocation_budget);
        let mut valid = scope.vector::<&mut &mut MethodCall<'request>>(methods.len())?;

        let has_component = NodeId::from(ReferenceTypeId::HasComponent);
        let has_property = NodeId::from(ReferenceTypeId::HasProperty);
        for method in methods {
            let Some(method_ref) = address_space
                .reference_graph()
                .find_references(
                    method.object_id(),
                    Some((&has_component, false)),
                    &*type_tree,
                    BrowseDirection::Forward,
                )
                .find(|r| r.target_node == method.method_id())
            else {
                method.set_status(StatusCode::BadMethodInvalid);
                continue;
            };

            let Some(NodeType::Method(method_node)) =
                address_space.find_node(method_ref.target_node)
            else {
                method.set_status(StatusCode::BadMethodInvalid);
                continue;
            };

            if !method_node.user_executable()
                || !context
                    .authenticator
                    .is_user_executable(&context.token, method.method_id())
            {
                method.set_status(StatusCode::BadUserAccessDenied);
                continue;
            }

            let input_arguments = address_space
                .reference_graph()
                .find_references(
                    method.method_id(),
                    Some((&has_property, false)),
                    &*type_tree,
                    BrowseDirection::Forward,
                )
                .filter_map(|reference| address_space.find_node(reference.target_node))
                .find(|node| {
                    let name = node.as_node().browse_name();
                    name.namespace_index == 0 && name.name.as_ref() == "InputArguments"
                });

            // If there are no input arguments, it means the method takes no inputs.
            let Some(input_arguments) = input_arguments else {
                if method.arguments().is_empty() {
                    valid.push(method);
                } else {
                    method.set_status(StatusCode::BadTooManyArguments);
                }
                continue;
            };

            // If the input arguments object is invalid, we pass it along anyway and leave it up to
            // the implementation to validate.
            let NodeType::Variable(arg_var) = input_arguments else {
                method.set_status(StatusCode::BadInternalError);
                continue;
            };
            let metadata = match arg_var.value(
                TimestampsToReturn::Neither,
                &NumericRange::default(),
                &DataEncoding::Binary,
                0.0,
            ) {
                Ok(metadata) => metadata,
                Err(error) => {
                    method.set_status(error.status());
                    continue;
                }
            };
            let Some(Variant::Array(arguments)) = metadata.value.as_ref() else {
                method.set_status(StatusCode::BadInternalError);
                continue;
            };
            let opcua_types::array::values::Values::ExtensionObject(arguments) = arguments.values()
            else {
                method.set_status(StatusCode::BadInternalError);
                continue;
            };
            if arguments
                .iter()
                .any(|argument| argument.inner_as::<Argument>().is_none())
            {
                method.set_status(StatusCode::BadInternalError);
                continue;
            }
            if arguments.len() < method.arguments().len() {
                method.set_status(StatusCode::BadTooManyArguments);
                continue;
            }

            valid.push(method);
        }

        Ok(scope.finish(valid))
    }
}

#[async_trait]
impl<TImpl: InMemoryNodeManagerImpl> NodeManager for InMemoryNodeManager<TImpl> {
    async fn shutdown(&self) -> EncodingResult<()> {
        self.inner.shutdown().await
    }

    fn owns_node(&self, id: &NodeId) -> bool {
        self.namespaces.uri(id.namespace).is_some()
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    #[allow(clippy::await_holding_lock)]
    async fn init(
        &self,
        type_tree: &mut DefaultTypeTree,
        context: ServerContext,
    ) -> opcua_types::EncodingResult<()> {
        // During init we effectively own the address space, so this should be safe.
        let mut address_space = trace_write_lock!(self.address_space);

        self.inner.init(&mut address_space, context).await?;

        address_space.load_into_type_tree(type_tree);
        Ok(())
    }

    fn namespaces_for_user(
        &self,
        context: &RequestContext,
    ) -> opcua_types::EncodingResult<
        opcua_types::admission::buffer::StagedVec<
            opcua_types::admission::Decoded<NamespaceMetadata>,
        >,
    > {
        self.inner.namespaces(&context.info.allocation_budget)
    }

    fn handle_new_node(&self, parent_id: &ExpandedNodeId) -> bool {
        self.inner.handle_new_node(parent_id)
    }

    fn resolve_external_references<'call, 'item>(
        &'call self,
        context: &'call RequestContext,
        items: &'call mut (dyn Iterator<Item = &'item mut ExternalReferenceRequest> + Send + 'call),
    ) -> opcua_types::EncodingResult<
        ng_gateway_runtime::admission::future::AdmittedFuture<'call, EncodingResult<()>>,
    >
    where
        'item: 'call,
    {
        ng_gateway_runtime::admission::future::AdmittedFuture::new(
            &context.info.allocation_budget,
            move || async move {
                let address_space = trace_read_lock!(self.address_space);
                let type_tree = trace_read_lock!(context.type_tree);
                for item in items {
                    let Some(target_node) = address_space.find_node(item.node_id()) else {
                        continue;
                    };
                    let value = NodeMetadata::from_node(
                        &address_space,
                        &type_tree,
                        target_node,
                        item.result_mask(),
                        DecodeScope::new(item.allocation_budget()),
                    )?;
                    item.set(value)?;
                }
                Ok(())
            },
        )
        .ok_or_else(|| StatusCode::BadEncodingLimitsExceeded.into())
    }

    async fn browse(
        &self,
        context: &RequestContext,
        nodes_to_browse: &mut [BrowseNode],
    ) -> Result<(), StatusCode> {
        let address_space = trace_read_lock!(self.address_space);
        let type_tree = trace_read_lock!(context.type_tree);

        for node in nodes_to_browse.iter_mut() {
            if node.node_id().is_null() {
                continue;
            }

            node.set_status(StatusCode::Good);

            if let Some(point) = node.take_continuation_point::<ReferenceQueue>() {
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
            } else {
                Self::browse_node(&address_space, &type_tree, node, &self.namespaces)
                    .map_err(|error| error.status())?;
            }
        }

        Ok(())
    }

    async fn read(
        &self,
        context: &RequestContext,
        max_age: f64,
        timestamps_to_return: TimestampsToReturn,
        nodes_to_read: &mut [&mut ReadNode],
    ) -> Result<(), StatusCode> {
        let scope = DecodeScope::new(&context.info.allocation_budget);
        let mut read_values = scope
            .vector::<&mut ReadNode>(nodes_to_read.len())
            .map_err(StatusCode::from)?;
        {
            let address_space = trace_read_lock!(self.address_space);
            for node in nodes_to_read {
                if node.node().attribute_id == AttributeId::Value {
                    read_values.push(node);
                    continue;
                }

                node.set_result(
                    crate::node_manager::access::read_node(
                        &address_space,
                        context,
                        node.node(),
                        max_age,
                        timestamps_to_return,
                    )
                    .map_err(StatusCode::from)?,
                )?;
            }
        }

        if !read_values.is_empty() {
            let mut ids = scope
                .vector::<&ParsedReadValueId>(read_values.len())
                .map_err(StatusCode::from)?;
            ids.extend(read_values.iter().map(|read| read.node()));
            let values = self
                .inner
                .read_values(
                    context,
                    &self.address_space,
                    &ids,
                    max_age,
                    timestamps_to_return,
                )
                .await
                .map_err(StatusCode::from)?;
            if values.len() != read_values.len() {
                return Err(StatusCode::BadInternalError);
            }
            values.try_map(|values| {
                for (read, value) in read_values.iter_mut().zip(values) {
                    read.set_result(value)?;
                }
                Ok::<(), StatusCode>(())
            })?;
        }

        Ok(())
    }

    async fn translate_browse_paths_to_node_ids(
        &self,
        context: &RequestContext,
        nodes: &mut [&mut BrowsePathItem],
    ) -> Result<(), StatusCode> {
        let address_space = trace_read_lock!(self.address_space);
        let type_tree = trace_read_lock!(context.type_tree);

        for node in nodes {
            Self::translate_browse_paths(
                &address_space,
                &type_tree,
                context,
                &self.namespaces,
                node,
            )
            .map_err(StatusCode::from)?;
        }

        Ok(())
    }

    async fn register_nodes(
        &self,
        context: &RequestContext,
        nodes: &mut [&mut RegisterNodeItem],
    ) -> Result<(), StatusCode> {
        self.inner
            .register_nodes(context, &self.address_space, nodes)
            .await
    }

    async fn unregister_nodes(
        &self,
        context: &RequestContext,
        nodes: &[&NodeId],
    ) -> Result<(), StatusCode> {
        self.inner
            .unregister_nodes(context, &self.address_space, nodes)
            .await
    }

    async fn create_monitored_items(
        &self,
        context: &RequestContext,
        items: &mut [&mut CreateMonitoredItem],
    ) -> Result<(), StatusCode> {
        let mut value_items = Vec::new();
        let mut event_items = Vec::new();

        {
            let address_space = trace_read_lock!(self.address_space);
            for node in items {
                if node.item_to_monitor().attribute_id == AttributeId::Value {
                    value_items.push(node);
                    continue;
                }

                let n = match crate::node_manager::access::readable_node(
                    &address_space,
                    context,
                    node.item_to_monitor(),
                ) {
                    Ok(n) => n,
                    Err(e) => {
                        node.set_status(e);
                        continue;
                    }
                };

                let source = match node.source_read() {
                    Ok(source) => source,
                    Err(error) => {
                        node.set_status(error.status());
                        continue;
                    }
                };
                let read_result =
                    read_node_value(n, context, &source, 0.0, node.timestamps_to_return());
                let read_result = match read_result {
                    Ok(value) => value,
                    Err(error) => {
                        node.set_status(error.status());
                        continue;
                    }
                };

                // Event monitored items are global, so all we need to do is to validate that the
                // node allows subscribing to events.
                if node.item_to_monitor().attribute_id == AttributeId::EventNotifier {
                    let Some(Variant::Byte(notifier)) = &read_result.value else {
                        node.set_status(StatusCode::BadAttributeIdInvalid);
                        continue;
                    };
                    let notifier = EventNotifier::from_bits_truncate(*notifier);
                    if !notifier.contains(EventNotifier::SUBSCRIBE_TO_EVENTS) {
                        node.set_status(StatusCode::BadAttributeIdInvalid);
                        continue;
                    }

                    // No further action beyond just validation.
                    node.set_status(StatusCode::Good);
                    event_items.push(node);
                    continue;
                }

                // This specific status code here means that the value does not exist, so it is
                // more appropriate to not set an initial value.
                if read_result.status() != StatusCode::BadAttributeIdInvalid {
                    if let Err(error) = node.set_initial_source_value(read_result) {
                        node.set_status(error.status());
                        continue;
                    }
                }

                node.set_status(StatusCode::Good);
            }
        }

        if !value_items.is_empty() {
            self.inner
                .create_value_monitored_items(context, &self.address_space, &mut value_items)
                .await;
        }

        if !event_items.is_empty() {
            self.inner
                .create_event_monitored_items(context, &self.address_space, &mut event_items)
                .await;
        }

        Ok(())
    }

    async fn modify_monitored_items(
        &self,
        context: &RequestContext,
        items: &[&MonitoredItemUpdateRef],
    ) {
        let items: Vec<_> = items
            .iter()
            .filter(|it| {
                matches!(
                    it.attribute(),
                    AttributeId::Value | AttributeId::EventNotifier
                )
            })
            .copied()
            .collect();
        self.inner.modify_monitored_items(context, &items).await;
    }

    async fn set_monitoring_mode(
        &self,
        context: &RequestContext,
        mode: MonitoringMode,
        items: &[&MonitoredItemRef],
    ) {
        let items: Vec<_> = items
            .iter()
            .filter(|it| {
                matches!(
                    it.attribute(),
                    AttributeId::Value | AttributeId::EventNotifier
                )
            })
            .copied()
            .collect();
        self.inner.set_monitoring_mode(context, mode, &items).await;
    }

    async fn delete_monitored_items(&self, context: &RequestContext, items: &[&MonitoredItemRef]) {
        let items: Vec<_> = items
            .iter()
            .filter(|it| {
                matches!(
                    it.attribute(),
                    AttributeId::Value | AttributeId::EventNotifier
                )
            })
            .copied()
            .collect();
        self.inner.delete_monitored_items(context, &items).await;
    }

    async fn history_read_raw_modified(
        &self,
        context: &RequestContext,
        details: &ReadRawModifiedDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        let mut nodes = self.validate_history_read_nodes(context, nodes, false);
        self.inner
            .history_read_raw_modified(context, details, &mut nodes, timestamps_to_return)
            .await
    }

    async fn history_read_processed(
        &self,
        context: &RequestContext,
        details: &ReadProcessedDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        let mut nodes = self.validate_history_read_nodes(context, nodes, false);
        self.inner
            .history_read_processed(context, details, &mut nodes, timestamps_to_return)
            .await
    }

    async fn history_read_at_time(
        &self,
        context: &RequestContext,
        details: &ReadAtTimeDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        let mut nodes = self.validate_history_read_nodes(context, nodes, false);
        self.inner
            .history_read_at_time(context, details, &mut nodes, timestamps_to_return)
            .await
    }

    async fn history_read_events(
        &self,
        context: &RequestContext,
        details: &ReadEventDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        let mut nodes = self.validate_history_read_nodes(context, nodes, true);
        self.inner
            .history_read_events(context, details, &mut nodes, timestamps_to_return)
            .await
    }

    async fn history_read_annotations(
        &self,
        context: &RequestContext,
        details: &ReadAnnotationDataDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        let mut nodes = self.validate_history_read_nodes(context, nodes, false);
        self.inner
            .history_read_annotations(context, details, &mut nodes, timestamps_to_return)
            .await
    }

    async fn write(
        &self,
        context: &RequestContext,
        nodes_to_write: &mut [&mut WriteNode],
    ) -> Result<(), StatusCode> {
        self.inner
            .write(context, &self.address_space, nodes_to_write)
            .await
    }

    async fn history_update(
        &self,
        context: &RequestContext,
        nodes: &mut [&mut HistoryUpdateNode],
    ) -> Result<(), StatusCode> {
        let mut nodes = self.validate_history_write_nodes(context, nodes);
        self.inner.history_update(context, &mut nodes).await
    }

    async fn call(
        &self,
        context: &RequestContext,
        methods_to_call: &mut [&mut MethodCall<'_>],
    ) -> Result<(), StatusCode> {
        let to_call = self
            .validate_method_calls(context, methods_to_call)
            .map_err(StatusCode::from)?;
        to_call
            .map_async(|mut to_call, original| async move {
                self.inner
                    .call(context, &self.address_space, &mut to_call)
                    .await
                    .map_err(|status| {
                        opcua_types::Error::new(
                            status,
                            "Native method callback rejected the operation",
                        )
                    })?;
                Ok(DecodeScope::new(&original).finish(()))
            })
            .await
            .map(|_| ())
            .map_err(StatusCode::from)
    }

    /// Add a list of nodes.
    ///
    /// This should create the nodes, or set a failed status as appropriate.
    /// If a node was created, the status should be set to Good.
    async fn add_nodes(
        &self,
        context: &RequestContext,
        nodes_to_add: &mut [&mut AddNodeItem],
    ) -> Result<(), StatusCode> {
        self.inner
            .add_nodes(context, &self.address_space, nodes_to_add)
            .await
    }

    async fn add_references(
        &self,
        context: &RequestContext,
        references_to_add: &mut [&mut AddReferenceItem],
    ) -> Result<(), StatusCode> {
        self.inner
            .add_references(context, &self.address_space, references_to_add)
            .await
    }

    async fn delete_nodes(
        &self,
        context: &RequestContext,
        nodes_to_delete: &mut [&mut DeleteNodeItem],
    ) -> Result<(), StatusCode> {
        self.inner
            .delete_nodes(context, &self.address_space, nodes_to_delete)
            .await
    }

    async fn delete_node_references(
        &self,
        context: &RequestContext,
        to_delete: &[&DeleteNodeItem],
    ) {
        self.inner
            .delete_node_references(context, &self.address_space, to_delete)
            .await
    }

    async fn delete_references(
        &self,
        context: &RequestContext,
        references_to_delete: &mut [&mut DeleteReferenceItem],
    ) -> Result<(), StatusCode> {
        self.inner
            .delete_references(context, &self.address_space, references_to_delete)
            .await
    }
}

#[cfg(test)]
mod history_event_route_contract_tests {
    use super::*;
    use crate::{
        authenticator::UserToken, identity_token::IdentityToken, session::instance::Session,
        ServerBuilder,
    };
    use opcua_nodes::{Base, NodeInsertTarget, ObjectBuilder};
    use opcua_types::{
        ByteString, HistoryReadValueId, LocalizedText, MessageSecurityMode, NodeClass,
        QualifiedName, UAString,
    };
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    /// An application history callback observes only nodes accepted by the actual manager route.
    struct EventHistoryBackend {
        /// Count the actual accepted work delivered by the memory manager.
        selected: AtomicUsize,
    }

    #[async_trait]
    impl InMemoryNodeManagerImpl for EventHistoryBackend {
        async fn shutdown(&self) -> EncodingResult<()> {
            // This deterministic backend owns no background work.
            Ok(())
        }

        async fn init(
            &self,
            _space: &mut AddressSpace,
            _context: ServerContext,
        ) -> EncodingResult<()> {
            Ok(())
        }

        fn name(&self) -> &str {
            "event history route"
        }

        fn namespaces(
            &self,
            budget: &ng_gateway_runtime::admission::ByteBudget,
        ) -> opcua_types::EncodingResult<
            opcua_types::admission::buffer::StagedVec<
                opcua_types::admission::Decoded<NamespaceMetadata>,
            >,
        > {
            opcua_types::admission::buffer::StagedVec::new(&DecodeScope::new(budget), 0)
        }

        async fn history_read_events(
            &self,
            _context: &RequestContext,
            _details: &ReadEventDetails,
            nodes: &mut [&mut &mut HistoryNode],
            _timestamps: TimestampsToReturn,
        ) -> Result<(), StatusCode> {
            self.selected.store(nodes.len(), Ordering::SeqCst);
            for node in nodes {
                node.set_status(StatusCode::GoodNoData);
            }
            Ok(())
        }
    }

    /// Event history must use Object EventNotifier permission rather than Variable access flags.
    #[tokio::test]
    async fn event_history_route_accepts_only_enabled_objects_and_preserves_rejections(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "ng-event-history-route-{}-{stamp}",
            std::process::id()
        ));
        let (server, handle) = ServerBuilder::new_anonymous(
            "event history route",
            ng_gateway_runtime::admission::ByteBudget::try_new(
                ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout")
                    .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("server fixture root admission"),
        )
        .application_uri("urn:ng:event-history:route")
        .pki_dir(&directory)
        .create_sample_keypair(false)
        .build()
        .map_err(std::io::Error::other)?;
        let info = Arc::clone(handle.info());
        let budget = info.allocation_budget.clone();
        let namespaces = info.type_tree.read().namespaces().clone();
        let namespace = namespaces
            .get_index(info.application_uri.as_ref())
            .ok_or("application namespace is missing")?;
        let session = Arc::new(RwLock::new(
            Session::create(
                &info,
                opcua_types::session::SessionAuthenticationToken::new(
                    &NodeId::new(0, 127u32),
                    &info.allocation_budget,
                )
                .expect("fixture credential uses the original domain"),
                7,
                60_000,
                65_536,
                65_536,
                &info.base_endpoint().into(),
                opcua_crypto::SecurityPolicy::None,
                IdentityToken::ImplicitAnonymous,
                None,
                &ByteString::null(),
                &"event history route".into(),
                &Default::default(),
                MessageSecurityMode::None,
            )
            .expect("fixture original domain admits retained Session description"),
        ));
        let operation_received_at = std::time::Instant::now();
        let context = RequestContext {
            current_node_manager_index: 0,
            namespaces,
            operation_received_at: Some(operation_received_at),
            operation_deadline: Some(operation_received_at + Duration::from_secs(1)),
            session,
            session_id: 7,
            authenticator: Arc::clone(&info.authenticator),
            token: UserToken::new("anonymous", &info.allocation_budget)?,
            type_tree: Arc::clone(&info.type_tree),
            type_tree_getter: Arc::clone(&info.type_tree_getter),
            subscriptions: Arc::clone(handle.subscriptions()),
            info: Arc::clone(&info),
        };
        let mut space = AddressSpace::new(&budget);
        space.register_namespace(info.application_uri.as_ref(), namespace)?;
        for (identifier, name, notifier) in [
            (701u32, "enabled", EventNotifier::HISTORY_READ),
            (702u32, "disabled", EventNotifier::empty()),
        ] {
            let object = ObjectBuilder::new(
                {
                    let scope = DecodeScope::new(&budget);
                    let browse_name = QualifiedName {
                        namespace_index: namespace,
                        name: UAString::copy_from(name, &scope)?,
                    };
                    Base::new_full(
                        DecodeScope::new(&budget).finish(NodeId::new(namespace, identifier)),
                        NodeClass::Object,
                        scope.finish(browse_name),
                        DecodeScope::new(&budget).finish(LocalizedText::null()),
                        None,
                        None,
                        None,
                    )
                }?,
                0,
            )?
            .event_notifier(notifier);
            assert!(space.insert(object.try_into()?)?);
        }
        let manager = InMemoryNodeManager::new(
            EventHistoryBackend {
                selected: AtomicUsize::new(0),
            },
            space,
        );
        let mut enabled = HistoryNode::new(
            HistoryReadValueId {
                node_id: NodeId::new(namespace, 701u32),
                ..Default::default()
            },
            true,
            None,
            budget.clone(),
        )?;
        let mut disabled = HistoryNode::new(
            HistoryReadValueId {
                node_id: NodeId::new(namespace, 702u32),
                ..Default::default()
            },
            true,
            None,
            budget.clone(),
        )?;
        let mut missing = HistoryNode::new(
            HistoryReadValueId {
                node_id: NodeId::new(namespace, 799u32),
                ..Default::default()
            },
            true,
            None,
            budget.clone(),
        )?;
        manager
            .history_read_events(
                &context,
                &ReadEventDetails::default(),
                &mut [&mut enabled, &mut disabled, &mut missing],
                TimestampsToReturn::Neither,
            )
            .await?;
        assert_eq!(
            manager.inner().selected.load(Ordering::SeqCst),
            1,
            "enabled event-history Object was not delivered by the actual route"
        );
        assert_eq!(enabled.status(), StatusCode::GoodNoData);
        assert_eq!(
            disabled.status(),
            StatusCode::BadHistoryOperationUnsupported
        );
        assert_eq!(missing.status(), StatusCode::BadNodeIdUnknown);
        drop(enabled);
        drop(disabled);
        drop(missing);
        drop(manager);
        drop(context);
        drop(info);
        drop(handle);
        drop(server);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }
}
