use crate::session::continuation_rollback::ContinuationRollback;
use opcua_types::admission::{buffer::StagedVec, DecodeScope, Decoded};
use opcua_types::{EncodingResult, Error};
use std::hash::BuildHasher;

use tracing::{debug_span, error};
use tracing_futures::Instrument;

use crate::{
    node_manager::{
        resolve_external_references, BrowseNode, BrowsePathItem, NodeManagers, RegisterNodeItem,
        RequestContext,
    },
    session::{message_handler::Request, response::Response},
};
use opcua_types::{
    BrowseDescriptionResultMask, BrowseNextRequest, BrowseNextResponse, BrowsePathResult,
    BrowsePathTarget, BrowseRequest, BrowseResponse, BrowseResult, ByteString, NodeId,
    RegisterNodesRequest, RegisterNodesResponse, ResponseHeader, StatusCode,
    TranslateBrowsePathsToNodeIdsRequest, TranslateBrowsePathsToNodeIdsResponse,
    UnregisterNodesRequest, UnregisterNodesResponse,
};

pub(crate) async fn browse(
    node_managers: NodeManagers,
    request: Request<BrowseRequest>,
) -> Decoded<Response> {
    let context = request.context();
    let inputs = take_service_items!(
        request,
        request.request.nodes_to_browse,
        request.info.operational_limits.max_nodes_per_browse
    );
    if !request.request.view.view_id.is_null() || !request.request.view.timestamp.is_null() {
        return service_fault!(request, StatusCode::BadViewIdUnknown);
    }
    let maximum = if request.request.requested_max_references_per_node == 0 {
        request
            .info
            .operational_limits
            .max_references_per_browse_node
    } else {
        request
            .info
            .operational_limits
            .max_references_per_browse_node
            .min(request.request.requested_max_references_per_node as usize)
    };
    let result = async {
        let budget = request.encoding.allocation_budget().clone();
        let count = inputs.len();
        let mut rollback = ContinuationRollback::new(&request.session, &budget, count)?;
        let mut nodes = StagedVec::new(&DecodeScope::new(&budget), count)?;
        nodes.reserve(count)?;
        for (index, input) in inputs.into_iter().enumerate() {
            nodes.push_with(|| {
                BrowseNode::new(
                    Decoded::cloned(&input, DecodeScope::new(&budget))?,
                    maximum,
                    index,
                )
            })?;
        }
        let results =
            execute_browse_nodes(&node_managers, &context, nodes, count, &mut rollback).await?;
        let scope = DecodeScope::new(&budget);
        let mut values = scope.vector::<BrowseResult>(count)?;
        for value in results {
            values.push(scope.adopt(value.ok_or(StatusCode::BadInternalError)?)?);
        }
        let message = scope.finish(BrowseResponse {
            response_header: ResponseHeader::new_good(request.request_handle),
            results: Some(values),
            diagnostic_infos: None,
        });
        let response = Response::encode(message.as_ref(), request.request_id, &request.encoding);
        if response.encoding_error().is_none() {
            rollback.commit();
        }
        Ok::<_, Error>(response)
    }
    .await;
    match result {
        Ok(response) => response,
        Err(error) => service_fault!(request, error.status()),
    }
}

