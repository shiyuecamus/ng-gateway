//! Receive one bounded selector page into the original request's allocation domain.

use super::AppSubReads;
use crate::{
    api::boot::app_sub::receiver,
    extractors::ValidatedQuery,
    ingress::{
        decode::{Failure, Scope},
        input_error,
    },
    response::{error::WebError, WebResponse, WebResult},
};
use actix_web::web;
use ng_gateway_contracts::management::device_directory::{
    DeviceDirectoryEntry, DeviceDirectoryRequest, DeviceDirectoryView,
};
use ng_gateway_domain::{
    domain::app_sub::DeviceDirectoryQuery, error::storage::StorageError,
    ports::app_sub::AppSubReadError, web::input::RequestInput,
};
use web::Data;

pub(super) async fn page(
    query: ValidatedQuery<DeviceDirectoryRequest>,
    reads: Data<AppSubReads>,
) -> RequestInput<WebResult<WebResponse<DeviceDirectoryView>>> {
    receive(query.into_inner(), &reads).await
}

pub(super) async fn receive(
    input: RequestInput<DeviceDirectoryRequest>,
    reads: &AppSubReads,
) -> RequestInput<WebResult<WebResponse<DeviceDirectoryView>>> {
    if !reads.readiness.is_ready() {
        return input.map(|_| Err(StorageError::StorageUnavailable.into()));
    }
    let query = match DeviceDirectoryQuery::new(input.channel_id, input.after_id, input.page_size) {
        Ok(query) => query,
        Err(error) => return input.map(|_| Err(WebError::BadRequest(error.message().into()))),
    };
    let mut scope = Scope::new(input.origin().allocation_budget());
    let mut records = Vec::new();
    let cursor = reads
        .repository
        .device_directory(query, input.storage_credit(), &mut |id, name| {
            let name = scope
                .string::<Failure>(name)
                .map_err(|_| AppSubReadError::Capacity)?;
            scope
                .push::<_, Failure>(&mut records, DeviceDirectoryEntry { id, name })
                .map_err(|_| AppSubReadError::Capacity)
        })
        .await;
    match cursor {
        Ok(next_after_id) => {
            let page = DeviceDirectoryView {
                records,
                next_after_id,
            };
            match input.derive(|| Ok((page, scope.into_credit()))) {
                Ok(result) => result.map(|view| Ok(WebResponse::ok(view))),
                Err(error) => input.map(|_| Err(input_error(error))),
            }
        }
        Err(error) => input.map(|_| Err(receiver::failure(error))),
    }
}
