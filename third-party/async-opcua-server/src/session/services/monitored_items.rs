use std::sync::Arc;

use crate::{
    node_manager::{
        DynNodeManager, MonitoredItemRef, MonitoredItemUpdateRef, NodeManagers, RequestContext,
    },
    session::{
        message_handler::Request,
        response::Response,
        services::{
            invoke_service_concurrently, invoke_service_concurrently_mut, ServiceCb, ServiceCbRef,
        },
    },
    subscriptions::CreateMonitoredItem,
};
use opcua_types::admission::{DecodeScope, Decoded};
use opcua_types::{
    AttributeId, BrowsePath, CreateMonitoredItemsRequest, CreateMonitoredItemsResponse,
    DataChangeFilter, DeadbandType, DeleteMonitoredItemsRequest, DeleteMonitoredItemsResponse,
    DiagnosticBits, EncodingResult, Error, ModifyMonitoredItemsRequest,
    ModifyMonitoredItemsResponse, MonitoringMode, NodeId, QualifiedName, Range, ReadValueId,
    ReferenceTypeId, RelativePath, RelativePathElement, ResponseHeader, SetMonitoringModeRequest,
    SetMonitoringModeResponse, StatusCode, TimestampsToReturn, UAString, Variant,
};
use tracing::debug_span;
use tracing_futures::Instrument;

use super::{read_values, translate_paths, ReadSettings};

/// Resolve and read EURange through actual typed operations with one original context/deadline.
async fn get_eu_range(
    items: &[(usize, &NodeId)],
    output_count: usize,
    context: &RequestContext,
    managers: &NodeManagers,
) -> EncodingResult<Decoded<Vec<Option<(f64, f64)>>>> {
    let budget = &context.info.allocation_budget;
    let result_scope = DecodeScope::new(budget);
    let mut ranges = result_scope.vector::<Option<(f64, f64)>>(output_count)?;
    ranges.resize(output_count, None);
    if items.is_empty() {
        return Ok(result_scope.finish(ranges));
    }
    let work = DecodeScope::new(budget);
    let mut paths = work.vector::<BrowsePath>(items.len())?;
    for (_, node) in items {
        let mut elements = work.vector::<RelativePathElement>(1)?;
        elements.push(RelativePathElement {
            reference_type_id: ReferenceTypeId::HasProperty.into(),
            is_inverse: false,
            include_subtypes: true,
            target_name: QualifiedName {
                namespace_index: 0,
                name: UAString::copy_from("EURange", &work)?,
            },
        });
        paths.push(BrowsePath {
            starting_node: node.try_clone(&work)?,
            relative_path: RelativePath {
                elements: Some(elements),
            },
        });
    }
    let translated = translate_paths(managers.clone(), context.clone(), &paths).await?;
    if translated.len() != items.len() {
        return Err(Error::new(
            StatusCode::BadInternalError,
            "EURange translation changed original result slots",
        ));
    }
    let mut targets = work.vector::<usize>(items.len())?;
    let mut reads = work.vector::<ReadValueId>(items.len())?;
    for ((index, _), result) in items.iter().zip(translated.iter()) {
        if result.status_code.is_bad() {
            continue;
        }
        let Some(target) = result
            .targets
            .as_deref()
            .and_then(|targets| targets.first())
        else {
            continue;
        };
        if !target.target_id.namespace_uri.is_empty() || target.target_id.server_index != 0 {
            continue;
        }
        targets.push(*index);
        reads.push(ReadValueId {
            node_id: target.target_id.node_id.try_clone(&work)?,
            attribute_id: AttributeId::Value as u32,
            ..Default::default()
        });
    }
    if reads.is_empty() {
        return Ok(result_scope.finish(ranges));
    }
    let read = read_values(
        managers.clone(),
        context.clone(),
        &reads,
        ReadSettings {
            max_age: 0.0,
            timestamps_to_return: TimestampsToReturn::Neither,
            bits: DiagnosticBits::empty(),
            handle: 0,
        },
    )
    .await
    .map_err(|status| Error::new(status, "Typed EURange read failed"))?;
    let values = read.results.as_deref().unwrap_or_default();
    if values.len() != targets.len() {
        return Err(Error::new(
            StatusCode::BadInternalError,
            "EURange read changed original result slots",
        ));
    }
    for (index, value) in targets.into_iter().zip(values) {
        if value.status().is_bad() {
            continue;
        }
        let Some(Variant::ExtensionObject(object)) = value.value.as_ref() else {
            continue;
        };
        let Some(range) = object.inner_as::<Range>() else {
            continue;
        };
        if range.low.is_finite()
            && range.high.is_finite()
            && range.low < range.high
            && (range.high - range.low).is_finite()
        {
            if let Some(target) = ranges.get_mut(index) {
                *target = Some((range.low, range.high));
            }
        }
    }
    Ok(result_scope.finish(ranges))
}