pub(crate) async fn browse_next(
    node_managers: NodeManagers,
    request: Request<BrowseNextRequest>,
) -> Decoded<Response> {
    let context = request.context();
    let inputs = take_service_items!(
        request,
        request.request.continuation_points,
        request.info.operational_limits.max_nodes_per_browse
    );
    let result = async {
        let budget = request.encoding.allocation_budget().clone();
        let count = inputs.len();
        if request.request.release_continuation_points {
            for key in &inputs {
                let point = {
                    request
                        .session
                        .write()
                        .browse_continuation_points
                        .remove(key.as_ref())
                };
                // Cleanup needs no fresh allocation at full quota and invokes no capture while locked.
                drop(point);
            }
            return Ok(Response::encode(
                &BrowseNextResponse {
                    response_header: ResponseHeader::new_good(request.request_handle),
                    results: Some(Vec::new()),
                    diagnostic_infos: None,
                },
                request.request_id,
                &request.encoding,
            ));
        }
        let mut rollback = ContinuationRollback::new(&request.session, &budget, count)?;
        let mut nodes = StagedVec::new(&DecodeScope::new(&budget), count)?;
        nodes.reserve(count)?;
        let mut missing = StagedVec::new(&DecodeScope::new(&budget), count)?;
        missing.fill_with(count, || Ok(false))?;
        for (index, key) in inputs.into_iter().enumerate() {
            let point = {
                request
                    .session
                    .write()
                    .browse_continuation_points
                    .remove(key.as_ref())
            };
            if let Some(point) = point {
                nodes.push_with(|| BrowseNode::from_continuation_point(point, index))?;
            } else {
                missing.as_mut()[index] = true;
            }
        }
        let mut results =
            execute_browse_nodes(&node_managers, &context, nodes, count, &mut rollback).await?;
        for (index, absent) in missing.as_slice().iter().enumerate() {
            if *absent {
                results.as_mut()[index] = Some(DecodeScope::new(&budget).finish(BrowseResult {
                    status_code: StatusCode::BadContinuationPointInvalid,
                    continuation_point: ByteString::null(),
                    references: None,
                }));
            }
        }
        let scope = DecodeScope::new(&budget);
        let mut values = scope.vector::<BrowseResult>(count)?;
        for value in results {
            values.push(scope.adopt(value.ok_or(StatusCode::BadInternalError)?)?);
        }
        let message = scope.finish(BrowseNextResponse {
            response_header: ResponseHeader::new_good(request.request_handle),
            results: Some(values),
            diagnostic_infos: None,
        });
        let response = Response::encode(message.as_ref(), request.request_id, &request.encoding);
        if response.encoding_error().is_none() {
            rollback.commit();
        }
        Ok::<_, Error>(response)
    }
    .await;
    match result {
        Ok(response) => response,
        Err(error) => service_fault!(request, error.status()),
    }
}

