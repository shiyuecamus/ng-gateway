//! Local status and receiving ownership with an unavailable installed control store.

use super::{tests::closed_control_store, *};
use crate::auth::tests::Fixture;
use ng_gateway_domain::{authentication::Permission, rbac::SYSTEM_ADMIN_ROLE_CODE};
use std::{
    error::Error,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    panic::catch_unwind,
};

/// Readiness, cancellation and permit counters retain their original independent meanings.
#[tokio::test]
async fn status_preserves_ready_cancel_and_exact_counts_through_live_reduction(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let coordinator = ControlCoordinator::new(
        closed_control_store().await?,
        ControlSettings::default(),
        original.clone(),
    )?;
    let receiving = DataLease::from(ByteLease::new(original.clone()));
    let baseline = original.used_bytes();
    let initial = coordinator.status(&receiving)?;
    assert!(!initial.available);
    assert!(initial.fault.is_none());
    assert_eq!(initial.active_operations, 0);
    assert_eq!(
        initial.maximum_active_operations,
        coordinator.settings.max_pending
    );

    coordinator.ready.store(true, Ordering::Release);
    assert!(coordinator.status(&receiving)?.available);
    let pending = coordinator.admit()?;
    let occupied = coordinator.status(&receiving)?;
    assert!(occupied.available);
    assert_eq!(occupied.active_operations, 1);
    assert_eq!(
        occupied.maximum_active_operations,
        initial.maximum_active_operations
    );
    drop(pending);
    assert_eq!(coordinator.status(&receiving)?.active_operations, 0);

    let first = coordinator.admit()?;
    let second = coordinator.admit()?;
    let preflight = coordinator.admit_preflight(&receiving)?;
    let original_quota = coordinator.quota_snapshot();
    let witnessed = QuotaPolicyWitness {
        owner_id: original_quota.owner_id,
        policy_revision: original_quota.policy_revision,
    };
    let initial_limits = ControlAdmissionQuotaLimits::from(&coordinator.settings);
    let reduced = ControlAdmissionQuotaLimits {
        max_pending: 1,
        max_preflight: 1,
        ..initial_limits
    };
    let physical = coordinator.admission.validate(witnessed, reduced)?;
    coordinator
        .admission
        .publish(witnessed, reduced, physical, || Ok(()))?;
    let over = coordinator.quota_snapshot();
    assert!(over.draining);
    assert_eq!(
        (
            over.pending.used.0,
            over.pending.limit.0,
            over.pending.peak.0,
            over.pending.available.0
        ),
        (2, 1, 2, 0)
    );
    assert_eq!(over.bytes.used.0, initial_limits.max_request_bytes * 2);
    assert_eq!(coordinator.status(&receiving)?.active_operations, 2);
    assert_eq!(coordinator.status(&receiving)?.maximum_active_operations, 1);
    assert!(matches!(
        coordinator.admit(),
        Err(NGError::ResourceExhausted(_))
    ));
    let preflight_error_owner = DataLease::from(ByteLease::new(original.clone()));
    assert!(matches!(
        coordinator.admit_preflight(&preflight_error_owner),
        Err(NGError::ResourceExhausted(_))
    ));
    assert_eq!(
        preflight_error_owner.bytes(),
        "Control preflight requests".len()
    );
    drop(preflight_error_owner);
    let rejected = coordinator.quota_snapshot();
    assert_eq!(rejected.refused_execution_count.0, 1);
    assert_eq!(rejected.refused_preflight_count.0, 1);
    assert!(matches!(
        coordinator.admission.validate(witnessed, initial_limits),
        Err(NGError::ConfigurationConflict(_))
    ));
    drop(first);
    assert!(matches!(
        coordinator.admit(),
        Err(NGError::ResourceExhausted(_))
    ));
    drop(second);
    let resumed = coordinator.admit()?;
    assert_eq!(coordinator.quota_snapshot().pending.used.0, 1);
    drop(resumed);
    drop(preflight);
    assert!(!coordinator.quota_snapshot().draining);
    assert_eq!(coordinator.status(&receiving)?.active_operations, 0);
    coordinator.cancel.cancel();
    let cancelled = coordinator.status(&receiving)?;
    assert!(!cancelled.available);
    assert!(cancelled.fault.is_none());
    assert_eq!(cancelled.active_operations, 0);
    assert_eq!(receiving.bytes(), 0);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn registry_expansion_checks_the_original_backing_before_policy_commit(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let coordinator = ControlCoordinator::new(
        closed_control_store().await?,
        ControlSettings::default(),
        original.clone(),
    )?;
    let initial = ControlAdmissionQuotaLimits::from(&coordinator.settings);
    let impossible = ControlAdmissionQuotaLimits {
        max_pending: ControlAdmissionQuotaLimits::MAX,
        ..initial
    };
    assert!(matches!(
        coordinator.validate_quota_growth(impossible),
        Err(NGError::ConfigurationError(_))
    ));
    let available = original.limit() - original.used_bytes();
    let pressure = original
        .reserve(available)
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    let possible = ControlAdmissionQuotaLimits {
        max_pending: initial.max_pending + 1,
        ..initial
    };
    assert!(matches!(
        coordinator.validate_quota_growth(possible),
        Err(NGError::DataAdmission)
    ));
    assert_eq!(
        coordinator.admission.registry_capacity(),
        initial.task_capacity()?
    );
    drop(pressure);
    coordinator.validate_quota_growth(possible)?;
    assert_eq!(
        coordinator.admission.registry_capacity(),
        initial.task_capacity()?
    );
    assert_eq!(coordinator.quota_snapshot().policy_revision.0, 1);
    Ok(())
}

/// Online control quotas also bound the exact authority registry, including old retained leases.
#[tokio::test]
async fn credential_lease_keeps_the_same_execution_across_online_quota_revisions(
) -> Result<(), Box<dyn Error>> {
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = ControlSettings {
        max_pending: 1,
        max_preflight: 2,
        ..ControlSettings::default()
    };
    let initial = ControlAdmissionQuotaLimits::from(&settings);
    let owner = ControlCoordinator::new(
        auth.repository().control_operations(),
        settings,
        auth.original_runtime.clone(),
    )?;
    let permission = Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]);
    let first = auth
        .service
        .control_lease(&principal, permission.clone(), Box::new(owner.admit()?))
        .await?;
    assert_eq!(owner.quota_snapshot().pending.used.0, 1);
    assert!(matches!(owner.admit(), Err(NGError::ResourceExhausted(_))));
    let update = |limits| -> NGResult<u64> {
        let state = owner.quota_snapshot();
        let witness = QuotaPolicyWitness {
            owner_id: state.owner_id,
            policy_revision: state.policy_revision,
        };
        let physical = owner.admission.validate(witness, limits)?;
        owner
            .admission
            .publish(witness, limits, physical, || Ok(()))
    };
    let raised = ControlAdmissionQuotaLimits {
        max_pending: 2,
        max_preflight: 1,
        ..initial
    };
    assert_eq!(update(raised)?, 2);
    let second = auth
        .service
        .control_lease(&principal, permission.clone(), Box::new(owner.admit()?))
        .await?;
    assert_eq!(owner.quota_snapshot().pending.used.0, 2);
    assert_eq!(update(initial)?, 3);
    assert!(owner.quota_snapshot().draining);
    auth.service.dispatch_authorization(&first).await?;
    auth.service.dispatch_authorization(&second).await?;
    drop(first);
    assert!(matches!(owner.admit(), Err(NGError::ResourceExhausted(_))));
    let retained = Arc::clone(&second);
    drop(second);
    assert_eq!(owner.quota_snapshot().pending.used.0, 1);
    drop(retained);
    assert_eq!(owner.quota_snapshot().pending.used.0, 0);
    let next = owner.admit()?;
    drop(next);
    owner.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