pub(crate) async fn create_monitored_items(
    node_managers: NodeManagers,
    request: Request<CreateMonitoredItemsRequest>,
) -> opcua_types::admission::Decoded<Response> {
    let context = request.context();
    let items_to_create = take_service_items!(
        request,
        request.request.items_to_create,
        request.info.operational_limits.max_monitored_items_per_call
    );
    let (len, publishing_interval) = {
        let Some(cache) = request
            .subscriptions
            .get_session_subscriptions(request.session_id)
        else {
            return service_fault!(request, StatusCode::BadSubscriptionIdInvalid);
        };
        let guard = cache.lock();
        let Some(subscription) = guard.get(request.request.subscription_id) else {
            return service_fault!(request, StatusCode::BadSubscriptionIdInvalid);
        };
        (subscription.len(), subscription.publishing_interval())
    };

    let max_per_sub = request
        .info
        .config
        .limits
        .subscriptions
        .max_monitored_items_per_sub;
    if max_per_sub > 0 && max_per_sub < len + items_to_create.len() {
        return service_fault!(request, StatusCode::BadTooManyMonitoredItems);
    }

    // Try to get EURange for each item with a percent deadband filter.
    let range_scope = DecodeScope::new(request.encoding.allocation_budget());
    let mut items_needing_deadband =
        match range_scope.vector::<(usize, &NodeId)>(items_to_create.len()) {
            Ok(values) => values,
            Err(error) => return service_fault!(request, error.status()),
        };
    for (index, item) in items_to_create.iter().enumerate() {
        let Some(filter) = item
            .requested_parameters
            .filter
            .inner_as::<DataChangeFilter>()
        else {
            continue;
        };

        if filter.deadband_type == DeadbandType::Percent as u32 {
            items_needing_deadband.push((index, &item.item_to_monitor.node_id));
        }
    }
    let ranges = match get_eu_range(
        &items_needing_deadband,
        items_to_create.len(),
        &context,
        &node_managers,
    )
    .await
    {
        Ok(ranges) => ranges,
        Err(error) => return service_fault!(request, error.status()),
    };

    let item_scope = DecodeScope::new(request.encoding.allocation_budget());
    let mut items = match item_scope.vector::<CreateMonitoredItem>(items_to_create.len()) {
        Ok(items) => items,
        Err(error) => return service_fault!(request, error.status()),
    };
    {
        let type_tree = context.get_type_tree_for_user();
        for (index, raw) in items_to_create.into_iter().enumerate() {
            let range = ranges.get(index).copied().flatten();
            let handle = crate::MonitoredItemHandle {
                monitored_item_id: request.info.monitored_item_id_handle.next(),
                subscription_id: request.request.subscription_id,
            };
            match CreateMonitoredItem::new(
                raw,
                handle,
                &request.info,
                crate::subscriptions::MonitoredItemTiming {
                    timestamps_to_return: request.request.timestamps_to_return,
                    publishing_interval,
                },
                type_tree.get(),
                range,
                request.encoding.clone(),
            ) {
                Ok(item) => items.push(item),
                Err(error) => return service_fault!(request, error.status()),
            }
        }
    }

    struct CreateMonitoredItemsServiceCb;

    impl ServiceCb<CreateMonitoredItem> for CreateMonitoredItemsServiceCb {
        async fn call(
            &self,
            items: &mut [&mut CreateMonitoredItem],
            node_manager: &Arc<DynNodeManager>,
            context: RequestContext,
        ) {
            if let Err(e) = node_manager
                .create_monitored_items(&context, items)
                .instrument(
                    debug_span!("CreateMonitoredItems", node_manager = %node_manager.name()),
                )
                .await
            {
                for item in items {
                    item.set_status(e);
                }
            }
        }
    }

    invoke_service_concurrently_mut(
        context.clone(),
        &mut items,
        &node_managers,
        CreateMonitoredItemsServiceCb,
        |node, node_manager| {
            node.status_code() == StatusCode::BadNodeIdUnknown
                && node_manager.owns_node(&node.item_to_monitor().node_id)
        },
    )
    .await;

    let res = match request.subscriptions.create_monitored_items(
        request.session_id,
        request.request.subscription_id,
        &items,
    ) {
        Ok(r) => r,
        // Shouldn't happen, would be due to a race condition. If it does happen we're fine with failing.
        Err(e) => {
            let handles: Vec<_> = items
                .iter()
                .map(|i| {
                    MonitoredItemRef::new(
                        i.handle(),
                        i.item_to_monitor().node_id.clone(),
                        i.item_to_monitor().attribute_id,
                    )
                })
                .collect();
            struct CleanupCb;
            impl ServiceCbRef<MonitoredItemRef> for CleanupCb {
                async fn call(
                    &self,
                    items: &[&MonitoredItemRef],
                    node_manager: &Arc<DynNodeManager>,
                    context: RequestContext,
                ) {
                    node_manager
                        .delete_monitored_items(&context, items)
                        .instrument(
                            debug_span!("DeleteMonitoredItems", node_manager = %node_manager.name()),
                        )
                        .await;
                }
            }
            invoke_service_concurrently(
                context,
                &handles,
                &node_managers,
                CleanupCb,
                |node, node_manager| node_manager.owns_node(node.node_id()),
            )
            .await;

            return service_fault!(request, e);
        }
    };

    let response = res.map(|results| CreateMonitoredItemsResponse {
        response_header: ResponseHeader::new_good(request.request_handle),
        results: Some(results),
        diagnostic_infos: None,
    });
    Response::encode(response.as_ref(), request.request_id, &request.encoding)
}