/// Drive the actual manager sequence with original-domain node/result/index staging.
async fn execute_browse_nodes(
    node_managers: &NodeManagers,
    original_context: &RequestContext,
    mut nodes: StagedVec<BrowseNode>,
    count: usize,
    rollback: &mut ContinuationRollback,
) -> EncodingResult<StagedVec<Option<Decoded<BrowseResult>>>> {
    let budget = original_context.namespaces.allocation_budget().clone();
    let last = node_managers
        .len()
        .checked_sub(1)
        .ok_or(StatusCode::BadInternalError)?;
    let mut results = StagedVec::new(&DecodeScope::new(&budget), count)?;
    results.fill_with(count, || Ok(None))?;
    let mut batch = StagedVec::new(&DecodeScope::new(&budget), count)?;
    batch.reserve(count)?;
    let mut context = original_context.clone();
    for (manager_index, manager) in node_managers.iter().enumerate() {
        context.current_node_manager_index = manager_index;
        let mut index = 0;
        while let Some(node) = nodes.as_slice().get(index) {
            if node.start_node_manager <= manager_index {
                let node = nodes
                    .swap_remove(index)
                    .ok_or(StatusCode::BadInternalError)?;
                batch.push_with(|| Ok(node))?;
            } else {
                index += 1;
            }
        }
        if batch.as_slice().is_empty() {
            continue;
        }
        if let Err(status) = manager
            .browse(&context, batch.as_mut())
            .instrument(debug_span!("Browse continuation work", node_manager = %manager.name()))
            .await
        {
            for node in batch.as_mut() {
                if manager.owns_node(node.node_id()) {
                    node.set_status(status);
                }
            }
        }
        while !batch.as_slice().is_empty() {
            let node = batch
                .swap_remove(batch.as_slice().len() - 1)
                .ok_or(StatusCode::BadInternalError)?;
            if node.is_completed() {
                let (result, index) = node
                    .prepare_result(manager_index, node_managers.len())?
                    .register(&context.session, rollback)?;
                results.as_mut()[index] = Some(result);
            } else {
                nodes.push_with(|| Ok(node))?;
            }
        }
    }
    for node in nodes.as_mut() {
        node.drain_external_continuation()?;
    }
    let hashes = std::collections::hash_map::RandomState::new();
    let mut unique = opcua_nodes::allocation::table::AdmittedTable::<(
        u64,
        &NodeId,
        BrowseDescriptionResultMask,
    )>::new(&budget);
    for node in nodes.as_slice() {
        for id in node.get_external_refs() {
            let hash = hashes.hash_one(id);
            if let Some(row) = unique.find_mut(hash, |row| row.1 == id) {
                row.2 |= node.result_mask();
            } else {
                unique.insert_with(hash, |row| row.0, || Ok((hash, id, node.result_mask())))?;
            }
        }
    }
    let lookup_scope = DecodeScope::new(&budget);
    let mut external =
        lookup_scope.vector::<(&NodeId, BrowseDescriptionResultMask)>(unique.len())?;
    external.extend(unique.iter().map(|row| (row.1, row.2)));
    let external = lookup_scope.finish(external);
    let metadata = resolve_external_references(&context, node_managers, external.as_ref()).await?;
    drop(external);
    drop(unique);
    let mut metadata_index = opcua_nodes::allocation::table::AdmittedTable::<(
        u64,
        &NodeId,
        &crate::node_manager::metadata::NodeMetadata,
    )>::new(&budget);
    for value in metadata.as_slice().iter().flatten() {
        let id = &value.node_id.node_id;
        let hash = hashes.hash_one(id);
        if metadata_index.find(hash, |row| row.1 == id).is_none() {
            metadata_index.insert_with(hash, |row| row.0, || Ok((hash, id, value)))?;
        }
    }
    for mut node in nodes {
        {
            let tree = context.get_type_tree_for_user();
            node.resolve_external_references(tree.get(), |id| {
                metadata_index
                    .find(hashes.hash_one(id), |row| row.1 == id)
                    .map(|row| row.2)
            })?;
        }
        let (result, index) = node
            .prepare_result(last, node_managers.len())?
            .register(&context.session, rollback)?;
        results.as_mut()[index] = Some(result);
    }
    Ok(results)
}

pub(crate) async fn translate_browse_paths(
    node_managers: NodeManagers,
    request: Request<TranslateBrowsePathsToNodeIdsRequest>,
) -> Result<Decoded<TranslateBrowsePathsToNodeIdsResponse>, StatusCode> {
    let context = request.context();
    let paths = request
        .request
        .browse_paths
        .as_deref()
        .ok_or(StatusCode::BadNothingToDo)?;
    let results = translate_paths(node_managers, context, paths)
        .await
        .map_err(StatusCode::from)?;
    Ok(
        results.map(|results| TranslateBrowsePathsToNodeIdsResponse {
            response_header: ResponseHeader::new_good(request.request_handle),
            results: Some(results),
            diagnostic_infos: None,
        }),
    )
}

