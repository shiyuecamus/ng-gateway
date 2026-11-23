use ng_gateway_sdk::{error::DriverError, southward::transport::ethernet::EthernetCaptureRegistry};

/// Runtime and native capacity share one host budget but retain independent lifetimes.
#[test]
fn runtime_owners_remain_charged_after_their_interface_closes(
) -> Result<(), Box<dyn std::error::Error>> {
    let host = EthernetCaptureRegistry::new(2, 64)?;
    let model = host.reserve_runtime(48)?;
    assert!(matches!(
        host.acquire(1, 17),
        Err(DriverError::ResourceExhausted { .. })
    ));
    let capture = host.acquire(1, 16)?;
    assert_eq!(host.reserved_bytes()?, 64);
    let active = host.observation()?;
    assert_eq!((active.used_interfaces, active.peak_interfaces), (1, 1));
    assert_eq!(
        (
            active.capture_bytes,
            active.runtime_bytes,
            active.peak_bytes
        ),
        (16, 48, 64)
    );
    assert_eq!(active.refused_capture_bytes, 1);
    capture.release()?;
    assert_eq!(host.reserved_bytes()?, 48);
    assert!(matches!(
        host.reserve_runtime(17),
        Err(DriverError::ResourceExhausted { .. })
    ));
    let unfenced_interface = host.observation()?;
    assert_eq!(unfenced_interface.owner_id, active.owner_id);
    assert_eq!(unfenced_interface.used_interfaces, 0);
    assert_eq!(
        (
            unfenced_interface.capture_bytes,
            unfenced_interface.runtime_bytes
        ),
        (0, 48)
    );
    assert_eq!(unfenced_interface.refused_runtime_bytes, 1);
    model.release()?;
    let retired = host.observation()?;
    assert_eq!((retired.total_bytes, retired.peak_bytes), (0, 64));
    assert_eq!(host.reserved_bytes()?, 0);
    Ok(())
}

/// A cloned injected registry cannot create a private per-driver allocation escape.
#[test]
fn runtime_and_capture_admission_is_atomic_across_host_registry_clones(
) -> Result<(), Box<dyn std::error::Error>> {
    let host = EthernetCaptureRegistry::new(2, 64)?;
    let first = host.reserve_runtime(31)?;
    let peer = std::sync::Arc::clone(&host);
    let second = peer.reserve_runtime(31)?;
    assert!(matches!(
        peer.acquire(1, 3),
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert_eq!(host.reserved_bytes()?, 62);
    drop(first);
    let capture = host.acquire(1, 10)?;
    assert_eq!(host.reserved_bytes()?, 41);
    drop(second);
    drop(capture);
    assert_eq!(host.reserved_bytes()?, 0);
    assert!(matches!(
        host.reserve_runtime(0),
        Err(DriverError::ConfigurationError(_))
    ));
    Ok(())
}
use std::{
    error::Error,
    sync::{Arc, Barrier},
    thread,
};

#[test]
fn shared_host_registry_retains_interface_and_byte_ownership() -> Result<(), Box<dyn Error>> {
    let host = EthernetCaptureRegistry::new(2, 100)?;
    let first_driver = Arc::clone(&host);
    let second_driver = Arc::clone(&host);
    let retained_owner = first_driver.acquire(3, 60)?;
    drop(first_driver);
    assert!(matches!(
        second_driver.acquire(3, 1),
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert!(matches!(
        second_driver.acquire(4, 41),
        Err(DriverError::ResourceExhausted { .. })
    ));
    let other = second_driver.acquire(4, 40)?;
    assert!(matches!(
        host.acquire(5, 1),
        Err(DriverError::ResourceExhausted { .. })
    ));
    let sample = host.observation()?;
    assert_eq!((sample.used_interfaces, sample.peak_interfaces), (2, 2));
    assert_eq!(sample.refused_occupied_interface, 1);
    assert_eq!(sample.refused_interface_count, 1);
    assert_eq!(sample.refused_capture_bytes, 1);
    retained_owner.release()?;
    let replacement = host.acquire(3, 60)?;
    other.release()?;
    replacement.release()?;
    host.acquire(5, 100)?.release()?;
    Ok(())
}

#[test]
fn admission_overflow_never_installs_a_partial_interface_reservation() -> Result<(), Box<dyn Error>>
{
    let host = EthernetCaptureRegistry::new(2, usize::MAX)?;
    let first = host.acquire(1, 1)?;
    assert!(matches!(
        host.acquire(2, usize::MAX),
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert!(host.acquire(0, 1).is_err());
    assert!(host.acquire(2, 0).is_err());
    first.release()?;
    host.acquire(2, usize::MAX)?.release()?;
    Ok(())
}

#[test]
fn concurrent_driver_instances_cannot_acquire_two_owners_for_one_interface(
) -> Result<(), Box<dyn Error>> {
    let host = EthernetCaptureRegistry::new(8, 800)?;
    let started = Arc::new(Barrier::new(8));
    let admitted = Arc::new(Barrier::new(8));
    let mut workers = Vec::new();
    for _ in 0..8 {
        let host = Arc::clone(&host);
        let started = Arc::clone(&started);
        let admitted = Arc::clone(&admitted);
        workers.push(thread::spawn(move || {
            started.wait();
            let lease = host.acquire(9, 100);
            admitted.wait();
            lease.is_ok()
        }));
    }
    let mut successes = 0;
    for worker in workers {
        successes += usize::from(
            worker
                .join()
                .map_err(|_| "interface admission worker panicked")?,
        );
    }
    assert_eq!(successes, 1);
    let sample = host.observation()?;
    assert_eq!(sample.peak_interfaces, 1);
    assert_eq!(sample.refused_occupied_interface, 7);
    assert_eq!((sample.used_interfaces, sample.total_bytes), (0, 0));
    host.acquire(9, 100)?.release()?;
    Ok(())
}
