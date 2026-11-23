//! Typed subscription-ID receiving in the original request byte domain.
use crate::ingress::{
    decode::{Decode, Failure, Scope},
    input_error,
};
use ng_gateway_error::{web::WebError, WebResult};
use ng_gateway_models::{
    domain::{app_sub::AppSubInfo, common::PageResult},
    entities::app_sub::Ids as AppSubIds,
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::app_sub::read::{AppSubRow, AppSubSnapshot, ReadError};
use std::io;

/// Preserve native storage errors separately from capacity and invalid paging.
pub(super) fn failure(error: ReadError) -> WebError {
    match error {
        ReadError::Storage(error) => error.into(),
        ReadError::Capacity => WebError::TooManyRequests,
        ReadError::InvalidPage => WebError::BadRequest(error.to_string()),
    }
}

/// Map actual admitted backing refusal to the existing capacity response.
fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}

/// Finish typed JSON before priority, then resolve required NULL in original order.
fn records(
    snapshot: &AppSubSnapshot,
    input: &RequestInput<()>,
) -> WebResult<RequestInput<Vec<AppSubInfo>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<AppSubInfo>> {
            let mut records = Vec::new();
            for row in snapshot.rows() {
                let prefix = row.prefix().map_err(failure)?;
                let device_ids = match row.ids_json().map_err(failure)? {
                    None => None,
                    Some(bytes) => {
                        let bytes_work = super::ids::working_bytes(bytes.len())
                            .ok_or(WebError::TooManyRequests)?;
                        let mut working = original
                            .reserve(bytes_work)
                            .ok_or(WebError::TooManyRequests)?;
                        let mut parser = serde_json::Deserializer::from_slice(bytes);
                        let decoded = AppSubIds::decode(&mut scope, &mut parser)
                            .and_then(|ids| parser.end().map(|()| ids));
                        match decoded {
                            Ok(ids) => Some(ids),
                            Err(error) => {
                                if scope.was_refused() {
                                    return Err(WebError::TooManyRequests);
                                }
                                // The native diagnostic may own input-related text.
                                // Keep its admitted working receipt with the error's
                                // final response owner, without formatting a copy.
                                input
                                    .storage_credit()
                                    .merge(&mut working)
                                    .map_err(|_| WebError::TooManyRequests)?;
                                return Err(AppSubRow::json_error(error).into());
                            }
                        }
                    }
                };
                let priority = row.priority().map_err(failure)?;
                let fields = prefix.finish(device_ids, priority).map_err(failure)?;
                scope
                    .push(
                        &mut records,
                        AppSubInfo {
                            id: fields.id,
                            app_id: fields.app_id,
                            all_devices: fields.all_devices,
                            device_ids: fields.device_ids,
                            priority: fields.priority,
                        },
                    )
                    .map_err(capacity)?;
            }
            Ok(records)
        })();
        match decoded {
            Ok(value) => Ok((value, scope.into_credit())),
            Err(error) => {
                domain_error = Some(error);
                Err(io::ErrorKind::InvalidData.into())
            }
        }
    });
    result.map_err(|error| domain_error.unwrap_or_else(|| input_error(error)))
}

/// Retain the original receipt for successful DTOs and native decode failures.
pub(super) fn receive_records(
    snapshot: AppSubSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<AppSubInfo>>> {
    match records(&snapshot, &input) {
        Ok(records) => records.map(Ok),
        Err(error) => input.map(|()| Err(error)),
    }
}

/// Preserve the original list shape and id ordering through final output aliases.
pub(super) fn receive_list(
    snapshot: AppSubSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<Vec<AppSubInfo>>>> {
    receive_records(snapshot, input).map(|result| result.map(WebResponse::ok))
}

/// Publish the original page metadata without allocating from the requested size.
pub(super) fn receive_page(
    snapshot: AppSubSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<PageResult<AppSubInfo>>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "subscription page snapshot omitted pagination".into(),
            ))
        });
    };
    receive_records(snapshot, input).map(|result| {
        result.map(|records| {
            WebResponse::ok(PageResult {
                records,
                total: page.total,
                pages: page.pages,
                page: page.page,
                page_size: page.page_size,
            })
        })
    })
}