/// Resolve real typed paths for both wire services and internal EURange without synthetic RPCs.
pub(crate) async fn translate_paths(
    node_managers: NodeManagers,
    mut context: RequestContext,
    paths: &[opcua_types::BrowsePath],
) -> EncodingResult<Decoded<Vec<BrowsePathResult>>> {
    if paths.is_empty() {
        return Err(Error::new(
            StatusCode::BadNothingToDo,
            "No browse paths supplied",
        ));
    }
    if paths.len()
        > context
            .info
            .operational_limits
            .max_nodes_per_translate_browse_paths_to_node_ids
    {
        return Err(Error::new(
            StatusCode::BadTooManyOperations,
            "Browse path input count exceeds the configured limit",
        ));
    }
    let budget = context.info.allocation_budget.clone();
    let work_limit = budget.limit() / std::mem::size_of::<BrowsePathItem<'_>>().max(1);
    let scope = DecodeScope::new(&budget);
    let mut items = StagedVec::new(&scope, work_limit)?;
    for (index, path) in paths.iter().enumerate() {
        items.push_with(|| BrowsePathItem::new_root(path, index, &budget, work_limit))?;
    }
    let mut final_results = StagedVec::new(&scope, work_limit)?;
    if !node_managers.is_empty() {
        let mut manager_index = 0usize;
        let mut iteration = 1usize;
        let mut any_new = false;
        loop {
            if context
                .operation_deadline
                .is_some_and(|deadline| std::time::Instant::now() >= deadline)
            {
                return Err(Error::new(
                    StatusCode::BadTimeout,
                    "Original translate deadline expired",
                ));
            }
            let manager = &node_managers[manager_index];
            let temporary = DecodeScope::new(&budget);
            let mut chunk = temporary.vector::<&mut BrowsePathItem<'_>>(items.as_slice().len())?;
            chunk.extend(items.as_mut().iter_mut().filter(|item| {
                item.status().is_good()
                    && (item.node_manager_index() < manager_index
                        && item.iteration_number() == iteration
                        || item.node_manager_index() > manager_index
                            && item.iteration_number() == iteration - 1)
                    && (!item.path().is_empty()
                        || item.unmatched_browse_name().is_some()
                            && manager.owns_node(item.node_id()))
            }));
            context.current_node_manager_index = manager_index;
            let mut next = StagedVec::new(&temporary, work_limit)?;
            if !chunk.is_empty() {
                let operation = manager.translate_browse_paths_to_node_ids(&context, &mut chunk)
                    .instrument(debug_span!("TranslateBrowsePathsToNodeIds", node_manager = %manager.name()));
                let result = match context.operation_deadline {
                    Some(deadline) => tokio::time::timeout_at(deadline.into(), operation)
                        .await
                        .map_err(|_| {
                            Error::new(
                                StatusCode::BadTimeout,
                                "Original translate deadline expired",
                            )
                        })?,
                    None => operation.await,
                };
                match result {
                    Err(status) => {
                        for item in &mut chunk {
                            if manager.owns_node(item.node_id()) {
                                item.set_status(status);
                            }
                        }
                    }
                    Ok(()) => {
                        for item in &mut chunk {
                            let index = item.input_index();
                            for element in item.take_results()? {
                                next.push_with(|| Ok((element, index)))?;
                            }
                            if item.path().is_empty() && item.unmatched_browse_name().is_none() {
                                final_results.push_with(|| {
                                    Ok((
                                        index,
                                        Decoded::cloned(item.node_id(), DecodeScope::new(&budget))?,
                                    ))
                                })?;
                            }
                        }
                    }
                }
            }
            drop(chunk);
            for (element, index) in next {
                let path = paths.get(index).ok_or_else(|| {
                    Error::new(
                        StatusCode::BadInternalError,
                        "Browse producer returned an invalid root index",
                    )
                })?;
                let item = BrowsePathItem::new(
                    element,
                    index,
                    path,
                    manager_index,
                    iteration,
                    work_limit,
                )?;
                if item.path().is_empty() && item.unmatched_browse_name().is_none() {
                    final_results.push_with(|| Ok((index, item.node)))?;
                } else {
                    any_new = true;
                    items.push_with(|| Ok(item))?;
                }
            }
            manager_index += 1;
            if manager_index == node_managers.len() {
                manager_index = 0;
                iteration = iteration.checked_add(1).ok_or_else(|| {
                    Error::new(
                        StatusCode::BadEncodingLimitsExceeded,
                        "Browse iteration overflow",
                    )
                })?;
                if !any_new {
                    break;
                }
                any_new = false;
            }
        }
    }
    // Count each original root's final slots before allocating the actual returned target arrays.
    let returned = DecodeScope::new(&budget);
    let mut values = returned.vector::<BrowsePathResult>(paths.len())?;
    for (index, root) in items.as_slice().iter().take(paths.len()).enumerate() {
        let count = final_results
            .as_slice()
            .iter()
            .filter(|(root, _)| *root == index)
            .count();
        values.push(BrowsePathResult {
            status_code: if count == 0 && root.status().is_good() {
                StatusCode::BadNoMatch
            } else {
                root.status()
            },
            targets: if count == 0 {
                None
            } else {
                Some(returned.vector::<BrowsePathTarget>(count)?)
            },
        });
    }
    let mut result = returned.finish(values);
    for (index, node) in final_results {
        result
            .append(node, |values, node| {
                if let Some(targets) = values
                    .get_mut(index)
                    .and_then(|value| value.targets.as_mut())
                {
                    targets.push(BrowsePathTarget {
                        target_id: node.into(),
                        remaining_path_index: u32::MAX,
                    });
                }
            })
            .map_err(|status| {
                Error::new(status, "Cannot transfer guarded browse target into result")
            })?;
    }
    Ok(result)
}

