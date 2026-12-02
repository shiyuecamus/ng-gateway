//! Credential readiness preserves the original status projection and fault.
use super::ControlServiceStatus;
use std::error::Error;

type TestResult = Result<(), Box<dyn Error>>;

const BOOTSTRAP: &str =
    "An enabled administrator must finish credential setup before new controls can be admitted";

#[test]
fn credential_status_keeps_original_fault_priority_and_wire_fields() -> TestResult {
    for credential_ready in [false, true] {
        for available in [false, true] {
            for previous_fault in [None, Some(""), Some("earlier durable fault")] {
                let mut actual = ControlServiceStatus {
                    available,
                    fault: previous_fault.map(str::to_owned),
                    active_operations: 3,
                    maximum_active_operations: 7,
                };
                let original_pointer = actual.fault.as_ref().map(|value| value.as_ptr());
                let expected = ControlServiceStatus {
                    available: available && credential_ready,
                    fault: previous_fault.map(str::to_owned),
                    active_operations: 3,
                    maximum_active_operations: 7,
                };
                let notice = actual.apply_credential_readiness(credential_ready);
                assert_eq!(
                    notice,
                    (!credential_ready && previous_fault.is_none()).then_some(BOOTSTRAP)
                );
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
            }
        }
    }
    Ok(())
}
