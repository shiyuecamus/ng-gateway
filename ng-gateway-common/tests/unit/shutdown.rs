use super::*;
use std::{cell::RefCell, error::Error, future::pending, io, time::Duration};

fn failure(result: NGResult<()>) -> Result<ApplicationShutdownFailure, Box<dyn Error>> {
    match result {
        Err(NGError::ApplicationShutdown(failure)) => Ok(failure),
        other => {
            Err(format!("Expected typed application shutdown failure, received {other:?}").into())
        }
    }
}

/// Keep setup on one real original budget rather than an unadmitted default.
fn progress() -> NGResult<ShutdownProgress> {
    ShutdownProgress::new(&{
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65_536).expect("test quota total"))
            .expect("test budget admission")
    })
}

/// Inspect the immutable typed aggregate retained by its physical owner.
fn evidence(failure: &ApplicationShutdownFailure) -> Result<&ShutdownFailure, Box<dyn Error>> {
    failure
        .evidence()
        .ok_or_else(|| "original shutdown evidence was lost".into())
}

#[tokio::test]
async fn journal_closes_only_after_ingress_and_control_shutdown() -> NGResult<()> {
    let order = RefCell::new(Vec::new());
    let mut progress = progress()?;
    progress
        .drain(
            Instant::now() + Duration::from_secs(1),
            async {
                RetirementReport::from({
                    order.borrow_mut().push("web");
                    Ok(())
                })
            },
            async {
                order.borrow_mut().push("gateway");
                Ok(())
            },
            async {
                order.borrow_mut().push("database");
                Ok(())
            },
            async { Ok(()) },
        )
        .await?;
    assert_eq!(*order.borrow(), ["web", "gateway", "database"]);
    Ok(())
}

#[tokio::test]
async fn failed_control_cleanup_keeps_journal_open_and_never_reports_success(
) -> Result<(), Box<dyn Error>> {
    let closed = RefCell::new(false);
    let mut progress = progress()?;
    let first = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(1),
                async { RetirementReport::from(Ok(())) },
                async {
                    Err(NGError::ShutdownError(
                        "native write still owns its transport".into(),
                    ))
                },
                async {
                    *closed.borrow_mut() = true;
                    Ok(())
                },
                async { Ok(()) },
            )
            .await,
    )?;
    let second = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(1),
                async { RetirementReport::from(Ok(())) },
                async { Ok(()) },
                async {
                    *closed.borrow_mut() = true;
                    Ok(())
                },
                async { Ok(()) },
            )
            .await,
    )?;
    assert!(matches!(evidence(&first)?.gateway.as_ref(),
        Some(ShutdownStageFailure::Failed { component: ShutdownComponent::Gateway,
            cause: NGError::ShutdownError(reason) }) if reason.contains("native write")));
    assert!(std::ptr::eq(evidence(&first)?, evidence(&second)?));
    assert!(!*closed.borrow());
    Ok(())
}

#[tokio::test]
async fn cancelled_shutdown_does_not_renew_its_deadline_or_close_the_journal_early(
) -> Result<(), Box<dyn Error>> {
    let closed = RefCell::new(false);
    let mut progress = progress()?;
    assert!(tokio::time::timeout(
        Duration::from_millis(10),
        progress.drain(
            Instant::now() + Duration::from_millis(30),
            async { RetirementReport::from(Ok(())) },
            pending(),
            async {
                *closed.borrow_mut() = true;
                Ok(())
            },
            async { Ok(()) },
        )
    )
    .await
    .is_err());
    let original_deadline = progress.deadline;
    let result = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(100),
                async { RetirementReport::from(Ok(())) },
                pending(),
                async {
                    *closed.borrow_mut() = true;
                    Ok(())
                },
                async { Ok(()) },
            )
            .await,
    )?;
    assert_eq!(progress.deadline, original_deadline);
    assert!(matches!(evidence(&result)?.gateway.as_ref(),
        Some(ShutdownStageFailure::Deadline { component: ShutdownComponent::Gateway, deadline })
            if Some(*deadline) == original_deadline));
    assert!(!*closed.borrow());
    Ok(())
}

