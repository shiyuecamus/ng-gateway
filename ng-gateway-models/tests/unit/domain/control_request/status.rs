//! Credential readiness preserves the original status projection and actual text owner.
use super::ControlServiceStatus;
use ng_gateway_error::NGError;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use std::{error::Error, io};

type TestResult = Result<(), Box<dyn Error>>;

const BOOTSTRAP: &str =
    "An enabled administrator must finish credential setup before new controls can be admitted";

#[test]
fn credential_status_keeps_original_fault_priority_and_wire_fields() -> TestResult {
    for credential_ready in [false, true] {
        for available in [false, true] {
            for previous_fault in [None, Some(""), Some("earlier durable fault")] {
                let original = ByteBudget::try_new(64 * 1024)?;
                let receiving = DataLease::from(ByteLease::new(original.clone()));
                let mut actual = ControlServiceStatus {
                    available,
                    fault: previous_fault.map(str::to_owned),
                    active_operations: 3,
                    maximum_active_operations: 7,
                };
                let original_pointer = actual.fault.as_ref().map(|value| value.as_ptr());
                let mut expected = ControlServiceStatus {
                    available,
                    fault: previous_fault.map(str::to_owned),
                    active_operations: 3,
                    maximum_active_operations: 7,
                };
                if !credential_ready {
                    expected.available = false;
                    expected.fault.get_or_insert_with(|| BOOTSTRAP.into());
                }
                actual.apply_credential_readiness(credential_ready, &receiving)?;
                assert_eq!(
                    serde_json::to_value(&actual)?,
                    serde_json::to_value(&expected)?
                );
                if previous_fault.is_some() {
                    assert_eq!(
                        actual.fault.as_ref().map(|value| value.as_ptr()),
                        original_pointer
                    );
                }
                let expected_bytes = if !credential_ready && previous_fault.is_none() {
                    BOOTSTRAP.len()
                } else {
                    0
                };
                assert_eq!(receiving.bytes(), expected_bytes);
            }
        }
    }
    Ok(())
}

#[test]
fn bootstrap_status_copy_refuses_recovers_and_retains_the_last_receipt() -> TestResult {
    let original = ByteBudget::try_new(64 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let alias = receiving.clone();
    let mut status = ControlServiceStatus {
        available: true,
        fault: None,
        active_operations: 2,
        maximum_active_operations: 9,
    };
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let pressure = Buffer::try_new(&original, available, |_| 0_u8)?;
    assert!(matches!(
        status.apply_credential_readiness(false, &receiving),
        Err(NGError::DataAdmission)
    ));
    assert!(!status.available);
    assert!(status.fault.is_none());
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);
    status.apply_credential_readiness(false, &receiving)?;
    let text = status
        .fault
        .as_ref()
        .ok_or("bootstrap diagnostic missing")?;
    assert_eq!(text, BOOTSTRAP);
    assert_eq!(text.capacity(), BOOTSTRAP.len());
    assert_eq!(receiving.bytes(), text.capacity());
    assert_eq!(
        (status.active_operations, status.maximum_active_operations),
        (2, 9)
    );
    drop(status);
    drop(receiving);
    assert!(original.used_bytes() > baseline);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
