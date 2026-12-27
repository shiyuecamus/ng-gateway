//! Bound the result that survives the workbook's blocking producer.

use crate::response::error::WebError;
use ng_gateway_domain::domain::{configuration::ConfigurationChange, import::ImportPreview};
use ng_gateway_sdk::ui_schema::{workbook::commissioning::Table, FieldError};

/// Measure heap backing after the workbook, schema and intermediate rows retire.
pub(in crate::api::boot) trait WorkbookResult {
    /// Measure the backing the recipient will actually retain.
    fn retained_bytes(&self, work_limit: usize) -> Option<usize>;
}

/// The returned diagnostics retain their vector slots and both owned strings.
fn diagnostic_bytes(errors: &[FieldError], capacity: usize) -> Option<usize> {
    let slots = capacity.checked_mul(size_of::<FieldError>())?;
    errors.iter().try_fold(slots, |bytes, error| {
        bytes
            .checked_add(error.field.capacity())?
            .checked_add(error.message.capacity())
    })
}

impl WorkbookResult for ImportPreview {
    fn retained_bytes(&self, _: usize) -> Option<usize> {
        diagnostic_bytes(&self.errors, self.errors.capacity())
    }
}

impl WorkbookResult for ConfigurationChange {
    fn retained_bytes(&self, work_limit: usize) -> Option<usize> {
        self.retained_input(work_limit)
            .ok()
            .map(|footprint| footprint.bytes)
    }
}

impl WorkbookResult for Table {
    fn retained_bytes(&self, _: usize) -> Option<usize> {
        // The compressed file has already moved to the original request's storage credit.
        Some(self.row_bytes())
    }
}

impl WorkbookResult for Vec<u8> {
    fn retained_bytes(&self, _: usize) -> Option<usize> {
        Some(self.capacity())
    }
}

#[cfg(test)]
impl WorkbookResult for usize {
    fn retained_bytes(&self, _: usize) -> Option<usize> {
        Some(0)
    }
}

/// Borrow diagnostic backing without allocating a second representation of the native cause.
pub(super) fn error_bytes(error: &WebError, reservation: usize) -> usize {
    match error {
        WebError::BadRequest(message)
        | WebError::NotFound(message)
        | WebError::Forbidden(message)
        | WebError::UnprocessableEntity(message)
        | WebError::Conflict(message)
        | WebError::NativeRuntimeCapacity(message)
        | WebError::InternalError(message)
        | WebError::MultipartError(message) => message.capacity(),
        WebError::Unchanged
        | WebError::RequestTimeout
        | WebError::TooManyRequests
        | WebError::EngineeringCapacity(_)
        | WebError::EngineeringLimit { .. }
        | WebError::PayloadTooLarge
        | WebError::Unauthorized
        | WebError::ServiceUnavailable => 0,
        WebError::AllocationCapacity(_)
        | WebError::NetworkAdmission(_)
        | WebError::InternalStorage(_)
        | WebError::StorageError(_) => reservation,
    }
}
