//! PointInfo receiving preserves native field order and the original request domain.
use super::super::topology;
use crate::{
    ingress::{
        decode::{Failure, Scope},
        input_error,
    },
    response::{error::WebError, WebResponse, WebResult},
};
use ng_gateway_contracts::management::point::{PointPageRecord, PointPageView};
use ng_gateway_domain::{
    domain::point::PointInfo, ports::topology::PointRows, web::input::RequestInput,
};
use std::io;

/// Map receiving allocation refusal to the existing HTTP capacity outcome.
fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}

/// Decode complete selected rows before publishing any admitted DTO collection.
fn records<T>(
    snapshot: &dyn PointRows,
    input: &RequestInput<()>,
    project: impl Fn(PointInfo) -> T,
) -> WebResult<RequestInput<Vec<T>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<T>> {
            let mut records = Vec::new();
            let mut index = 0;
            while let Some(fields) = snapshot.fields_at(index, &mut |bytes| {
                topology::driver_config(bytes, original, &mut scope)
            }) {
                let fields = fields.map_err(topology::failure)?;
                index += 1;
                let value = PointInfo {
                    id: fields.id,
                    device_id: fields.device_id,
                    name: scope.string::<Failure>(fields.name).map_err(capacity)?,
                    key: scope.string::<Failure>(fields.key).map_err(capacity)?,
                    r#type: fields.r#type,
                    data_type: fields.data_type,
                    access_mode: fields.access_mode,
                    unit: fields
                        .unit
                        .map(|value| scope.string::<Failure>(value).map_err(capacity))
                        .transpose()?,
                    min_value: fields.min_value,
                    max_value: fields.max_value,
                    transform_data_type: fields.transform_data_type,
                    transform_scale: fields.transform_scale,
                    transform_offset: fields.transform_offset,
                    transform_negate: fields.transform_negate,
                    driver_config: fields.driver_config,
                };
                scope.push(&mut records, project(value)).map_err(capacity)?;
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

/// Retain the original receipt for both complete DTOs and decode failures.
pub(super) fn receive_records(
    snapshot: &dyn PointRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<PointInfo>>> {
    match records(snapshot, &input, std::convert::identity) {
        Ok(records) => records.map(Ok),
        Err(error) => input.map(|()| Err(error)),
    }
}

/// Preserve the list wire shape and selected SQL order through response publication.
pub(super) fn receive_list(
    snapshot: &dyn PointRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<Vec<PointInfo>>>> {
    receive_records(snapshot, input).map(|result| result.map(WebResponse::ok))
}

/// Publish exactly one complete DTO from an existing detail snapshot.
pub(super) fn receive_detail(
    snapshot: &dyn PointRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<PointInfo>>> {
    receive_records(snapshot, input).map(|result| {
        let mut rows = result?;
        if rows.len() != 1 {
            return Err(WebError::InternalError(
                "point detail snapshot is not singular".into(),
            ));
        }
        let row = rows
            .pop()
            .ok_or_else(|| WebError::InternalError("point detail snapshot lost its row".into()))?;
        Ok(WebResponse::ok(row))
    })
}

/// Publish point data in the page view within the original receiving lease.
pub(super) fn receive_page(
    snapshot: &dyn PointRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<PointPageView>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "point page snapshot omitted pagination".into(),
            ))
        });
    };
    let records = records(snapshot, &input, |point| PointPageRecord {
        id: point.id,
        device_id: point.device_id,
        name: point.name,
        key: point.key,
        r#type: point.r#type as i16,
        data_type: point.data_type as i16,
        access_mode: point.access_mode as i16,
        unit: point.unit,
        min_value: point.min_value,
        max_value: point.max_value,
        transform_data_type: point.transform_data_type.map(|kind| kind as i16),
        transform_scale: point.transform_scale,
        transform_offset: point.transform_offset,
        transform_negate: point.transform_negate,
        driver_config: point.driver_config,
    });
    match records {
        Ok(records) => records.map(|records| {
            Ok(WebResponse::ok(PointPageView {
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