#[tokio::test]
async fn failed_ingress_retains_database_even_after_gateway_success() -> Result<(), Box<dyn Error>>
{
    let closed = RefCell::new(false);
    let gateway_stopped = RefCell::new(false);
    let mut progress = progress()?;
    let result = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(1),
                async {
                    RetirementReport::from(Err(NGError::IoError(io::ErrorKind::BrokenPipe.into())))
                },
                async {
                    *gateway_stopped.borrow_mut() = true;
                    Ok(())
                },
                async {
                    *closed.borrow_mut() = true;
                    Ok(())
                },
                async { Ok(()) },
            )
            .await,
    )?;
    assert!(matches!(evidence(&result)?.web.as_ref(),
        Some(ShutdownStageFailure::Failed { component: ShutdownComponent::Web,
            cause: NGError::IoError(cause) }) if cause.kind() == io::ErrorKind::BrokenPipe));
    assert!(evidence(&result)?.gateway.is_none() && evidence(&result)?.database.is_none());
    assert!(*gateway_stopped.borrow());
    assert!(!*closed.borrow());
    Ok(())
}

#[tokio::test]
async fn both_original_causes_and_shared_failure_survive_repeated_drain(
) -> Result<(), Box<dyn Error>> {
    let mut progress = progress()?;
    let first = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(1),
                async {
                    RetirementReport::from(Err(NGError::IoError(
                        io::ErrorKind::PermissionDenied.into(),
                    )))
                },
                async {
                    Err(NGError::InvalidStateError(
                        "control owner still active".into(),
                    ))
                },
                async { Err(NGError::Error("database must not be polled".into())) },
                async { Ok(()) },
            )
            .await,
    )?;
    let again = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(100),
                async { RetirementReport::from(Ok(())) },
                async { Ok(()) },
                async { Ok(()) },
                async { Ok(()) },
            )
            .await,
    )?;
    assert!(std::ptr::eq(evidence(&first)?, evidence(&again)?));
    assert!(
        matches!(evidence(&first)?.web.as_ref(), Some(ShutdownStageFailure::Failed {
        cause: NGError::IoError(cause), .. }) if cause.kind() == io::ErrorKind::PermissionDenied)
    );
    assert!(
        matches!(evidence(&first)?.gateway.as_ref(), Some(ShutdownStageFailure::Failed {
        cause: NGError::InvalidStateError(reason), .. }) if reason == "control owner still active")
    );
    assert!(evidence(&first)?.database.is_none() && progress.database.is_none());
    let stage = first.source().ok_or("missing original stage cause")?;
    assert!(stage.downcast_ref::<ShutdownStageFailure>().is_some());
    assert!(
        matches!(stage.source().and_then(|cause| cause.downcast_ref::<NGError>()),
        Some(NGError::IoError(cause)) if cause.kind() == io::ErrorKind::PermissionDenied)
    );
    Ok(())
}

#[tokio::test]
async fn database_failure_retains_original_error_and_is_not_retried() -> Result<(), Box<dyn Error>>
{
    let closes = RefCell::new(0);
    let mut progress = progress()?;
    let first = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(1),
                async { RetirementReport::from(Ok(())) },
                async { Ok(()) },
                async {
                    *closes.borrow_mut() += 1;
                    Err(NGError::IoError(io::ErrorKind::WouldBlock.into()))
                },
                async { Ok(()) },
            )
            .await,
    )?;
    let second = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(1),
                async { RetirementReport::from(Ok(())) },
                async { Ok(()) },
                async {
                    *closes.borrow_mut() += 1;
                    Ok(())
                },
                async { Ok(()) },
            )
            .await,
    )?;
    assert_eq!(*closes.borrow(), 1);
    assert!(std::ptr::eq(evidence(&first)?, evidence(&second)?));
    assert!(
        matches!(evidence(&first)?.database.as_ref(), Some(ShutdownStageFailure::Failed {
        component: ShutdownComponent::Database, cause: NGError::IoError(cause) })
        if cause.kind() == io::ErrorKind::WouldBlock)
    );
    Ok(())
}

