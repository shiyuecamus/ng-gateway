//! Two native drivers observe and share the one original host-wide Ethernet registry.

use ng_gateway_native::ethernet_capture::EthernetCaptureProvider;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{error::DriverError, southward::transport::ethernet::EthernetCaptureRegistry};
use std::{error::Error as StdError, sync::Arc};

#[test]
fn native_ethernet_admission_preserves_original_interface_exclusion_and_bytes(
) -> Result<(), Box<dyn StdError>> {
    let original = ByteBudget::try_new(64 * 1024)?;
    let baseline = original.used_bytes();
    let registry = EthernetCaptureRegistry::new(2, 12000)?;
    let provider = EthernetCaptureProvider::new(&original, Arc::clone(&registry))?;
    // SAFETY: Both receivers retain one exact original registry published by the fixture.
    let first = unsafe { EthernetCaptureRegistry::from_abi(provider.callbacks()) }
        .map_err(|status| format!("first Ethernet installation status {status}"))?;
    // SAFETY: The same live original registry supplies this second table.
    let second = unsafe { EthernetCaptureRegistry::from_abi(provider.callbacks()) }
        .map_err(|status| format!("second Ethernet installation status {status}"))?;
    let first = Arc::new(first);
    let second = Arc::new(second);
    let capture = first.acquire(711, 4096)?;
    let runtime = second.reserve_runtime(4096)?;
    assert_eq!(runtime.bytes(), 4096);
    assert!(matches!(
        second.acquire(711, 1),
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert!(matches!(
        first.reserve_runtime(4096),
        Err(DriverError::ResourceExhausted { .. })
    ));
    let foreign = second.acquire(712, 1024)?;
    assert!(matches!(
        first.acquire(713, 1),
        Err(DriverError::ResourceExhausted { .. })
    ));
    let seen = first.observation()?;
    let host = registry.observation()?;
    assert_eq!(seen.owner_id, host.owner_id);
    assert_eq!(seen.used_interfaces, 2);
    assert_eq!(seen.capture_bytes, 5120);
    assert_eq!(seen.runtime_bytes, 4096);
    assert_eq!(seen.refused_occupied_interface, 1);
    assert_eq!(seen.refused_interface_count, 1);
    assert_eq!(seen.refused_runtime_bytes, 1);
    assert_eq!(first.reserved_bytes()?, 9216);
    drop(provider);
    assert!(matches!(
        first.observation(),
        Err(DriverError::ServiceUnavailable)
    ));
    drop(first);
    drop(second);
    assert_eq!(registry.reserved_bytes()?, 9216);
    capture.release()?;
    drop(foreign);
    assert_eq!(registry.reserved_bytes()?, 4096);
    runtime.release()?;
    assert_eq!(registry.reserved_bytes()?, 0);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