/// Fixed source storage and each copied diagnostic retain separate original-domain ownership.
#[tokio::test]
async fn fault_snapshot_keeps_first_scalar_prefix_and_receiving_owner_through_refusal(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let root_only = original.used_bytes();
    let coordinator = ControlCoordinator::new(
        closed_control_store().await?,
        ControlSettings::default(),
        original.clone(),
    )?;
    let source_only = original.used_bytes();
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    assert!(matches!(
        ControlFault::new(&original),
        Err(NGError::DataAdmission)
    ));
    assert_eq!(original.used_bytes(), original.limit());
    drop(pressure);
    let extra_source = ControlFault::new(&original)?;
    assert_eq!(original.used_bytes(), source_only + 4096);
    drop(extra_source);
    assert_eq!(original.used_bytes(), source_only);

    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let with_receipt = original.used_bytes();
    let first = format!("{}ignored tail", "🙂".repeat(1024));
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    assert!(coordinator.fault.snapshot(&receiving)?.is_none());
    // Recording uses its already admitted fixed slot even when no new bytes are available.
    coordinator.fault.record(&first);
    coordinator
        .fault
        .record("a later fault must not replace the first one");
    coordinator.ready.store(true, Ordering::Release);
    assert!(matches!(
        coordinator.status(&receiving),
        Err(NGError::DataAdmission)
    ));
    assert_eq!(receiving.bytes(), 0);
    assert_eq!(original.used_bytes(), original.limit());
    drop(pressure);

    let status = coordinator.status(&receiving)?;
    // A diagnostic alone never changes the original availability expression.
    assert!(status.available);
    let fault = status
        .fault
        .as_ref()
        .ok_or("first fault was not returned")?;
    assert_eq!(fault, &first[..4096]);
    assert_eq!(fault.chars().count(), 1024);
    assert_eq!(fault.capacity(), fault.len());
    let copied_bytes = fault.capacity();
    assert_eq!(receiving.bytes(), copied_bytes);
    let received = BackingOwner::new(status, receiving.clone());
    let last_alias = receiving.clone();
    drop(receiving);
    assert_eq!(original.used_bytes(), with_receipt + copied_bytes);
    drop(received);
    assert_eq!(original.used_bytes(), with_receipt + copied_bytes);
    drop(last_alias);
    assert_eq!(original.used_bytes(), source_only);
    drop(coordinator);
    assert_eq!(original.used_bytes(), root_only);
    Ok(())
}

