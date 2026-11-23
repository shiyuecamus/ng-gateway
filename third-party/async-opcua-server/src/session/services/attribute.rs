use std::sync::Arc;

use tracing::{debug_span, Instrument};

use crate::{
    node_manager::{
        consume_results, DynNodeManager, HistoryNode, HistoryReadDetails, HistoryUpdateDetails,
        HistoryUpdateNode, NodeManagers, ReadNode, RequestContext, WriteNode,
    },
    session::{
        message_handler::Request,
        response::Response,
        services::{invoke_service_concurrently_mut, ServiceCb},
    },
};
use opcua_types::admission::{DecodeScope, Decoded};
use opcua_types::extension_object::ExtensionObject;
use opcua_types::{
    ByteString, DataValue, DiagnosticBits, DiagnosticInfo, HistoryReadRequest, HistoryReadResponse,
    HistoryReadResult, HistoryUpdateRequest, HistoryUpdateResponse, ObjectId, ReadRequest,
    ReadResponse, ReadValueId, ResponseHeader, StatusCode, TimestampsToReturn, WriteRequest,
    WriteResponse,
};
pub(crate) async fn read(
    node_managers: NodeManagers,
    request: Request<ReadRequest>,
) -> Result<Decoded<ReadResponse>, StatusCode> {
    let context = request.context();
    let settings = ReadSettings {
        max_age: request.request.max_age,
        timestamps_to_return: request.request.timestamps_to_return,
        bits: request.request.request_header.return_diagnostics,
        handle: request.request_handle,
    };
    let items = request
        .request
        .nodes_to_read
        .as_deref()
        .ok_or(StatusCode::BadNothingToDo)?;
    read_values(node_managers, context, items, settings).await
}

/// Actual read semantics shared by wire requests and internal typed operations.
pub(crate) struct ReadSettings {
    pub max_age: f64,
    pub timestamps_to_return: TimestampsToReturn,
    pub bits: DiagnosticBits,
    pub handle: u32,
}

pub(crate) async fn read_values(
    node_managers: NodeManagers,
    context: RequestContext,
    items: &[ReadValueId],
    settings: ReadSettings,
) -> Result<Decoded<ReadResponse>, StatusCode> {
    let ReadSettings {
        max_age,
        timestamps_to_return,
        bits,
        handle,
    } = settings;
    if context
        .operation_deadline
        .is_some_and(|deadline| std::time::Instant::now() >= deadline)
    {
        return Err(StatusCode::BadTimeout);
    }
    if max_age < 0.0 || !max_age.is_finite() {
        return Err(StatusCode::BadMaxAgeInvalid);
    }
    if timestamps_to_return == TimestampsToReturn::Invalid {
        return Err(StatusCode::BadTimestampsToReturnInvalid);
    }
    if items.is_empty() {
        return Err(StatusCode::BadNothingToDo);
    }
    if items.len() > context.info.operational_limits.max_nodes_per_read {
        return Err(StatusCode::BadTooManyOperations);
    }
    let budget = &context.info.allocation_budget;
    let scope = DecodeScope::new(budget);
    let values = scope
        .vector::<ReadNode>(items.len())
        .map_err(StatusCode::from)?;
    let mut nodes = scope.finish(values);
    for item in items {
        nodes.append(
            ReadNode::new(item, bits, budget).map_err(StatusCode::from)?,
            |nodes, node| nodes.push(node),
        )?;
    }

    struct ReadServiceCb {
        max_age: f64,
        timestamps_to_return: TimestampsToReturn,
    }
    impl ServiceCb<ReadNode> for ReadServiceCb {
        async fn call(
            &self,
            batch: &mut [&mut ReadNode],
            node_manager: &Arc<DynNodeManager>,
            context: RequestContext,
        ) {
            if let Err(status) = node_manager
                .read(&context, self.max_age, self.timestamps_to_return, batch)
                .instrument(debug_span!("Read", node_manager = %node_manager.name()))
                .await
            {
                for node in batch {
                    node.set_error(status);
                }
            }
        }
    }
    nodes
        .map_async(move |mut nodes, budget| async move {
            let original_deadline = context.operation_deadline;
            let operation = invoke_service_concurrently_mut(
                context,
                &mut nodes,
                &node_managers,
                ReadServiceCb {
                    max_age,
                    timestamps_to_return,
                },
                |node, manager| {
                    manager.owns_node(&node.node().node_id)
                        && node.status() == StatusCode::BadNodeIdUnknown
                },
            );
            match original_deadline {
                Some(deadline) => tokio::time::timeout_at(deadline.into(), operation)
                    .await
                    .map_err(|_| {
                        opcua_types::Error::new(
                            StatusCode::BadTimeout,
                            "Original read deadline expired",
                        )
                    })?,
                None => operation.await,
            }

            // Admit the complete real response slots before transferring any sampled backing.
            let scope = DecodeScope::new(&budget);
            let results = scope.vector::<DataValue>(nodes.len())?;
            let diagnostic_infos = if bits.is_empty() {
                None
            } else {
                Some(scope.vector::<DiagnosticInfo>(nodes.len())?)
            };
            let mut response = scope.finish(ReadResponse {
                response_header: ResponseHeader::new_good(handle),
                results: Some(results),
                diagnostic_infos,
            });
            for node in nodes {
                let (value, diagnostic) = node.into_result();
                response
                    .append(value, |response, value| {
                        if let Some(results) = response.results.as_mut() {
                            results.push(value);
                        }
                    })
                    .map_err(|status| {
                        opcua_types::Error::new(
                            status,
                            "Cannot transfer admitted read sample into response",
                        )
                    })?;
                if let Some(diagnostic) = diagnostic {
                    response
                        .append(diagnostic, |response, diagnostic| {
                            if let Some(values) = response.diagnostic_infos.as_mut() {
                                values.push(diagnostic);
                            }
                        })
                        .map_err(|status| {
                            opcua_types::Error::new(
                                status,
                                "Cannot transfer admitted diagnostic into response",
                            )
                        })?;
                }
            }
            Ok(response)
        })
        .await
        .map_err(StatusCode::from)
}

