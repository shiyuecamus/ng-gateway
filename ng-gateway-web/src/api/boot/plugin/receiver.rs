//! Admitted PluginInfo materialization, preserving the original partial-model decode order.
use crate::ingress::{
    decode::{Failure, Scope},
    input_error,
};
use ng_gateway_error::{web::WebError, WebResult};
use ng_gateway_models::json_bound::value_bound_from_slice;
use ng_gateway_models::{
    domain::{common::PageResult, plugin::PluginInfo},
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::plugin::read::{PluginRow, PluginSnapshot, ReadError};
use serde_json::Value;
use std::io;

/// Keep original database errors distinct from capacity and invalid paging.
pub(in crate::api::boot) fn failure(error: ReadError) -> WebError {
    match error {
        ReadError::Storage(error) => error.into(),
        ReadError::Capacity => WebError::TooManyRequests,
        ReadError::InvalidPage => WebError::BadRequest(error.to_string()),
    }
}
/// Map actual Scope backing refusal to the existing HTTP capacity response.
fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}
/// Copy one borrowed native string after original-domain admission.
fn text(scope: &mut Scope, value: &str) -> WebResult<String> {
    scope.string::<Failure>(value).map_err(capacity)
}
/// Decode all fields in original order before publishing any received records.
fn records(
    snapshot: &PluginSnapshot,
    input: &RequestInput<()>,
) -> WebResult<RequestInput<Vec<PluginInfo>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<PluginInfo>> {
            let mut records = Vec::new();
            for row in snapshot.rows() {
                // DerivePartialModel 2.0.4 attempts every field in declaration order.
                // DbErr is immediate; required NULL is resolved only after all attempts.
                let prefix = row.prefix().map_err(failure)?;
                let metadata = match row.metadata_json().map_err(failure)? {
                    None => None,
                    Some(bytes) => {
                        let work = bytes
                            .len()
                            .checked_mul(10)
                            .and_then(|value| value.checked_add(4096))
                            .ok_or(WebError::TooManyRequests)?;
                        let _working = original.reserve(work).ok_or(WebError::TooManyRequests)?;
                        let bound =
                            value_bound_from_slice(bytes, 0).map_err(PluginRow::metadata_error)?;
                        scope.reserve::<Failure>(bound.peak).map_err(capacity)?;
                        let value: Value =
                            serde_json::from_slice(bytes).map_err(PluginRow::metadata_error)?;
                        scope
                            .release::<Failure>(bound.peak - bound.retained)
                            .map_err(capacity)?;
                        Some(value)
                    }
                };
                let dates = row.dates().map_err(failure)?;
                let fields = prefix.finish(metadata, dates).map_err(failure)?;
                let value = PluginInfo {
                    id: fields.id,
                    name: text(&mut scope, fields.name)?,
                    description: fields
                        .description
                        .map(|value| text(&mut scope, value))
                        .transpose()?,
                    plugin_type: text(&mut scope, fields.plugin_type)?,
                    source: fields.source,
                    version: text(&mut scope, fields.version)?,
                    boot_contract: text(&mut scope, fields.boot_contract)?,
                    sdk_version: text(&mut scope, fields.sdk_version)?,
                    os_type: fields.os_type,
                    os_arch: fields.os_arch,
                    size: fields.size,
                    path: text(&mut scope, fields.path)?,
                    checksum: text(&mut scope, fields.checksum)?,
                    metadata: fields.metadata,
                    created_at: fields.created_at,
                    updated_at: fields.updated_at,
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

/// Keep complete DTOs and original decode errors in their receiving owner.
pub(in crate::api::boot) fn receive_records(
    snapshot: PluginSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<PluginInfo>>> {
    match records(&snapshot, &input) {
        Ok(rows) => rows.map(Ok),
        Err(error) => input.map(|()| Err(error)),
    }
}

/// Resolve a singular complete DTO before the export caller may move two fields.
pub(in crate::api::boot) fn receive_info(
    snapshot: PluginSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<PluginInfo>> {
    receive_records(snapshot, input).map(|result| {
        let mut rows = result?;
        if rows.len() != 1 {
            return Err(WebError::InternalError(
                "plugin detail snapshot is not singular".into(),
            ));
        }
        rows.pop()
            .ok_or_else(|| WebError::InternalError("plugin detail snapshot lost its row".into()))
    })
}

/// Preserve the original list wire shape and SQL order.
pub(super) fn receive_list(
    snapshot: PluginSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<Vec<PluginInfo>>>> {
    receive_records(snapshot, input).map(|result| result.map(WebResponse::ok))
}

/// Retain the complete single-row DTO through its normal response publication.
pub(super) fn receive_detail(
    snapshot: PluginSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<PluginInfo>>> {
    receive_info(snapshot, input).map(|result| result.map(WebResponse::ok))
}

/// Preserve count-before-rows metadata without preallocating from requested pageSize.
pub(super) fn receive_page(
    snapshot: PluginSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<PageResult<PluginInfo>>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "plugin page snapshot omitted pagination".into(),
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
