//! Upload literals through the same bounded worker that owns normal workbook import.

use super::{
    super::import::{
        transport::{parse_error, Service},
        ExportBody,
    },
    operator, projection,
};
use crate::{
    ingress::{input_error, RequestArrival},
    middleware::RequestContext,
    response::{error::WebError, WebResponse, WebResult},
    ManagementServices,
};
use actix_multipart::Multipart;
use actix_web::{
    http::header,
    web::{Data, Path, Query},
    HttpResponse,
};
use bytes::Bytes;
use ng_gateway_contracts::management::commissioning::{AttachWorkbook, DraftVersionView};
use ng_gateway_domain::{
    domain::commissioning::valid_text, ports::commissioning::Revision, web::input::RequestInput,
};
use ng_gateway_sdk::ui_schema::workbook::commissioning::Table;
use uuid::Uuid;

pub(super) async fn import(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    query: Query<AttachWorkbook>,
    arrival: RequestArrival,
    mut multipart: Multipart,
    service: Data<Service>,
) -> WebResult<RequestInput<WebResult<WebResponse<DraftVersionView>>>> {
    let actor = operator(context)?;
    let params = query.into_inner();
    let version = projection::version(id.into_inner(), params.expected_draft_rev)?;
    if !valid_text(&params.label, 256) {
        return Err(WebError::BadRequest(
            "expected a workbook label of at most 256 bytes".into(),
        ));
    }
    let detail = state
        .commissioning
        .detail(actor.clone(), version.draft_id)
        .await?;
    if detail.draft.version != version
        || detail.draft.change_id.is_some()
        || detail.task_id.is_some()
    {
        return Err(WebError::Conflict(
            "end any active task and refresh the editable draft".into(),
        ));
    }
    let protocol = detail.draft.protocol;
    drop(detail);
    let received = service.upload(&arrival, &mut multipart).await?;
    received
        .reserve(params.label.capacity())
        .map_err(input_error)?;
    let table = service.commissioning(&arrival, received, protocol).await;
    Ok(table
        .then(|result| async move {
            let next = state
                .commissioning
                .revise(
                    actor,
                    version,
                    Revision::Workbook {
                        label: params.label,
                        table: result?,
                    },
                )
                .await?;
            Ok(WebResponse::ok(projection::stamp(next)?))
        })
        .await)
}

/// The format is protocol-specific and independent of any installed device or driver image.
pub(super) async fn template(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    arrival: RequestArrival,
    service: Data<Service>,
) -> WebResult<RequestInput<WebResult<HttpResponse>>> {
    let draft = state
        .commissioning
        .detail(operator(context)?, id.into_inner())
        .await?
        .draft;
    let protocol = draft.protocol;
    let input = arrival.fixed(protocol)?;
    let output = service
        .export_workbook(&arrival, input, |protocol, _, check| {
            check().map_err(parse_error)?;
            Table::template(*protocol).map_err(parse_error)
        })
        .await;
    match output.transpose() {
        Err(error) => Ok(error.map(Err)),
        Ok(bytes) => {
            let context = bytes.context();
            let body = Bytes::from_owner(ExportBody::from(bytes));
            Ok(context.map(|()| {
                Ok(HttpResponse::Ok()
                    .insert_header((
                        header::CONTENT_TYPE,
                        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                    ))
                    .insert_header((header::CACHE_CONTROL, "no-store, no-transform"))
                    .insert_header((header::X_CONTENT_TYPE_OPTIONS, "nosniff"))
                    .insert_header((
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{protocol}-commissioning.xlsx\""),
                    ))
                    .body(body))
            }))
        }
    }
}
