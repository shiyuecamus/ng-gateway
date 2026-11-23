//! DeviceInfo receiving and post-create matching without a second name/id map.
use crate::ingress::{
    decode::{Failure, Scope},
    input_error,
};
use ng_gateway_error::{web::WebError, WebResult};
use ng_gateway_models::json_bound::value_bound_from_slice;
use ng_gateway_models::{
    domain::{common::PageResult, device::DeviceInfo},
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::device::read::{DeviceRow, DeviceSnapshot, ReadError};
use serde_json::Value;
use std::io;

/// Preserve original storage failures while separating quota and invalid-page outcomes.
pub(in crate::api::boot) fn failure(error: ReadError) -> WebError {
    match error {
        ReadError::Storage(error) => error.into(),
        ReadError::Capacity => WebError::TooManyRequests,
        ReadError::InvalidPage => WebError::BadRequest(error.to_string()),
    }
}
fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}
fn decode(
    snapshot: &DeviceSnapshot,
    input: &RequestInput<()>,
) -> WebResult<RequestInput<Vec<DeviceInfo>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<DeviceInfo>> {
            let mut records = Vec::new();
            for row in snapshot.rows() {
                let prefix = row.prefix().map_err(failure)?;
                let driver_config = match row.driver_json().map_err(failure)? {
                    None => None,
                    Some(bytes) => {
                        let work = bytes
                            .len()
                            .checked_mul(10)
                            .and_then(|n| n.checked_add(4096))
                            .ok_or(WebError::TooManyRequests)?;
                        let _working = original.reserve(work).ok_or(WebError::TooManyRequests)?;
                        let bound =
                            value_bound_from_slice(bytes, 0).map_err(DeviceRow::json_error)?;
                        scope.reserve::<Failure>(bound.peak).map_err(capacity)?;
                        let value: Value =
                            serde_json::from_slice(bytes).map_err(DeviceRow::json_error)?;
                        scope
                            .release::<Failure>(bound.peak - bound.retained)
                            .map_err(capacity)?;
                        Some(value)
                    }
                };
                let fields = prefix.finish(driver_config).map_err(failure)?;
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
/// Decode every selected row before a consumer may match or filter devices.
pub(in crate::api::boot) fn receive_records(
    snapshot: DeviceSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<DeviceInfo>>> {
    match decode(&snapshot, &input) {
        Ok(rows) => rows.map(Ok),
        Err(error) => input.map(|()| Err(error)),
    }
}
/// Preserve the original complete channel-list wire shape and SQL order.
pub(in crate::api::boot) fn receive_by_channel(
    snapshot: DeviceSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<Vec<DeviceInfo>>>> {
    receive_records(snapshot, input).map(|result| result.map(WebResponse::ok))
}
/// Retain the actual single-row DTO through normal response publication.
pub(in crate::api::boot) fn receive_detail(
    snapshot: DeviceSnapshot,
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
/// Preserve original page metadata while deriving actual storage only from received rows.
pub(in crate::api::boot) fn receive_page(
    snapshot: DeviceSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<PageResult<DeviceInfo>>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "device page snapshot omitted pagination".into(),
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
/// A sorted borrow of admitted device records for post-create name/type matching.
/// Construction establishes Rust (device_name, id) order in place. The private
/// shared slice prevents mutation from invalidating that order while lookup is live.
pub(in crate::api::boot) struct MatchingDevices<'a> {
    devices: &'a [DeviceInfo],
}

impl<'a> MatchingDevices<'a> {
    /// Sort only the worker's private owned records without allocating an index.
    /// Normal by-channel response ordering remains the original SQL ordering.
    pub(in crate::api::boot) fn new(devices: &'a mut [DeviceInfo]) -> Self {
        devices.sort_unstable_by(|left, right| {
            left.device_name
                .cmp(&right.device_name)
                .then_with(|| left.id.cmp(&right.id))
        });
        Self { devices }
    }

    /// Preserve the old HashMap's last matching id for this exact name and type.
    pub(in crate::api::boot) fn find_id(&self, name: &str, expected_type: &str) -> Option<i32> {
        let start = self
            .devices
            .partition_point(|device| device.device_name.as_str() < name);
        let end = self
            .devices
            .partition_point(|device| device.device_name.as_str() <= name);
        self.devices[start..end]
            .iter()
            .rev()
            .find(|device| device.device_type == expected_type)
            .map(|device| device.id)
    }
}
