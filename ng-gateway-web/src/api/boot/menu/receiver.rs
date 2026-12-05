//! Complete MenuInfo receiving before endpoint filtering and flat tree construction.
use super::forest::MenuResponse;
use crate::{
    ingress::{
        decode::{Failure, Scope},
        input_error,
    },
    response::{error::WebError, WebResult},
};
use ng_gateway_domain::{
    domain::menu::MenuInfo,
    ports::menu::{MenuReadError, MenuRows},
    web::input::RequestInput,
};
use std::io::ErrorKind as StdErrorKind;

/// Keep original database errors separate from actual receiving refusal.
pub(in crate::api::boot) fn failure(error: MenuReadError) -> WebError {
    match error {
        MenuReadError::Storage(error) => error.into(),
        MenuReadError::Capacity => WebError::TooManyRequests,
    }
}
fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}
fn text(scope: &mut Scope, value: &str) -> WebResult<String> {
    scope.string::<Failure>(value).map_err(capacity)
}
/// Decode all thirteen original fields before any filter or projection may run.
pub(in crate::api::boot) fn receive_records(
    snapshot: &dyn MenuRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<MenuInfo>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<MenuInfo>> {
            let mut values = Vec::new();
            for fields in (0..).map_while(|index| snapshot.fields_at(index)) {
                let fields = fields.map_err(failure)?;
                let value = MenuInfo {
                    id: fields.id,
                    parent_id: fields.parent_id,
                    name: text(&mut scope, fields.name)?,
                    r#type: fields.r#type,
                    path: fields.path.map(|v| text(&mut scope, v)).transpose()?,
                    component: fields.component.map(|v| text(&mut scope, v)).transpose()?,
                    sort: fields.sort,
                    title: fields.title.map(|v| text(&mut scope, v)).transpose()?,
                    icon: fields.icon.map(|v| text(&mut scope, v)).transpose()?,
                    affix_tab: fields.affix_tab,
                    keep_alive: fields.keep_alive,
                    hide_in_menu: fields.hide_in_menu,
                    hide_children_in_menu: fields.hide_children_in_menu,
                };
                scope.push(&mut values, value).map_err(capacity)?;
            }
            Ok(values)
        })();
        match decoded {
            Ok(values) => Ok((values, scope.into_credit())),
            Err(error) => {
                domain_error = Some(error);
                Err(StdErrorKind::InvalidData.into())
            }
        }
    });
    match result {
        Ok(values) => values.map(Ok),
        Err(error) => input.map(|()| Err(domain_error.unwrap_or_else(|| input_error(error)))),
    }
}
/// Preserve all-menu's exact case-sensitive filtering after every row decoded.
pub(in crate::api::boot) fn render_all(
    records: RequestInput<WebResult<Vec<MenuInfo>>>,
) -> RequestInput<WebResult<MenuResponse>> {
    let records = match records.transpose() {
        Ok(records) => records,
        Err(error) => return error.map(Err),
    };
    let parts = records.into_parts();
    let mut menus = parts.value;
    menus.retain(|menu| {
        menu.path
            .as_ref()
            .is_some_and(|path| !path.contains("tenant-package"))
    });
    let result = MenuResponse::new(menus, parts.retention.origin().allocation_budget())
        .map_err(WebError::from);
    parts.retention.wrap(result)
}
/// Assigned menus are not filtered and missing authorization ancestors are never invented.
pub(in crate::api::boot) fn render_accessible(
    records: RequestInput<WebResult<Vec<MenuInfo>>>,
) -> RequestInput<WebResult<MenuResponse>> {
    let records = match records.transpose() {
        Ok(records) => records,
        Err(error) => return error.map(Err),
    };
    let parts = records.into_parts();
    let result = MenuResponse::new(parts.value, parts.retention.origin().allocation_budget())
        .map_err(WebError::from);
    parts.retention.wrap(result)
}
