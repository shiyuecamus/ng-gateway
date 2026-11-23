//! Native driver diagnostic projection only; no resolution, authorization or driver executes.
use super::*;
use ng_gateway_runtime::allocation::{Buffer, Shared};
use std::{error::Error, mem::discriminant};

/// Preserve original gateway families while funding only an actual new diagnostic copy.
#[test]
fn native_driver_error_families_text_refusal_and_recovery_match() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let receipt = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let cases: [fn() -> DriverError; 5] = [
        || DriverError::DataAdmission,
        || DriverError::ValidationError("invalid".into()),
        || DriverError::ConfigurationError("configuration".into()),
        || DriverError::InvalidStateError("state".into()),
        || DriverError::ExecutionError("failure".repeat(8192)),
    ];
    for make in cases {
        let error = make();
        let expected = match error {
            DriverError::DataAdmission => NGError::DataAdmission,
            DriverError::ValidationError(value) | DriverError::ConfigurationError(value) => {
                NGError::ConfigurationError(value)
            }
            DriverError::InvalidStateError(value) => NGError::ConfigurationConflict(value),
            other => NGError::DriverError(other.to_string()),
        };
        let actual = driver_error(make(), &receipt);
        assert_eq!(discriminant(&actual), discriminant(&expected));
        assert_eq!(actual.to_string(), expected.to_string());
    }
    let occupied = Buffer::try_new(&original, original.limit() - original.used_bytes(), |_| {
        0_u8
    })?;
    assert!(matches!(
        driver_error(DriverError::ExecutionError("native".into()), &receipt),
        NGError::DataAdmission
    ));
    drop(occupied);
    assert!(matches!(
        driver_error(DriverError::ExecutionError("native".into()), &receipt),
        NGError::DriverError(_)
    ));
    Ok(())
}
