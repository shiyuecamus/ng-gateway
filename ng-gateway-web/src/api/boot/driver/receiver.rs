//! Admitted DriverInfo materialization, preserving the original partial-model decode order.
use crate::{
    ingress::{
        decode::{Failure, Scope},
        input_error,
    },
    response::{error::WebError, WebResponse, WebResult},
};
use ng_gateway_contracts::management::driver::{DriverPageRecord, DriverPageView};
use ng_gateway_domain::{
    domain::driver::DriverInfo, ports::driver_read::DriverRows, web::input::RequestInput,
};
use std::{convert, io::ErrorKind as StdErrorKind, ops::ControlFlow};

fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}
fn records<T>(
    rows: &dyn DriverRows,
    input: &RequestInput<()>,
    project: impl Fn(DriverInfo) -> T,
) -> WebResult<RequestInput<Vec<T>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let mut records = Vec::new();
        rows.visit(&mut |row| {
            let accepted = row
                .record()
                .map_err(WebError::from)
                .and_then(|value| scope.push(&mut records, project(value)).map_err(capacity));
            if let Err(error) = accepted {
                domain_error = Some(error);
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        if domain_error.is_some() {
            return Err(StdErrorKind::InvalidData.into());
        }
        Ok((records, scope.into_credit()))
    });
    result.map_err(|error| domain_error.unwrap_or_else(|| input_error(error)))
}

/// Both storage errors and successful rows retain the original receiving receipt.
pub(super) fn receive_list(
    snapshot: &dyn DriverRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<Vec<DriverInfo>>>> {
    match records(snapshot, &input, convert::identity) {
        Ok(rows) => rows.map(|rows| Ok(WebResponse::ok(rows))),
        Err(error) => input.map(|()| Err(error)),
    }
}
pub(super) fn receive_page(
    snapshot: &dyn DriverRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<DriverPageView>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "driver page snapshot omitted pagination".into(),
            ))
        });
    };
    let records = records(snapshot, &input, |row| DriverPageRecord {
        id: row.id,
        name: row.name,
        description: row.description,
        driver_type: row.driver_type,
        source: row.source as i16,
        version: row.version,
        boot_contract: row.boot_contract,
        sdk_version: row.sdk_version,
        os_type: row.os_type as i16,
        os_arch: row.os_arch as i16,
        size: row.size,
        path: row.path,
        checksum: row.checksum,
        metadata: row.metadata,
        created_at: row.created_at,
        updated_at: row.updated_at,
    });
    match records {
        Ok(records) => records.map(|records| {
            Ok(WebResponse::ok(DriverPageView {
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
    snapshot: &dyn DriverRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<DriverInfo>>> {
    match records(snapshot, &input, convert::identity) {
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
