use opcua_nodes::events::validation::ParsedContentFilter;
use opcua_types::{admission::DecodeScope, ParsingResult};
use tracing::{debug_span, info};
use tracing_futures::Instrument;

use crate::{
    node_manager::{NodeManagers, ParsedNodeTypeDescription, QueryRequest},
    session::{message_handler::Request, response::Response},
};
use opcua_types::{
    ByteString, FilterOperator, QueryFirstRequest, QueryFirstResponse, QueryNextRequest,
    QueryNextResponse, ResponseHeader, StatusCode,
};

pub(crate) async fn query_first(
    node_managers: NodeManagers,
    request: Request<QueryFirstRequest>,
) -> opcua_types::admission::Decoded<Response> {
    let mut context = request.context();
    let node_types = take_service_items!(
        request,
        request.request.node_types,
        request.info.operational_limits.max_node_descs_per_query
    );
    let data_sets_limit = request.info.operational_limits.max_data_sets_query_return;
    let references_limit = request.info.operational_limits.max_references_query_return;
    let max_data_sets_to_return = if request.request.max_data_sets_to_return == 0 {
        data_sets_limit
    } else {
        data_sets_limit.min(request.request.max_data_sets_to_return as usize)
    };
    let max_references_to_return = if request.request.max_references_to_return == 0 {
        references_limit
    } else {
        references_limit.min(request.request.max_references_to_return as usize)
    };
    if !request.request.view.view_id.is_null() || !request.request.view.timestamp.is_null() {
        info!("Browse request ignored because view was specified (views not supported)");
        return service_fault!(request, StatusCode::BadViewIdUnknown);
    }

    let mut status_code = StatusCode::Good;

    let diagnostics = DecodeScope::new(request.encoding.allocation_budget());
    let values = match diagnostics.vector::<ParsingResult>(node_types.len()) {
        Ok(values) => values,
        Err(error) => return service_fault!(request, error.status()),
    };
    let mut parsing_results = diagnostics.finish(values);
    let parameters = DecodeScope::new(request.encoding.allocation_budget());
    let values = match parameters.vector::<ParsedNodeTypeDescription>(node_types.len()) {
        Ok(values) => values,
        Err(error) => return service_fault!(request, error.status()),
    };
    let mut final_node_types = parameters.finish(values);
    for node_type in &node_types {
        let outcome =
            match ParsedNodeTypeDescription::parse(node_type, request.encoding.allocation_budget())
            {
                Ok(parsed) => parsed,
                Err(error) => return service_fault!(request, error.status()),
            };
        match outcome.parameters {
            Ok(parsed) => {
                if let Err(status) =
                    final_node_types.append(parsed, |values, parsed| values.push(parsed))
                {
                    return service_fault!(request, status);
                }
            }
            Err(_) => status_code = StatusCode::BadInvalidArgument,
        }
        if let Err(status) =
            parsing_results.append(outcome.report, |values, report| values.push(report))
        {
            return service_fault!(request, status);
        }
    }

    let parsed_filter = {
        let tree = context.get_type_tree_for_user();
        ParsedContentFilter::parse(
            &request.request.filter,
            tree.get(),
            false,
            &[FilterOperator::RelatedTo, FilterOperator::InView],
        )
    };
    let (filter_result, filter) = match parsed_filter {
        Ok(parsed) => parsed,
        Err(error) => return service_fault!(request, error.status()),
    };
    let content_filter = match filter {
        Ok(filter) if status_code.is_good() => filter,
        outcome => {
            if let Err(status) = outcome {
                status_code = status;
            }
            let response =
                match parsing_results.merge(filter_result, |parsing_results, filter_result| {
                    QueryFirstResponse {
                        response_header: ResponseHeader::new_service_result(
                            request.request_handle,
                            status_code,
                        ),
                        query_data_sets: None,
                        continuation_point: ByteString::null(),
                        parsing_results: Some(parsing_results),
                        filter_result,
                        diagnostic_infos: None,
                    }
                }) {
                    Ok(response) => response,
                    Err(status) => return service_fault!(request, status),
                };
            return Response::encode(response.as_ref(), request.request_id, &request.encoding);
        }
    };

    let outcome = async {
        let budget = request.encoding.allocation_budget().clone();
        let mut rollback = crate::session::continuation_rollback::ContinuationRollback::new(
            &request.session,
            &budget,
            1,
        )?;
        let mut query_request = QueryRequest::new(
            final_node_types,
            content_filter,
            max_data_sets_to_return,
            max_references_to_return,
        );

        for (index, node_manager) in node_managers.iter().enumerate() {
            context.current_node_manager_index = index;
            // All node managers must succeed. Partial success is really
            // hard to quantify for query...
            // TODO: This is pretty much impossible to implement
            // until we actually implement this in the core node manager.
            if let Err(e) = node_manager
                .query(&context, &mut query_request)
                .instrument(debug_span!("Query", node_manager = %node_manager.name()))
                .await
            {
                let response =
                    match parsing_results.merge(filter_result, |parsing_results, filter_result| {
                        QueryFirstResponse {
                            response_header: ResponseHeader::new_service_result(
                                request.request_handle,
                                e,
                            ),
                            query_data_sets: None,
                            continuation_point: ByteString::null(),
                            parsing_results: Some(parsing_results),
                            filter_result,
                            diagnostic_infos: None,
                        }
                    }) {
                        Ok(response) => response,
                        Err(status) => return Ok(service_fault!(request, status)),
                    };
                return Ok(Response::encode(
                    response.as_ref(),
                    request.request_id,
                    &request.encoding,
                ));
            }

            if query_request.is_completed() {
                break;
            }
        }
        let fields = query_request
            .prepare_result(context.current_node_manager_index, node_managers.len())?
            .register(&request.session, &mut rollback)?;
        drop(parsing_results);
        let message = fields.merge(filter_result, |fields, filter_result| QueryFirstResponse {
            response_header: ResponseHeader::new_service_result(
                request.request_handle,
                fields.status,
            ),
            query_data_sets: Some(fields.data_sets),
            continuation_point: fields.continuation_point,
            parsing_results: None,
            diagnostic_infos: None,
            filter_result,
        })?;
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

pub(crate) async fn query_next(
    node_managers: NodeManagers,
    request: Request<QueryNextRequest>,
) -> opcua_types::admission::Decoded<Response> {
    let mut context = request.context();
    let point = {
        request
            .session
            .write()
            .query_continuation_points
            .remove(request.request.continuation_point.as_ref())
    };
    let Some(point) = point else {
        return service_fault!(request, StatusCode::BadContinuationPointInvalid);
    };
    if request.request.release_continuation_point {
        drop(point);
        return Response::encode(
            &QueryNextResponse {
                response_header: ResponseHeader::new_good(request.request_handle),
                query_data_sets: None,
                revised_continuation_point: ByteString::null(),
            },
            request.request_id,
            &request.encoding,
        );
    }
    let outcome = async {
        let budget = request.encoding.allocation_budget().clone();
        let mut rollback = crate::session::continuation_rollback::ContinuationRollback::new(
            &request.session,
            &budget,
            1,
        )?;
        let mut query_request = QueryRequest::from_continuation_point(point);
        for (index, node_manager) in node_managers.iter().enumerate() {
            if index < query_request.node_manager_index() {
                continue;
            }
            context.current_node_manager_index = index;

            if let Err(e) = node_manager
                .query(&context, &mut query_request)
                .instrument(debug_span!("QueryNext", node_manager = %node_manager.name()))
                .await
            {
                return Ok(service_fault!(request, e));
            }

            if query_request.is_completed() {
                break;
            }
        }

        let fields = query_request
            .prepare_result(context.current_node_manager_index, node_managers.len())?
            .register(&request.session, &mut rollback)?;
        let message = fields.map(|fields| QueryNextResponse {
            response_header: ResponseHeader::new_service_result(
                request.request_handle,
                fields.status,
            ),
            query_data_sets: Some(fields.data_sets),
            revised_continuation_point: fields.continuation_point,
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