/// The hosted read observes credentials only after the original fault can be received.
#[tokio::test]
async fn credentials_use_original_credit() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let coordinator = ControlCoordinator::new(
        closed_control_store().await?,
        ControlSettings::default(),
        original.clone(),
    )?;
    coordinator.ready.store(true, Ordering::Release);
    let baseline = original.used_bytes();

    let receiving = DataLease::from(ByteLease::new(original.clone()));
    let ready = coordinator.status_with_credentials(&receiving, || true)?;
    assert!(ready.available && ready.fault.is_none());
    assert_eq!(receiving.bytes(), 0);
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    let mut witnessed = false;
    let refused = coordinator.status_with_credentials(&receiving, || {
        witnessed = true;
        false
    });
    assert!(witnessed && matches!(refused, Err(NGError::DataAdmission)));
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);

    let blocked = coordinator.status_with_credentials(&receiving, || false)?;
    let message =
        "An enabled administrator must finish credential setup before new controls can be admitted";
    assert!(!blocked.available);
    assert_eq!(blocked.fault.as_deref(), Some(message));
    assert_eq!(receiving.bytes(), message.len());
    drop(blocked);
    assert_eq!(original.used_bytes(), baseline + message.len());
    drop(receiving);
    assert_eq!(original.used_bytes(), baseline);

    let receiving = DataLease::from(ByteLease::new(original.clone()));
    let first = "Original control fault";
    coordinator.fault.record(first);
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    witnessed = false;
    let refused = coordinator.status_with_credentials(&receiving, || {
        witnessed = true;
        false
    });
    assert!(!witnessed && matches!(refused, Err(NGError::DataAdmission)));
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);

    let previous = coordinator.status_with_credentials(&receiving, || false)?;
    assert!(!previous.available);
    assert_eq!(previous.fault.as_deref(), Some(first));
    assert_eq!(receiving.bytes(), first.len());
    coordinator.cancel.cancel();
    let cancelled = coordinator.status_with_credentials(&receiving, || true)?;
    assert!(!cancelled.available);
    assert_eq!(cancelled.fault.as_deref(), Some(first));
    drop((previous, cancelled));
    drop(receiving);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// The actual status reader retains admitted diagnostic bytes until the last receipt retires.