#[tokio::test]
async fn expired_original_deadline_does_not_start_database_close() -> Result<(), Box<dyn Error>> {
    let closed = RefCell::new(false);
    let mut progress = ShutdownProgress {
        deadline: Some(Instant::now() - Duration::from_secs(1)),
        web: Some(Ok(())),
        web_database_users_retired: true,
        gateway: Some(Ok(())),
        ..progress()?
    };
    let result = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(100),
                async { pending::<RetirementReport>().await },
                pending(),
                async {
                    *closed.borrow_mut() = true;
                    Ok(())
                },
                async { Ok(()) },
            )
            .await,
    )?;
    assert!(
        matches!(evidence(&result)?.database.as_ref(), Some(ShutdownStageFailure::Deadline {
        component: ShutdownComponent::Database, deadline }) if Some(*deadline) == progress.deadline)
    );
    assert!(!*closed.borrow());
    Ok(())
}

#[tokio::test]
async fn logging_join_failure_is_retained_after_successful_database_retirement(
) -> Result<(), Box<dyn Error>> {
    let mut progress = progress()?;
    let closed = RefCell::new(false);
    let first = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(1),
                async { RetirementReport::from(Ok(())) },
                async { Ok(()) },
                async {
                    *closed.borrow_mut() = true;
                    Ok(())
                },
                async { Err(NGError::IoError(io::ErrorKind::BrokenPipe.into())) },
            )
            .await,
    )?;
    assert!(*closed.borrow());
    assert!(
        matches!(evidence(&first)?.logging.as_ref(), Some(ShutdownStageFailure::Failed {
        component: ShutdownComponent::Logging, cause: NGError::IoError(error) }) if error.kind() == io::ErrorKind::BrokenPipe)
    );
    let again = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(100),
                async { RetirementReport::from(Ok(())) },
                async { Ok(()) },
                async { Ok(()) },
                async { Ok(()) },
            )
            .await,
    )?;
    assert!(std::ptr::eq(evidence(&first)?, evidence(&again)?));
    Ok(())
}

#[tokio::test]
async fn retired_ingress_keeps_prior_failure_but_releases_database_users(
) -> Result<(), Box<dyn Error>> {
    let mut progress = progress()?;
    let closed = RefCell::new(false);
    let first = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(1),
                async {
                    RetirementReport {
                        result: Err(NGError::IoError(io::ErrorKind::NotFound.into())),
                        database_use: DatabaseUse::Retired,
                    }
                },
                async { Ok(()) },
                async {
                    *closed.borrow_mut() = true;
                    Ok(())
                },
                async { Ok(()) },
            )
            .await,
    )?;
    assert!(*closed.borrow());
    assert!(
        matches!(evidence(&first)?.web.as_ref(), Some(ShutdownStageFailure::Failed { cause: NGError::IoError(error), .. }) if error.kind() == io::ErrorKind::NotFound)
    );
    let again = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(100),
                async { Ok(()).into() },
                async { Ok(()) },
                async { Ok(()) },
                async { Ok(()) },
            )
            .await,
    )?;
    assert!(std::ptr::eq(evidence(&first)?, evidence(&again)?));
    Ok(())
}

