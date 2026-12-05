//! Bound the result that survives the workbook's blocking producer.

use crate::response::error::WebError;
use ng_gateway_domain::domain::{
    configuration::ConfigurationFootprint,
    import::{
        ImportPreview, PreparedActionCommit, PreparedDeviceCommit, PreparedDevicePointsCommit,
        PreparedPointCommit,
    },
};
use ng_gateway_sdk::ui_schema::FieldError;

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

impl WorkbookResult for PreparedDeviceCommit {
    fn retained_bytes(&self, work_limit: usize) -> Option<usize> {
        ConfigurationFootprint::devices(&self.devices, work_limit)
            .ok()?
            .bytes
            .checked_add(diagnostic_bytes(&self.errors, self.errors.capacity())?)
    }
}

impl WorkbookResult for PreparedDevicePointsCommit {
    fn retained_bytes(&self, work_limit: usize) -> Option<usize> {
        ConfigurationFootprint::imported_devices(&self.devices, work_limit)
            .ok()?
            .bytes
            .checked_add(diagnostic_bytes(&self.errors, self.errors.capacity())?)
    }
}

impl WorkbookResult for PreparedPointCommit {
    fn retained_bytes(&self, work_limit: usize) -> Option<usize> {
        ConfigurationFootprint::points(&self.points, work_limit)
            .ok()?
            .bytes
            .checked_add(diagnostic_bytes(&self.errors, self.errors.capacity())?)
    }
}

impl WorkbookResult for PreparedActionCommit {
    fn retained_bytes(&self, work_limit: usize) -> Option<usize> {
        ConfigurationFootprint::actions(&self.actions, work_limit)
            .ok()?
            .bytes
            .checked_add(diagnostic_bytes(&self.errors, self.errors.capacity())?)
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
        WebError::RequestTimeout
        | WebError::TooManyRequests
        | WebError::PayloadTooLarge
        | WebError::Unauthorized
        | WebError::ServiceUnavailable => 0,
        WebError::AllocationCapacity(_)
        | WebError::NetworkAdmission(_)
        | WebError::InternalStorage(_)
        | WebError::StorageError(_) => reservation,
    }
}
