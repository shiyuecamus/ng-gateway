//! The installed application's original runtime owns every point authorization decision.

use crate::{endpoint::Endpoint, runtime_changes::status};

use ng_gateway_runtime::{admission::ByteBudget, allocation::Buffer};
use ng_gateway_sdk::{
    ffi::abi::{
        NgByteSlice, NgHostPointMetadata, NgPointLookup, NgPointMetadata, NgPointReceiver,
        NG_POINT_BY_ID, NG_POINT_BY_PATH, NG_POINT_LIST, NG_STATUS_INVALID_BUFFER,
        NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
    },
    northward::runtime_api::NorthwardRuntimeApi,
};
use std::{
    ffi::c_void,
    io::Result as StdResult,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice, str,
    sync::Arc,
};

struct Installed {
    original: ByteBudget,
    scoped: Arc<dyn NorthwardRuntimeApi>,
}

/// Synchronous point metadata provider tied to one active application.
pub struct PointMetadataProvider {
    endpoint: Endpoint<Installed>,
}

impl PointMetadataProvider {
    /// Preserve the host's original indexed, permission-checked metadata API.
    pub fn new(original: &ByteBudget, scoped: Arc<dyn NorthwardRuntimeApi>) -> StdResult<Self> {
        let endpoint = Endpoint::new(original, || Installed {
            original: original.clone(),
            scoped,
        })?;
        Ok(Self { endpoint })
    }

    /// Publish the original context for one native client to retain.
    pub fn callbacks(&self) -> NgHostPointMetadata {
        NgHostPointMetadata {
            owner: self.endpoint.callbacks(),
            lookup: Some(lookup),
        }
    }

    /// Retire this callback so that its old native client can no longer query.
    pub fn close(&self) {
        self.endpoint.close();
    }
}

unsafe extern "C" fn lookup(
    context: *mut c_void,
    query: NgPointLookup,
    receiver: NgPointReceiver,
) -> u32 {
    // SAFETY: The trusted native caller retains this provider through the synchronous lookup.
    let Some(installed) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    let Some(visit) = receiver.receive else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if receiver.context.is_null() {
        return NG_STATUS_INVALID_BUFFER;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let absent = [query.channel, query.device, query.point_key]
            .into_iter()
            .all(|value| value.data.is_null() && value.len == 0);
        let point = match query.kind {
            NG_POINT_BY_ID if absent => installed.scoped.get_point_meta(query.point_id),
            NG_POINT_BY_PATH if query.point_id == 0 => {
                let total = query
                    .channel
                    .len
                    .checked_add(query.device.len)
                    .and_then(|bytes| bytes.checked_add(query.point_key.len));
                if total.is_none_or(|bytes| bytes > installed.original.limit() as u64) {
                    return NG_STATUS_RESOURCE_LIMIT;
                }
                // SAFETY: The caller keeps the exact UTF-8 query buffers live during lookup.
                let (Some(channel), Some(device), Some(key)) = (unsafe {
                    (
                        query_text(query.channel),
                        query_text(query.device),
                        query_text(query.point_key),
                    )
                }) else {
                    return NG_STATUS_INVALID_BUFFER;
                };
                installed
                    .scoped
                    .get_point_meta_by_path(channel, device, key)
            }
            NG_POINT_LIST if absent && query.point_id == 0 => {
                let points = match installed.scoped.list_point_meta() {
                    Ok(points) => points,
                    Err(error) => return status(error),
                };
                let Ok(batch) = Buffer::try_new(&installed.original, points.len(), |index| {
                    NgPointMetadata::from(points[index].as_ref())
                }) else {
                    return NG_STATUS_RESOURCE_LIMIT;
                };
                // SAFETY: The raw contiguous array and every original host field remain live.
                return unsafe { visit(receiver.context, batch.as_ptr(), batch.len() as u64) };
            }
            _ => return NG_STATUS_INVALID_BUFFER,
        };
        let point = match point {
            Ok(point) => point,
            Err(error) => return status(error),
        };
        if let Some(point) = point {
            let row = NgPointMetadata::from(point.as_ref());
            // SAFETY: The row and its original fields stay live through the callback.
            unsafe { visit(receiver.context, &row, 1) }
        } else {
            // SAFETY: A missing or forbidden value exposes only an empty synchronous receipt.
            unsafe { visit(receiver.context, ptr::null(), 0) }
        }
    }));
    result.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

unsafe fn query_text<'a>(raw: NgByteSlice) -> Option<&'a str> {
    let len = usize::try_from(raw.len).ok()?;
    if len > isize::MAX as usize || raw.data.is_null() {
        return None;
    }
    // SAFETY: The caller lends this entire immutable byte range until lookup returns.
    str::from_utf8(unsafe { slice::from_raw_parts(raw.data, len) }).ok()
}