#[tokio::test]
async fn bootstrap_status_copy_refuses_recovers_and_retains_the_last_receipt(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let coordinator = ControlCoordinator::new(
        closed_control_store().await?,
        ControlSettings {
            max_pending: 9,
            ..ControlSettings::default()
        },
        original.clone(),
    )?;
    coordinator.ready.store(true, Ordering::Release);
    let _pending = (coordinator.admit()?, coordinator.admit()?);
    let baseline = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let alias = receiving.clone();
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    assert!(matches!(
        coordinator.status_with_credentials(&receiving, || false),
        Err(NGError::DataAdmission)
    ));
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);

    let status = coordinator.status_with_credentials(&receiving, || false)?;
    let text = status
        .fault
        .as_ref()
        .ok_or("bootstrap diagnostic missing")?;
    const BOOTSTRAP: &str =
        "An enabled administrator must finish credential setup before new controls can be admitted";
    assert!(!status.available);
    assert_eq!(text, BOOTSTRAP);
    assert_eq!(text.capacity(), BOOTSTRAP.len());
    assert_eq!(receiving.bytes(), text.capacity());
    assert_eq!(
        (status.active_operations, status.maximum_active_operations),
        (2, 9)
    );
    assert_eq!(
        serde_json::to_value(&status)?,
        serde_json::json!({
            "available": false,
            "fault": BOOTSTRAP,
            "activeOperations": 2,
            "maximumActiveOperations": 9
        })
    );
    drop(status);
    drop(receiving);
    assert!(original.used_bytes() > baseline);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Poison keeps its original diagnostic and readiness semantics without clearing the lock state.
#[tokio::test]
async fn poisoned_fault_snapshot_preserves_fixed_text_and_refuses_without_losing_state(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let coordinator = ControlCoordinator::new(
        closed_control_store().await?,
        ControlSettings::default(),
        original.clone(),
    )?;
    let receiving = DataLease::from(ByteLease::new(original.clone()));
    coordinator.ready.store(true, Ordering::Release);
    coordinator.fault.record("a recorded fault before poison");
    let poisoned = catch_unwind(AssertUnwindSafe(|| {
        let _guard = coordinator
            .fault
            .state
            .lock()
            .expect("pure status fixture starts with an unpoisoned mutex");
        panic!("poison only the pure status fixture mutex");
    }));
    assert!(poisoned.is_err());
    assert!(coordinator.fault.state.is_poisoned());
    let baseline = original.used_bytes();
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    assert!(matches!(
        coordinator.status(&receiving),
        Err(NGError::DataAdmission)
    ));
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);
    assert_eq!(original.used_bytes(), baseline);

    let status = coordinator.status(&receiving)?;
    assert!(status.available);
    assert_eq!(
        status.fault.as_deref(),
        Some("Control fault registry is unavailable")
    );
    assert_eq!(status.active_operations, 0);
    assert_eq!(
        status.maximum_active_operations,
        coordinator.settings.max_pending
    );
    assert!(coordinator.fault.state.is_poisoned());
    assert!(coordinator.ready.load(Ordering::Acquire));
    let retained = receiving.bytes();
    assert_eq!(
        retained,
        status
            .fault
            .as_ref()
            .ok_or("poison diagnostic missing")?
            .capacity()
    );
    drop(status);
    assert_eq!(original.used_bytes(), baseline + retained);
    drop(receiving);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
