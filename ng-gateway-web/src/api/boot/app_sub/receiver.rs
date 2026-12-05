//! Typed subscription-ID receiving in the original request byte domain.
use crate::{
    api::boot::app_sub::ids as app_sub_ids,
    ingress::{
        decode::{Decode, Failure, Scope},
        input_error,
    },
    response::{error::WebError, WebResponse, WebResult},
};
use ng_gateway_contracts::management::app_sub::{AppSubPageRecord, AppSubPageView};
use ng_gateway_domain::{
    domain::app_sub::AppSubInfo,
    ports::app_sub::{AppSubJsonError, AppSubReadError, AppSubRows},
    web::input::RequestInput,
};
use serde_json::Deserializer;
use std::{convert, io::ErrorKind as StdErrorKind};

/// Preserve native storage errors separately from capacity and invalid paging.
pub(super) fn failure(error: AppSubReadError) -> WebError {
    match error {
        AppSubReadError::Storage(error) => error.into(),
        AppSubReadError::Capacity => WebError::TooManyRequests,
        AppSubReadError::PageCount(error) => WebError::InternalError(error.message().into()),
    }
}

/// Map actual admitted backing refusal to the existing capacity response.
fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}

/// Finish typed JSON before priority, then resolve required NULL in original order.
fn records<T>(
    snapshot: &dyn AppSubRows,
    input: &RequestInput<()>,
    project: impl Fn(AppSubInfo) -> T,
) -> WebResult<RequestInput<Vec<T>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<T>> {
            let mut records = Vec::new();
            for index in 0.. {
                let Some(record) = snapshot.fields_at(index, &mut |bytes| {
                    let bytes_work =
                        app_sub_ids::working_bytes(bytes.len()).ok_or(AppSubJsonError::Capacity)?;
                    let mut working = original
                        .reserve(bytes_work)
                        .ok_or(AppSubJsonError::Capacity)?;
                    let mut parser = Deserializer::from_slice(bytes);
                    let decoded = Vec::<i32>::decode(&mut scope, &mut parser)
                        .and_then(|ids| parser.end().map(|()| ids));
                    match decoded {
                        Ok(ids) => Ok(ids),
                        Err(error) => {
                            if scope.was_refused() {
                                return Err(AppSubJsonError::Capacity);
                            }
                            // Keep the original diagnostic backing through the final response.
                            input
                                .storage_credit()
                                .merge(&mut working)
                                .map_err(|_| AppSubJsonError::Capacity)?;
                            Err(AppSubJsonError::Decode(error))
                        }
                    }
                }) else {
                    break;
                };
                let record = record.map_err(failure)?;
                scope
                    .push(&mut records, project(record))
                    .map_err(capacity)?;
            }
            Ok(records)
        })();
        match decoded {
            Ok(value) => Ok((value, scope.into_credit())),
            Err(error) => {
                domain_error = Some(error);
                Err(StdErrorKind::InvalidData.into())
            }
        }
    });
    result.map_err(|error| domain_error.unwrap_or_else(|| input_error(error)))
}

/// Preserve the original list shape and id ordering through final output aliases.
pub(super) fn receive_list(
    snapshot: &dyn AppSubRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<Vec<AppSubInfo>>>> {
    match records(snapshot, &input, convert::identity) {
        Ok(records) => records.map(|rows| Ok(WebResponse::ok(rows))),
        Err(error) => input.map(|()| Err(error)),
    }
}

/// Build the subscription page and move device identifiers within the original lease.
pub(super) fn receive_page(
    snapshot: &dyn AppSubRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<AppSubPageView>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "subscription page snapshot omitted pagination".into(),
            ))
        });
    };
    let records = records(snapshot, &input, |row| AppSubPageRecord {
        id: row.id,
        app_id: row.app_id,
        all_devices: row.all_devices,
        device_ids: row.device_ids,
        priority: row.priority,
    });
    match records {
        Ok(records) => records.map(|records| {
            Ok(WebResponse::ok(AppSubPageView {
                records,
                total: page.total,
                pages: page.pages,
                page: page.page,
                page_size: page.page_size,
            }))
        }),
        Err(error) => input.map(|()| Err(error)),
    }
}