pub(crate) async fn modify_monitored_items(
    node_managers: NodeManagers,
    request: Request<ModifyMonitoredItemsRequest>,
) -> opcua_types::admission::Decoded<Response> {
    let context = request.context();
    let items_to_modify = take_service_items!(
        request,
        request.request.items_to_modify,
        request.info.operational_limits.max_monitored_items_per_call
    );

    // Call modify first, then only pass successful modify's to the node managers.
    let results = {
        let type_tree = context.get_type_tree_for_user();

        match request.subscriptions.modify_monitored_items(
            request.session_id,
            request.request.subscription_id,
            &request.info,
            request.request.timestamps_to_return,
            items_to_modify,
            type_tree.get(),
        ) {
            Ok(r) => r,
            Err(e) => return service_fault!(request, e),
        }
    };

    struct ModifyMonitoredItemsServiceCb;

    impl ServiceCbRef<MonitoredItemUpdateRef> for ModifyMonitoredItemsServiceCb {
        async fn call(
            &self,
            items: &[&MonitoredItemUpdateRef],
            node_manager: &Arc<DynNodeManager>,
            context: RequestContext,
        ) {
            node_manager
                .modify_monitored_items(&context, items)
                .instrument(
                    debug_span!("ModifyMonitoredItems", node_manager = %node_manager.name()),
                )
                .await;
        }
    }

    invoke_service_concurrently(
        context,
        &results,
        &node_managers,
        ModifyMonitoredItemsServiceCb,
        |node, node_manager| node.status_code().is_good() && node_manager.owns_node(node.node_id()),
    )
    .await;

    Response::encode(
        &(ModifyMonitoredItemsResponse {
            response_header: ResponseHeader::new_good(request.request_handle),
            results: Some(results.into_iter().map(|r| r.into_result()).collect()),
            diagnostic_infos: None,
        }),
        request.request_id,
        &request.encoding,
    )
}