pub(crate) async fn register_nodes(
    node_managers: NodeManagers,
    request: Request<RegisterNodesRequest>,
) -> opcua_types::admission::Decoded<Response> {
    let context = request.context();

    let Some(nodes_to_register) = request.request.nodes_to_register else {
        return service_fault!(request, StatusCode::BadNothingToDo);
    };

    if nodes_to_register.is_empty() {
        return service_fault!(request, StatusCode::BadNothingToDo);
    }

    if nodes_to_register.len() > request.info.operational_limits.max_nodes_per_register_nodes {
        return service_fault!(request, StatusCode::BadTooManyOperations);
    }

    let mut items: Vec<_> = nodes_to_register
        .into_iter()
        .map(RegisterNodeItem::new)
        .collect();

    for mgr in &node_managers {
        let mut owned: Vec<_> = items
            .iter_mut()
            .filter(|n| mgr.owns_node(n.node_id()))
            .collect();

        if owned.is_empty() {
            continue;
        }

        // All errors are fatal in this case, node managers should avoid them.
        if let Err(e) = mgr
            .register_nodes(&context, &mut owned)
            .instrument(debug_span!("RegisterNodes", node_manager = %mgr.name()))
            .await
        {
            error!("Register nodes failed for node manager {}: {e}", mgr.name());
            return service_fault!(request, e);
        }
    }

    let registered_node_ids: Vec<_> = items.into_iter().filter_map(|n| n.into_result()).collect();

    Response::encode(
        &(RegisterNodesResponse {
            response_header: ResponseHeader::new_good(request.request_handle),
            registered_node_ids: Some(registered_node_ids),
        }),
        request.request_id,
        &request.encoding,
    )
}

pub(crate) async fn unregister_nodes(
    node_managers: NodeManagers,
    request: Request<UnregisterNodesRequest>,
) -> opcua_types::admission::Decoded<Response> {
    let context = request.context();

    let Some(nodes_to_unregister) = request.request.nodes_to_unregister else {
        return service_fault!(request, StatusCode::BadNothingToDo);
    };

    if nodes_to_unregister.is_empty() {
        return service_fault!(request, StatusCode::BadNothingToDo);
    }

    if nodes_to_unregister.len() > request.info.operational_limits.max_nodes_per_register_nodes {
        return service_fault!(request, StatusCode::BadTooManyOperations);
    }

    for mgr in &node_managers {
        let owned: Vec<_> = nodes_to_unregister
            .iter()
            .filter(|n| mgr.owns_node(n))
            .collect();

        if owned.is_empty() {
            continue;
        }

        // All errors are fatal in this case, node managers should avoid them.
        if let Err(e) = mgr
            .unregister_nodes(&context, &owned)
            .instrument(debug_span!("UnregisterNodes", node_manager = %mgr.name()))
            .await
        {
            error!(
                "Unregister nodes failed for node manager {}: {e}",
                mgr.name()
            );
            return service_fault!(request, e);
        }
    }

    Response::encode(
        &(UnregisterNodesResponse {
            response_header: ResponseHeader::new_good(request.request_handle),
        }),
        request.request_id,
        &request.encoding,
    )
}