/// Completed stage evidence survives an abandoned drain with its original deadline.
#[tokio::test]
async fn cancelled_drain_retains_completed_failure_without_repolling_its_component(
) -> Result<(), Box<dyn Error>> {
    let mut progress = progress()?;
    let web_calls = RefCell::new(0);
    let deadline = Instant::now() + Duration::from_secs(1);
    assert!(tokio::time::timeout(
        Duration::from_millis(5),
        progress.drain(
            deadline,
            async {
                *web_calls.borrow_mut() += 1;
                RetirementReport {
                    result: Err(NGError::IoError(io::ErrorKind::PermissionDenied.into())),
                    database_use: DatabaseUse::Retired,
                }
            },
            pending(),
            async { Ok(()) },
            async { Ok(()) },
        )
    )
    .await
    .is_err());
    assert!(
        matches!(&progress.web, Some(Err(ShutdownStageFailure::Failed { cause: NGError::IoError(error), .. })) if error.kind() == io::ErrorKind::PermissionDenied)
    );
    let result = failure(
        progress
            .drain(
                deadline + Duration::from_secs(100),
                async {
                    *web_calls.borrow_mut() += 1;
                    Ok(()).into()
                },
                async { Ok(()) },
                async { Ok(()) },
                async { Ok(()) },
            )
            .await,
    )?;
    assert_eq!(*web_calls.borrow(), 1);
    assert_eq!(progress.deadline, Some(deadline));
    assert!(
        matches!(evidence(&result)?.web.as_ref(), Some(ShutdownStageFailure::Failed { cause: NGError::IoError(error), .. }) if error.kind() == io::ErrorKind::PermissionDenied)
    );
    Ok(())
}

/// Error publication succeeds at full original quota; the final alias owns credit.
#[tokio::test]
async fn shutdown_failure_publishes_at_full_quota_and_outlives_progress(
) -> Result<(), Box<dyn Error>> {
    let zero = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
            .expect("test budget admission")
    };
    assert!(
        matches!(ShutdownProgress::new(&zero), Err(NGError::IoError(error)) if error.kind() == io::ErrorKind::OutOfMemory)
    );
    assert_eq!(
        zero.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65_536).expect("test quota total"))
            .expect("test budget admission")
    };
    let mut progress = ShutdownProgress::new(&budget)?;
    let charged = budget.used_bytes();
    assert!(charged > ByteBudget::control_bytes().expect("root layout"));
    let held = budget
        .reserve(budget.limit() - charged)
        .ok_or("could not fill original quota")?;
    let first = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(1),
                async {
                    RetirementReport {
                        result: Err(NGError::IoError(io::ErrorKind::PermissionDenied.into())),
                        database_use: DatabaseUse::Retired,
                    }
                },
                async { Ok(()) },
                async { Err(NGError::IoError(io::ErrorKind::WouldBlock.into())) },
                async { Err(NGError::IoError(io::ErrorKind::BrokenPipe.into())) },
            )
            .await,
    )?;
    let again = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(100),
                async { Ok(()).into() },
                async { Ok(()) },
                async { Ok(()) },
                async { Ok(()) },
            )
            .await,
    )?;
    assert!(std::ptr::eq(evidence(&first)?, evidence(&again)?));
    assert!(
        matches!(evidence(&first)?.web.as_ref(), Some(ShutdownStageFailure::Failed { cause: NGError::IoError(error), .. }) if error.kind() == io::ErrorKind::PermissionDenied)
    );
    assert!(
        matches!(evidence(&first)?.database.as_ref(), Some(ShutdownStageFailure::Failed { cause: NGError::IoError(error), .. }) if error.kind() == io::ErrorKind::WouldBlock)
    );
    assert!(
        matches!(evidence(&first)?.logging.as_ref(), Some(ShutdownStageFailure::Failed { cause: NGError::IoError(error), .. }) if error.kind() == io::ErrorKind::BrokenPipe)
    );
    drop(progress);
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(held);
    assert_eq!(budget.used_bytes(), charged);
    drop(first);
    assert_eq!(budget.used_bytes(), charged);
    drop(again);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    drop(ShutdownProgress::new(&budget)?);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