pub(crate) async fn write(
    node_managers: NodeManagers,
    request: Request<WriteRequest>,
) -> opcua_types::admission::Decoded<Response> {
    let context = request.context();
    let nodes_to_write = take_service_items!(
        request,
        request.request.nodes_to_write,
        request.info.operational_limits.max_nodes_per_write
    );

    let mut results: Vec<_> = nodes_to_write
        .into_iter()
        .map(|n| WriteNode::new(n, request.request.request_header.return_diagnostics))
        .collect();

    struct WriteServiceCb;

    impl ServiceCb<WriteNode> for WriteServiceCb {
        async fn call(
            &self,
            batch: &mut [&mut WriteNode],
            node_manager: &Arc<DynNodeManager>,
            context: RequestContext,
        ) {
            if let Err(e) = node_manager
                .write(&context, batch)
                .instrument(debug_span!("Write", node_manager = %node_manager.name()))
                .await
            {
                for node in batch {
                    node.set_status(e);
                }
            }
        }
    }

    invoke_service_concurrently_mut(
        context,
        &mut results,
        &node_managers,
        WriteServiceCb,
        |node, node_manager| {
            node_manager.owns_node(&node.value().node_id)
                && node.status() == StatusCode::BadNodeIdUnknown
        },
    )
    .await;

    let (results, diagnostic_infos) =
        consume_results(results, request.request.request_header.return_diagnostics);

    Response::encode(
        &(WriteResponse {
            response_header: ResponseHeader::new_good(request.request_handle),
            results,
            diagnostic_infos,
        }),
        request.request_id,
        &request.encoding,
    )
}