pub(crate) async fn set_monitoring_mode(
    node_managers: NodeManagers,
    request: Request<SetMonitoringModeRequest>,
) -> opcua_types::admission::Decoded<Response> {
    let context = request.context();
    let items = take_service_items!(
        request,
        request.request.monitored_item_ids,
        request.info.operational_limits.max_monitored_items_per_call
    );

    let results = match request.subscriptions.set_monitoring_mode(
        request.session_id,
        request.request.subscription_id,
        request.request.monitoring_mode,
        items,
    ) {
        Ok(r) => r,
        Err(e) => return service_fault!(request, e),
    };

    struct SetMonitoringModeServiceCb {
        mode: MonitoringMode,
    }

    impl ServiceCbRef<(StatusCode, MonitoredItemRef)> for SetMonitoringModeServiceCb {
        async fn call(
            &self,
            items: &[&(StatusCode, MonitoredItemRef)],
            node_manager: &Arc<DynNodeManager>,
            context: RequestContext,
        ) {
            node_manager
                .set_monitoring_mode(
                    &context,
                    self.mode,
                    &items.iter().map(|n| &n.1).collect::<Vec<_>>(),
                )
                .instrument(debug_span!("SetMonitoringMode", node_manager = %node_manager.name()))
                .await;
        }
    }

    invoke_service_concurrently(
        context.clone(),
        &results,
        &node_managers,
        SetMonitoringModeServiceCb {
            mode: request.request.monitoring_mode,
        },
        |node, node_manager| node.0.is_good() && node_manager.owns_node(node.1.node_id()),
    )
    .await;

    Response::encode(
        &(SetMonitoringModeResponse {
            response_header: ResponseHeader::new_good(request.request_handle),
            results: Some(results.into_iter().map(|r| r.0).collect()),
            diagnostic_infos: None,
        }),
        request.request_id,
        &request.encoding,
    )
}

pub(crate) async fn delete_monitored_items(
    node_managers: NodeManagers,
    request: Request<DeleteMonitoredItemsRequest>,
) -> opcua_types::admission::Decoded<Response> {
    let context = request.context();
    let items = take_service_items!(
        request,
        request.request.monitored_item_ids,
        request.info.operational_limits.max_monitored_items_per_call
    );

    let results = match request.subscriptions.delete_monitored_items(
        request.session_id,
        request.request.subscription_id,
        &items,
    ) {
        Ok(r) => r,
        Err(e) => return service_fault!(request, e),
    };

    struct DeleteMonitoredItemsServiceCb;

    impl ServiceCbRef<(StatusCode, MonitoredItemRef)> for DeleteMonitoredItemsServiceCb {
        async fn call(
            &self,
            items: &[&(StatusCode, MonitoredItemRef)],
            node_manager: &Arc<DynNodeManager>,
            context: RequestContext,
        ) {
            node_manager
                .delete_monitored_items(&context, &items.iter().map(|n| &n.1).collect::<Vec<_>>())
                .instrument(
                    debug_span!("DeleteMonitoredItems", node_manager = %node_manager.name()),
                )
                .await;
        }
    }

    invoke_service_concurrently(
        context.clone(),
        &results,
        &node_managers,
        DeleteMonitoredItemsServiceCb,
        |node, node_manager| node.0.is_good() && node_manager.owns_node(node.1.node_id()),
    )
    .await;

    Response::encode(
        &(DeleteMonitoredItemsResponse {
            response_header: ResponseHeader::new_good(request.request_handle),
            results: Some(results.into_iter().map(|r| r.0).collect()),
            diagnostic_infos: None,
        }),
        request.request_id,
        &request.encoding,
    )
}
