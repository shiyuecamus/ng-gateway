//! Complete workbook validation before any configuration command is submitted.

pub(crate) mod transport;
mod transport_quota;

use actix_web::web;
use ng_gateway_error::{web::WebError, WebResult};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_sdk::ui_schema::{
    workbook::TemplateReadLimits, DriverEntityTemplate, FieldError, TemplateRow, ValidatedRow,
};

/// A template-only service can bind a real isolated pool without starting a Gateway.
/// The application owns this binding; request headers and payloads cannot select it.
/// The normal host continues to use its original process-owned database.
pub(super) async fn read_database(
    scoped: Option<web::Data<sea_orm::DatabaseConnection>>,
) -> WebResult<sea_orm::DatabaseConnection> {
    match scoped {
        Some(database) => Ok(database.get_ref().clone()),
        None => Ok(ng_gateway_repository::get_db_connection().await?),
    }
}

/// Encoded bytes keep the exact original capacity receipt until their last response alias retires.
pub(super) struct ExportBody(RequestInput<Vec<u8>>);

impl From<RequestInput<Vec<u8>>> for ExportBody {
    fn from(value: RequestInput<Vec<u8>>) -> Self {
        Self(value)
    }
}

impl AsRef<[u8]> for ExportBody {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

/// Preserve preview diagnostics while refusing an incomplete commit batch.
pub(super) fn validate_for_commit(
    template: &DriverEntityTemplate,
    rows: Vec<TemplateRow>,
    locale: &str,
    limits: &TemplateReadLimits,
    check: &mut dyn FnMut() -> Result<(), ng_gateway_sdk::error::DriverError>,
) -> WebResult<(Vec<ValidatedRow>, Vec<FieldError>, usize)> {
    let total = rows.len();
    let validation = template
        .validate_and_normalize_rows(rows, locale, limits, check)
        .map_err(transport::parse_error)?;
    let (valid, errors, warnings) = (validation.rows, validation.errors, validation.summary.warn);
    if valid.len() != total || !errors.is_empty() {
        let invalid = total.saturating_sub(valid.len());
        let detail = errors.first().map_or_else(
            || "incomplete row validation".to_owned(),
            |error| {
                format!(
                    "row {}, field {}: {}",
                    error.row, error.field, error.message
                )
            },
        );
        return Err(WebError::UnprocessableEntity(format!(
            "Import rejected: {invalid} of {total} rows are invalid; {detail}. No configuration was submitted"
        )));
    }
    Ok((valid, errors, warnings))
}

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/import/mod.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/import/resource.rs"]
mod resource_tests;
