//! Complete workbook validation before any configuration command is submitted.

mod retained;
pub(crate) mod transport;
mod transport_quota;

use crate::response::{error::WebError, WebResult};
use ng_gateway_domain::{error::storage::StorageError, web::input::RequestInput};
use ng_gateway_sdk::{
    error::DriverError,
    ui_schema::{
        workbook::TemplateReadLimits, DriverEntityTemplate, FieldError, TemplateRow, ValidatedRow,
    },
};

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

/// Keep the commit routes' original not-found and database responses.
pub(super) fn commit_template_error(error: StorageError) -> WebError {
    match error {
        StorageError::EntityNotFound(entity) => WebError::NotFound(entity),
        other => other.into(),
    }
}

/// Preserve preview diagnostics while refusing an incomplete commit batch.
pub(super) fn validate_for_commit(
    template: &DriverEntityTemplate,
    rows: Vec<TemplateRow>,
    locale: &str,
    limits: &TemplateReadLimits,
    check: &mut dyn FnMut() -> Result<(), DriverError>,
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
#[path = "../../../../tests/unit/api/boot/import.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/import/resource.rs"]
mod resource_tests;
