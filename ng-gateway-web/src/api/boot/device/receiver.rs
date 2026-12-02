//! Admitted DeviceInfo read responses.
use super::super::topology;
use crate::{
    ingress::{
        decode::{Failure, Scope},
        input_error,
    },
    response::{error::WebError, WebResponse, WebResult},
};
use ng_gateway_contracts::management::device::{DevicePageRecord, DevicePageView};
use ng_gateway_domain::{
    domain::device::DeviceInfo, ports::topology::DeviceRows, web::input::RequestInput,
};
use std::io;

fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}
fn decode<T>(
    snapshot: &dyn DeviceRows,
    input: &RequestInput<()>,
    project: impl Fn(DeviceInfo) -> T,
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
                let value = DeviceInfo {
                    id: fields.id,
                    channel_id: fields.channel_id,
                    device_name: scope
                        .string::<Failure>(fields.device_name)
                        .map_err(capacity)?,
                    device_type: scope
                        .string::<Failure>(fields.device_type)
                        .map_err(capacity)?,
                    status: fields.status,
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
/// Decode every selected row before returning the admitted device records.
pub(in crate::api::boot) fn receive_records(
    snapshot: &dyn DeviceRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<DeviceInfo>>> {
    match decode(snapshot, &input, std::convert::identity) {
        Ok(rows) => rows.map(Ok),
        Err(error) => input.map(|()| Err(error)),
    }
}
/// Preserve the original complete channel-list wire shape and SQL order.
pub(in crate::api::boot) fn receive_by_channel(
    snapshot: &dyn DeviceRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<Vec<DeviceInfo>>>> {
    receive_records(snapshot, input).map(|result| result.map(WebResponse::ok))
}
/// Retain the actual single-row DTO through normal response publication.
pub(in crate::api::boot) fn receive_detail(
    snapshot: &dyn DeviceRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<DeviceInfo>>> {
    receive_records(snapshot, input).map(|result| {
        let mut rows = result?;
        if rows.len() != 1 {
            return Err(WebError::InternalError(
                "device detail snapshot is not singular".into(),
            ));
        }
        let row = rows
            .pop()
            .ok_or_else(|| WebError::InternalError("device detail snapshot lost its row".into()))?;
        Ok(WebResponse::ok(row))
    })
}
/// Publish device data in the page view within the original receiving lease.
pub(in crate::api::boot) fn receive_page(
    snapshot: &dyn DeviceRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<DevicePageView>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "device page snapshot omitted pagination".into(),
            ))
        });
    };
    let records = decode(snapshot, &input, |device| DevicePageRecord {
        id: device.id,
        channel_id: device.channel_id,
        device_name: device.device_name,
        device_type: device.device_type,
        status: device.status as i16,
        driver_config: device.driver_config,
    });
    match records {
        Ok(records) => records.map(|records| {
            Ok(WebResponse::ok(DevicePageView {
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
