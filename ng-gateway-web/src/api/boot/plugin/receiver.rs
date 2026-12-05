//! Admitted PluginInfo materialization, preserving the original partial-model decode order.
use crate::{
    ingress::{
        decode::{Failure, Scope},
        input_error,
    },
    response::{error::WebError, WebResponse, WebResult},
};
use ng_gateway_contracts::management::plugin::{PluginPageRecord, PluginPageView};
use ng_gateway_domain::{
    domain::plugin::PluginInfo,
    json_bound::value_bound_from_slice,
    ports::plugin_read::{PluginReadError, PluginRowView, PluginRows},
    web::input::RequestInput,
};
use serde_json::Value;
use std::{convert, io::ErrorKind as StdErrorKind, ops::ControlFlow};

/// Keep original database errors distinct from capacity and invalid paging.
pub(in crate::api::boot) fn failure(error: PluginReadError) -> WebError {
    match error {
        PluginReadError::Storage(error) => error.into(),
        PluginReadError::Capacity => WebError::TooManyRequests,
        PluginReadError::PageCount(error) => WebError::InternalError(error.message().into()),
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
fn records<T>(
    snapshot: &dyn PluginRows,
    input: &RequestInput<()>,
    project: impl Fn(PluginInfo) -> T,
) -> WebResult<RequestInput<Vec<T>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let mut records = Vec::new();
        let mut decode_row = |row: &dyn PluginRowView| -> WebResult<()> {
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
                    let bound = value_bound_from_slice(bytes, 0)
                        .map_err(|error| row.metadata_error(error))?;
                    scope.reserve::<Failure>(bound.peak).map_err(capacity)?;
                    let value: Value =
                        serde_json::from_slice(bytes).map_err(|error| row.metadata_error(error))?;
                    scope
                        .release::<Failure>(bound.peak - bound.retained)
                        .map_err(capacity)?;
                    Some(value)
                }
            };
            let fields = row.finish(prefix, metadata).map_err(failure)?;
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
            scope.push(&mut records, project(value)).map_err(capacity)
        };
        snapshot.visit(&mut |row| match decode_row(row) {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => {
                domain_error = Some(error);
                ControlFlow::Break(())
            }
        });
        if domain_error.is_some() {
            Err(StdErrorKind::InvalidData.into())
        } else {
            Ok((records, scope.into_credit()))
        }
    });
    result.map_err(|error| domain_error.unwrap_or_else(|| input_error(error)))
}

/// Keep complete DTOs and original decode errors in their receiving owner.
pub(in crate::api::boot) fn receive_records(
    snapshot: &dyn PluginRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<PluginInfo>>> {
    match records(snapshot, &input, convert::identity) {
        Ok(rows) => rows.map(Ok),
        Err(error) => input.map(|()| Err(error)),
    }
}

/// Resolve a singular complete DTO before the export caller may move two fields.
pub(in crate::api::boot) fn receive_info(
    snapshot: &dyn PluginRows,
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
    snapshot: &dyn PluginRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<Vec<PluginInfo>>>> {
    receive_records(snapshot, input).map(|result| result.map(WebResponse::ok))
}

/// Retain the complete single-row DTO through its normal response publication.
pub(super) fn receive_detail(
    snapshot: &dyn PluginRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<PluginInfo>>> {
    receive_info(snapshot, input).map(|result| result.map(WebResponse::ok))
}

/// Publish the page view while retaining the original admitted row backing.
pub(super) fn receive_page(
    snapshot: &dyn PluginRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<PluginPageView>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "plugin page snapshot omitted pagination".into(),
            ))
        });
    };
    let records = records(snapshot, &input, |row| PluginPageRecord {
        id: row.id,
        name: row.name,
        description: row.description,
        plugin_type: row.plugin_type,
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
            Ok(WebResponse::ok(PluginPageView {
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
