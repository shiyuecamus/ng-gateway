//! Local preflight refusal and recovery before reaching the installed control store.
use super::{tests::closed_control_store, *};
use ng_gateway_runtime::allocation::Buffer;
use std::{
    error::Error,
    io::{Error as IoError, ErrorKind as StdErrorKind},
};

#[tokio::test]
async fn history_preflight_preserves_count_before_bytes_and_receives_fixed_errors(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let coordinator = ControlCoordinator::new(
        closed_control_store().await?,
        ControlSettings::default(),
        original.clone(),
    )?;
    let receiving = DataLease::from(ByteLease::new(original.clone()));
    let count_limit = coordinator.settings.max_preflight;
    let count = (0..count_limit)
        .map(|_| coordinator.admit_preflight(&receiving))
        .collect::<NGResult<Vec<_>>>()?;
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or_else(|| IoError::from(StdErrorKind::InvalidInput))?;
    let pressure = Buffer::try_new(&original, available, |_| 0_u8)?;
    assert!(matches!(
        coordinator.admit_preflight(&receiving),
        Err(NGError::DataAdmission)
    ));
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);
    let error = coordinator
        .admit_preflight(&receiving)
        .err()
        .ok_or("full preflight count admitted")?;
    assert!(
        matches!(&error, NGError::ResourceExhausted(message) if message=="Control preflight requests")
    );
    assert!(receiving.bytes() >= "Control preflight requests".len());
    drop(error);
    drop(count);
    let settings = ControlSettings::default();
    let coordinator = ControlCoordinator::new(
        closed_control_store().await?,
        ControlSettings {
            max_preflight_bytes: settings.max_request_bytes as usize,
            ..settings
        },
        original.clone(),
    )?;
    let bytes = coordinator.admit_preflight(&receiving)?;
    let before_count = coordinator.quota_snapshot().preflight.available;
    let error = coordinator
        .admit_preflight(&receiving)
        .err()
        .ok_or("full preflight bytes admitted")?;
    assert!(
        matches!(&error, NGError::ResourceExhausted(message) if message=="Control preflight bytes")
    );
    let refused = coordinator.quota_snapshot();
    assert_eq!(refused.preflight.available, before_count);
    assert_eq!(refused.refused_preflight_bytes.0, 1);
    assert_eq!(refused.preflight_bytes.available.0, 0);
    drop(error);
    drop(bytes);
    let admitted = coordinator.admit_preflight(&receiving)?;
    assert_eq!(
        coordinator.quota_snapshot().preflight.available,
        before_count
    );
    admitted.release();
    let retired = coordinator.quota_snapshot();
    assert_eq!(retired.preflight.available, retired.preflight.limit);
    assert_eq!(
        retired.preflight_bytes.available,
        retired.preflight_bytes.limit
    );
    Ok(())
}