pub(crate) async fn history_read(
    node_managers: NodeManagers,
    request: Request<HistoryReadRequest>,
) -> opcua_types::admission::Decoded<Response> {
    let context = request.context();
    let Some(items) = request.request.nodes_to_read else {
        return service_fault!(request, StatusCode::BadNothingToDo);
    };
    if items.is_empty() {
        return service_fault!(request, StatusCode::BadNothingToDo);
    }
    let details = match HistoryReadDetails::try_from(request.request.history_read_details) {
        Ok(r) => r,
        Err(e) => return service_fault!(request, e),
    };

    let is_events = matches!(details, HistoryReadDetails::Events(_));

    if is_events {
        if items.len()
            > request
                .info
                .operational_limits
                .max_nodes_per_history_read_events
        {
            return service_fault!(request, StatusCode::BadTooManyOperations);
        }
    } else if items.len()
        > request
            .info
            .operational_limits
            .max_nodes_per_history_read_data
    {
        return service_fault!(request, StatusCode::BadTooManyOperations);
    }
    let outcome = async {
        let budget = request.encoding.allocation_budget().clone();
        let mut items = items;
        if request.request.release_continuation_points {
            for node in &mut items {
                if !node.continuation_point.is_null_or_empty() {
                    let point = {
                        request
                            .session
                            .write()
                            .history_continuation_points
                            .remove(node.continuation_point.as_ref())
                    };
                    if point.is_some() {
                        node.continuation_point = ByteString::null();
                    }
                    // No new cleanup allocation is needed before a custom owner can be released.
                    drop(point);
                }
            }
            let scope = opcua_types::admission::DecodeScope::new(&budget);
            let mut results = scope.vector::<HistoryReadResult>(items.len())?;
            for node in items {
                results.push(HistoryReadResult {
                    status_code: if node.continuation_point.is_null_or_empty() {
                        StatusCode::Good
                    } else {
                        StatusCode::BadContinuationPointInvalid
                    },
                    continuation_point: ByteString::null(),
                    history_data: ExtensionObject::null(),
                });
            }
            let message = scope.finish(HistoryReadResponse {
                response_header: ResponseHeader::new_good(request.request_handle),
                results: Some(results),
                diagnostic_infos: None,
            });
            return Ok(Response::encode(
                message.as_ref(),
                request.request_id,
                &request.encoding,
            ));
        }
        let count = items.len();
        let mut rollback = crate::session::continuation_rollback::ContinuationRollback::new(
            &request.session,
            &budget,
            count,
        )?;
        let mut nodes = opcua_types::admission::buffer::StagedVec::new(
            &opcua_types::admission::DecodeScope::new(&budget),
            count,
        )?;
        nodes.reserve(count)?;
        for input in items {
            let had_token = !input.continuation_point.is_null_or_empty();
            let point = if had_token {
                request
                    .session
                    .write()
                    .history_continuation_points
                    .remove(input.continuation_point.as_ref())
            } else {
                None
            };
            let missing = had_token && point.is_none();
            nodes.push_with(|| {
                let mut node = HistoryNode::new(input, is_events, point, budget.clone())?;
                if missing {
                    node.set_status(StatusCode::BadContinuationPointInvalid);
                }
                Ok(node)
            })?;
        }
        struct HistoryReadServiceCb {
            details: HistoryReadDetails,
            timestamps_to_return: TimestampsToReturn,
        }

        impl ServiceCb<HistoryNode> for HistoryReadServiceCb {
            async fn call(
                &self,
                batch: &mut [&mut HistoryNode],
                node_manager: &Arc<DynNodeManager>,
                context: RequestContext,
            ) {
                let result = match &self.details {
                HistoryReadDetails::RawModified(d) => node_manager
                    .history_read_raw_modified(&context, d, &mut *batch, self.timestamps_to_return)
                    .instrument(
                        debug_span!("HistoryReadRawModified", node_manager = %node_manager.name()),
                    )
                    .await,
                HistoryReadDetails::AtTime(d) => {
                    node_manager
                        .history_read_at_time(&context, d, &mut *batch, self.timestamps_to_return)
                        .instrument(
                            debug_span!("HistoryReadAtTime", node_manager = %node_manager.name()),
                        )
                        .await
                }
                HistoryReadDetails::Processed(d) => node_manager
                    .history_read_processed(&context, d, &mut *batch, self.timestamps_to_return)
                    .instrument(
                        debug_span!("HistoryReadProcessed", node_manager = %node_manager.name()),
                    )
                    .await,
                HistoryReadDetails::Events(d) => {
                    node_manager
                        .history_read_events(&context, d, &mut *batch, self.timestamps_to_return)
                        .instrument(
                            debug_span!("HistoryReadEvents", node_manager = %node_manager.name()),
                        )
                        .await
                }
                HistoryReadDetails::Annotations(d) => node_manager
                    .history_read_annotations(&context, d, &mut *batch, self.timestamps_to_return)
                    .instrument(
                        debug_span!("HistoryReadAnnotations", node_manager = %node_manager.name()),
                    )
                    .await,
            };

                if let Err(e) = result {
                    for node in batch {
                        node.set_status(e);
                    }
                }
            }
        }

        let is_events = matches!(details, HistoryReadDetails::Events(_));
        invoke_service_concurrently_mut(
            context,
            nodes.as_mut(),
            &node_managers,
            HistoryReadServiceCb {
                details,
                timestamps_to_return: request.request.timestamps_to_return,
            },
            |node, node_manager| {
                if node.status() != StatusCode::BadNodeIdUnknown {
                    return false;
                }
                if node.node_id() == &ObjectId::Server && is_events {
                    node_manager.owns_server_events()
                } else {
                    node_manager.owns_node(node.node_id())
                }
            },
        )
        .await;

        let scope = opcua_types::admission::DecodeScope::new(&budget);
        let mut results = scope.vector::<HistoryReadResult>(count)?;
        for node in nodes {
            let result = node
                .prepare_result()?
                .register(&request.session, &mut rollback)?;
            results.push(scope.adopt(result)?);
        }
        let message = scope.finish(HistoryReadResponse {
            response_header: ResponseHeader::new_good(request.request_handle),
            results: Some(results),
            diagnostic_infos: None,
        });
        let response = Response::encode(message.as_ref(), request.request_id, &request.encoding);
        if response.encoding_error().is_none() {
            rollback.commit();
        }
        Ok::<_, opcua_types::Error>(response)
    }
    .await;
    match outcome {
        Ok(response) => response,
        Err(error) => service_fault!(request, error.status()),
    }
}

