//! Admitted DriverInfo materialization, preserving the original partial-model decode order.
use crate::ingress::{
    decode::{Failure, Scope},
    input_error,
};
use ng_gateway_error::{web::WebError, WebResult};
use ng_gateway_models::{
    domain::{common::PageResult, driver::DriverInfo},
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::driver::read::{DriverSnapshot, ReadError};
use std::io;

pub(super) fn failure(error: ReadError) -> WebError {
    match error {
        ReadError::Storage(error) => error.into(),
        ReadError::Capacity => WebError::TooManyRequests,
        ReadError::InvalidPage => WebError::BadRequest(error.to_string()),
    }
}
fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}
fn records(
    snapshot: &DriverSnapshot,
    input: &RequestInput<()>,
) -> WebResult<RequestInput<Vec<DriverInfo>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<DriverInfo>> {
            let mut records = Vec::new();
            for row in snapshot.rows() {
                let model = row.receive().map_err(failure)?;
                let value = model
                    .map(|model| DriverInfo {
                        id: model.id,
                        name: model.name,
                        description: model.description,
                        driver_type: model.driver_type,
                        source: model.source,
                        version: model.version,
                        boot_contract: model.boot_contract,
                        sdk_version: model.sdk_version,
                        os_type: model.os_type,
                        os_arch: model.os_arch,
                        size: model.size,
                        path: model.path,
                        checksum: model.checksum,
                        metadata: model.metadata,
                        created_at: model.created_at,
                        updated_at: model.updated_at,
                    })
                    .transfer(input.storage_credit())
                    .map_err(|_| WebError::TooManyRequests)?;
                scope.push(&mut records, value).map_err(capacity)?;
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

/// Both storage errors and successful rows retain the original receiving receipt.
pub(super) fn receive_list(
    snapshot: DriverSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<Vec<DriverInfo>>>> {
    match records(&snapshot, &input) {
        Ok(rows) => rows.map(|rows| Ok(WebResponse::ok(rows))),
        Err(error) => input.map(|()| Err(error)),
    }
}
pub(super) fn receive_page(
    snapshot: DriverSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<PageResult<DriverInfo>>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "driver page snapshot omitted pagination".into(),
            ))
        });
    };
    match records(&snapshot, &input) {
        Ok(rows) => rows.map(|records| {
            Ok(WebResponse::ok(PageResult {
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
pub(super) fn receive_detail(
    snapshot: DriverSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<DriverInfo>>> {
    match records(&snapshot, &input) {
        Ok(rows) => rows.map(|mut rows| {
            if rows.len() != 1 {
                return Err(WebError::InternalError(
                    "driver detail snapshot is not singular".into(),
                ));
            }
            let row = rows.pop().ok_or_else(|| {
                WebError::InternalError("driver detail snapshot lost its row".into())
            })?;
            Ok(WebResponse::ok(row))
        }),
        Err(error) => input.map(|()| Err(error)),
    }
}