pub(crate) async fn history_update(
    node_managers: NodeManagers,
    request: Request<HistoryUpdateRequest>,
) -> opcua_types::admission::Decoded<Response> {
    let context = request.context();
    let items = take_service_items!(
        request,
        request.request.history_update_details,
        request.info.operational_limits.max_nodes_per_history_update
    );

    let mut nodes: Vec<_> = items
        .into_iter()
        .map(|obj| match HistoryUpdateDetails::try_from(obj) {
            Ok(details) => HistoryUpdateNode::new(details),
            Err(status) => HistoryUpdateNode::rejected(status),
        })
        .collect();

    struct HistoryWriteServiceCb;

    impl ServiceCb<HistoryUpdateNode> for HistoryWriteServiceCb {
        async fn call(
            &self,
            items: &mut [&mut HistoryUpdateNode],
            node_manager: &Arc<DynNodeManager>,
            context: RequestContext,
        ) {
            if let Err(e) = node_manager
                .history_update(&context, &mut *items)
                .instrument(debug_span!("HistoryUpdate", node_manager = %node_manager.name()))
                .await
            {
                for node in items {
                    node.set_status(e);
                }
            }
        }
    }

    invoke_service_concurrently_mut(
        context,
        &mut nodes,
        &node_managers,
        HistoryWriteServiceCb,
        |node, node_manager| {
            if node.status() != StatusCode::BadNodeIdUnknown {
                return false;
            }
            let Some(details) = node.details() else {
                return false;
            };
            if details.node_id() == &ObjectId::Server
                && matches!(
                    details,
                    HistoryUpdateDetails::UpdateEvent(_) | HistoryUpdateDetails::DeleteEvent(_)
                )
            {
                node_manager.owns_server_events()
            } else {
                node_manager.owns_node(details.node_id())
            }
        },
    )
    .await;

    let results: Vec<_> = nodes.into_iter().map(|n| n.into_result()).collect();

    Response::encode(
        &(HistoryUpdateResponse {
            response_header: ResponseHeader::new_good(&request.request.request_header),
            results: Some(results),
            diagnostic_infos: None,
        }),
        request.request_id,
        &request.encoding,
    )
}
