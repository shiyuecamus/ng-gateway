use super::{LoggingDrain, ShutdownProgress};
use ng_gateway_domain::{
    error::{
        lifecycle::{
            ApplicationShutdownFailure, ShutdownComponent, ShutdownFailure, ShutdownStageFailure,
        },
        NGError, NGResult,
    },
    lifecycle::{DatabaseUse, RetirementReport},
};
use ng_gateway_runtime::admission::ByteBudget;
use std::{
    cell::{Cell, RefCell},
    error::Error,
    future::{pending, poll_fn, ready, Future, Ready},
    io::ErrorKind as StdErrorKind,
    ptr,
    task::Poll,
    time::Duration,
};
use tokio::{
    sync::oneshot,
    task::{self as tokio_task, JoinHandle},
    time::{self, error::Elapsed, Instant},
};

type CompletedLogStage<T> = Ready<NGResult<T>>;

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

/// Supply no native log ingress work for cases exercising only other stages.
fn cleanup_only<Cleanup: Future<Output = NGResult<()>>>(
    cleanup: Cleanup,
) -> LoggingDrain<
    impl FnOnce(),
    Cleanup,
    CompletedLogStage<bool>,
    CompletedLogStage<bool>,
    CompletedLogStage<bool>,
> {
    LoggingDrain {
        file: ready(Ok(false)),
        close_ingress: || {},
        cleanup,
        driver: ready(Ok(false)),
        plugin: ready(Ok(false)),
    }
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
            cleanup_only(async { Ok(()) }),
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
                cleanup_only(async { Ok(()) }),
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
                cleanup_only(async { Ok(()) }),
            )
            .await,
    )?;
    assert!(matches!(evidence(&first)?.gateway.as_ref(),
        Some(ShutdownStageFailure::Failed { component: ShutdownComponent::Gateway,
            cause: NGError::ShutdownError(reason) }) if reason.contains("native write")));
    assert!(ptr::eq(evidence(&first)?, evidence(&second)?));
    assert!(!*closed.borrow());
    Ok(())
}

#[tokio::test]
async fn cancelled_shutdown_does_not_renew_its_deadline_or_close_the_journal_early(
) -> Result<(), Box<dyn Error>> {
    let closed = RefCell::new(false);
    let mut progress = progress()?;
    assert!(time::timeout(
        Duration::from_millis(10),
        progress.drain(
            Instant::now() + Duration::from_millis(30),
            async { RetirementReport::from(Ok(())) },
            pending(),
            async {
                *closed.borrow_mut() = true;
                Ok(())
            },
            cleanup_only(async { Ok(()) }),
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
                cleanup_only(async { Ok(()) }),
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
                    RetirementReport::from(Err(NGError::IoError(StdErrorKind::BrokenPipe.into())))
                },
                async {
                    *gateway_stopped.borrow_mut() = true;
                    Ok(())
                },
                async {
                    *closed.borrow_mut() = true;
                    Ok(())
                },
                cleanup_only(async { Ok(()) }),
            )
            .await,
    )?;
    assert!(matches!(evidence(&result)?.web.as_ref(),
        Some(ShutdownStageFailure::Failed { component: ShutdownComponent::Web,
            cause: NGError::IoError(cause) }) if cause.kind() == StdErrorKind::BrokenPipe));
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
                        StdErrorKind::PermissionDenied.into(),
                    )))
                },
                async {
                    Err(NGError::InvalidStateError(
                        "control owner still active".into(),
                    ))
                },
                async { Err(NGError::Error("database must not be polled".into())) },
                cleanup_only(async { Ok(()) }),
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
                cleanup_only(async { Ok(()) }),
            )
            .await,
    )?;
    assert!(ptr::eq(evidence(&first)?, evidence(&again)?));
    assert!(
        matches!(evidence(&first)?.web.as_ref(), Some(ShutdownStageFailure::Failed {
        cause: NGError::IoError(cause), .. }) if cause.kind() == StdErrorKind::PermissionDenied)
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
        Some(NGError::IoError(cause)) if cause.kind() == StdErrorKind::PermissionDenied)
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
                    Err(NGError::IoError(StdErrorKind::WouldBlock.into()))
                },
                cleanup_only(async { Ok(()) }),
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
                cleanup_only(async { Ok(()) }),
            )
            .await,
    )?;
    assert_eq!(*closes.borrow(), 1);
    assert!(ptr::eq(evidence(&first)?, evidence(&second)?));
    assert!(
        matches!(evidence(&first)?.database.as_ref(), Some(ShutdownStageFailure::Failed {
        component: ShutdownComponent::Database, cause: NGError::IoError(cause) })
        if cause.kind() == StdErrorKind::WouldBlock)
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
                cleanup_only(async { Ok(()) }),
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
                cleanup_only(async { Err(NGError::IoError(StdErrorKind::BrokenPipe.into())) }),
            )
            .await,
    )?;
    assert!(*closed.borrow());
    assert!(
        matches!(evidence(&first)?.logging.as_ref(), Some(ShutdownStageFailure::Failed {
        component: ShutdownComponent::Logging, cause: NGError::IoError(error) }) if error.kind() == StdErrorKind::BrokenPipe)
    );
    let again = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(100),
                async { RetirementReport::from(Ok(())) },
                async { Ok(()) },
                async { Ok(()) },
                cleanup_only(async { Ok(()) }),
            )
            .await,
    )?;
    assert!(ptr::eq(evidence(&first)?, evidence(&again)?));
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
                        result: Err(NGError::IoError(StdErrorKind::NotFound.into())),
                        database_use: DatabaseUse::Retired,
                    }
                },
                async { Ok(()) },
                async {
                    *closed.borrow_mut() = true;
                    Ok(())
                },
                cleanup_only(async { Ok(()) }),
            )
            .await,
    )?;
    assert!(*closed.borrow());
    assert!(
        matches!(evidence(&first)?.web.as_ref(), Some(ShutdownStageFailure::Failed { cause: NGError::IoError(error), .. }) if error.kind() == StdErrorKind::NotFound)
    );
    let again = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(100),
                async { Ok(()).into() },
                async { Ok(()) },
                async { Ok(()) },
                cleanup_only(async { Ok(()) }),
            )
            .await,
    )?;
    assert!(ptr::eq(evidence(&first)?, evidence(&again)?));
    Ok(())
}

/// Completed stage evidence survives an abandoned drain with its original deadline.
#[tokio::test]
async fn cancelled_drain_retains_completed_failure_without_repolling_its_component(
) -> Result<(), Box<dyn Error>> {
    let mut progress = progress()?;
    let web_calls = RefCell::new(0);
    let deadline = Instant::now() + Duration::from_secs(1);
    assert!(time::timeout(
        Duration::from_millis(5),
        progress.drain(
            deadline,
            async {
                *web_calls.borrow_mut() += 1;
                RetirementReport {
                    result: Err(NGError::IoError(StdErrorKind::PermissionDenied.into())),
                    database_use: DatabaseUse::Retired,
                }
            },
            pending(),
            async { Ok(()) },
            cleanup_only(async { Ok(()) }),
        )
    )
    .await
    .is_err());
    assert!(
        matches!(&progress.web, Some(Err(ShutdownStageFailure::Failed { cause: NGError::IoError(error), .. })) if error.kind() == StdErrorKind::PermissionDenied)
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
                cleanup_only(async { Ok(()) }),
            )
            .await,
    )?;
    assert_eq!(*web_calls.borrow(), 1);
    assert_eq!(progress.deadline, Some(deadline));
    assert!(
        matches!(evidence(&result)?.web.as_ref(), Some(ShutdownStageFailure::Failed { cause: NGError::IoError(error), .. }) if error.kind() == StdErrorKind::PermissionDenied)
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
        matches!(ShutdownProgress::new(&zero), Err(NGError::IoError(error)) if error.kind() == StdErrorKind::OutOfMemory)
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
                        result: Err(NGError::IoError(StdErrorKind::PermissionDenied.into())),
                        database_use: DatabaseUse::Retired,
                    }
                },
                async { Ok(()) },
                async { Err(NGError::IoError(StdErrorKind::WouldBlock.into())) },
                LoggingDrain {
                    file: async { Ok(false) },
                    close_ingress: || {},
                    cleanup: async { Err(NGError::IoError(StdErrorKind::BrokenPipe.into())) },
                    driver: async { Err(NGError::IoError(StdErrorKind::ConnectionReset.into())) },
                    plugin: async { Err(NGError::IoError(StdErrorKind::Interrupted.into())) },
                },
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
                cleanup_only(async { Ok(()) }),
            )
            .await,
    )?;
    assert!(ptr::eq(evidence(&first)?, evidence(&again)?));
    assert!(
        matches!(evidence(&first)?.web.as_ref(), Some(ShutdownStageFailure::Failed { cause: NGError::IoError(error), .. }) if error.kind() == StdErrorKind::PermissionDenied)
    );
    assert!(
        matches!(evidence(&first)?.database.as_ref(), Some(ShutdownStageFailure::Failed { cause: NGError::IoError(error), .. }) if error.kind() == StdErrorKind::WouldBlock)
    );
    assert!(
        matches!(evidence(&first)?.logging.as_ref(), Some(ShutdownStageFailure::Failed { cause: NGError::IoError(error), .. }) if error.kind() == StdErrorKind::BrokenPipe)
    );
    assert!(
        matches!(evidence(&first)?.driver_log_ingress.as_ref(), Some(ShutdownStageFailure::Failed { component: ShutdownComponent::DriverLogIngress, cause: NGError::IoError(error) }) if error.kind() == StdErrorKind::ConnectionReset)
    );
    assert!(
        matches!(evidence(&first)?.plugin_log_ingress.as_ref(), Some(ShutdownStageFailure::Failed { component: ShutdownComponent::PluginLogIngress, cause: NGError::IoError(error) }) if error.kind() == StdErrorKind::Interrupted)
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

/// Wait for a real cancelled task to become terminal without consuming its join result.
async fn cancelled_worker() -> Result<JoinHandle<()>, Elapsed> {
    let task = tokio::spawn(pending::<()>());
    task.abort();
    time::timeout(Duration::from_secs(1), async {
        while !task.is_finished() {
            tokio_task::yield_now().await;
        }
    })
    .await?;
    Ok(task)
}

#[tokio::test]
async fn cancelled_wait_keeps_joins() -> Result<(), Box<dyn Error>> {
    let mut progress = progress()?;
    let mut driver = cancelled_worker().await?;
    let (release, gate) = oneshot::channel();
    let mut plugin = tokio::spawn(async move {
        let _ = gate.await;
    });
    let closes = Cell::new(0);
    let database_calls = Cell::new(0);
    let cleanup_calls = Cell::new(0);
    let driver_calls = Cell::new(0);
    let deadline = Instant::now() + Duration::from_secs(60);
    {
        let drain = progress.drain(
            deadline,
            async { Ok(()).into() },
            async { Ok(()) },
            async {
                database_calls.set(database_calls.get() + 1);
                Ok(())
            },
            LoggingDrain {
                file: async { Ok(false) },
                close_ingress: || {
                    assert_eq!(database_calls.get(), 1);
                    closes.set(closes.get() + 1);
                },
                cleanup: async {
                    assert_eq!(closes.get(), 1);
                    cleanup_calls.set(cleanup_calls.get() + 1);
                    Ok(())
                },
                driver: async {
                    assert_eq!(closes.get(), 1);
                    driver_calls.set(driver_calls.get() + 1);
                    (&mut driver)
                        .await
                        .map(|()| true)
                        .map_err(NGError::JoinError)
                },
                plugin: async {
                    assert_eq!(closes.get(), 1);
                    (&mut plugin)
                        .await
                        .map(|()| true)
                        .map_err(NGError::JoinError)
                },
            },
        );
        tokio::pin!(drain);
        poll_fn(|cx| {
            assert!(drain.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }
    assert!(matches!(
        &progress.driver_log_ingress,
        Some(Err(ShutdownStageFailure::Failed {
            component: ShutdownComponent::DriverLogIngress,
            cause: NGError::JoinError(cause),
        })) if cause.is_cancelled()
    ));
    assert!(progress.plugin_log_ingress.is_none());
    assert!(!plugin.is_finished());
    release
        .send(())
        .map_err(|_| "plugin task lost its retirement gate")?;

    let result = failure(
        progress
            .drain(
                Instant::now() - Duration::from_secs(1),
                async { Ok(()).into() },
                async { Ok(()) },
                async {
                    database_calls.set(database_calls.get() + 1);
                    Ok(())
                },
                LoggingDrain {
                    file: async { Ok(false) },
                    close_ingress: || closes.set(closes.get() + 1),
                    cleanup: async {
                        cleanup_calls.set(cleanup_calls.get() + 1);
                        Ok(())
                    },
                    driver: async {
                        driver_calls.set(driver_calls.get() + 1);
                        (&mut driver)
                            .await
                            .map(|()| true)
                            .map_err(NGError::JoinError)
                    },
                    plugin: async {
                        (&mut plugin)
                            .await
                            .map(|()| true)
                            .map_err(NGError::JoinError)
                    },
                },
            )
            .await,
    )?;
    assert_eq!(progress.deadline, Some(deadline));
    assert_eq!(closes.get(), 1);
    assert_eq!(database_calls.get(), 1);
    assert_eq!(cleanup_calls.get(), 1);
    assert_eq!(driver_calls.get(), 1);
    assert!(plugin.is_finished());
    let evidence = evidence(&result)?;
    assert!(evidence.logging.is_none());
    assert!(evidence.plugin_log_ingress.is_none());
    assert!(matches!(
        evidence.driver_log_ingress.as_ref(),
        Some(ShutdownStageFailure::Failed {
            component: ShutdownComponent::DriverLogIngress,
            cause: NGError::JoinError(cause),
        }) if cause.is_cancelled()
    ));
    Ok(())
}

#[tokio::test]
async fn timeout_keeps_sibling_error() -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() - Duration::from_secs(1);
    let mut progress = ShutdownProgress {
        deadline: Some(deadline),
        web: Some(Ok(())),
        web_database_users_retired: true,
        gateway: Some(Ok(())),
        database: Some(Ok(())),
        logging: Some(Ok(())),
        ..progress()?
    };
    let mut driver = cancelled_worker().await?;
    let (release, gate) = oneshot::channel();
    let mut plugin = tokio::spawn(async move {
        let _ = gate.await;
    });
    let closes = Cell::new(0);
    let result = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(100),
                pending(),
                pending(),
                pending(),
                LoggingDrain {
                    file: async { Ok(false) },
                    close_ingress: || closes.set(closes.get() + 1),
                    cleanup: pending(),
                    driver: async {
                        (&mut driver)
                            .await
                            .map(|()| true)
                            .map_err(NGError::JoinError)
                    },
                    plugin: async {
                        (&mut plugin)
                            .await
                            .map(|()| true)
                            .map_err(NGError::JoinError)
                    },
                },
            )
            .await,
    )?;
    let recorded = evidence(&result)?;
    assert_eq!(progress.deadline, Some(deadline));
    assert_eq!(closes.get(), 1);
    assert!(matches!(
        recorded.driver_log_ingress.as_ref(),
        Some(ShutdownStageFailure::Failed {
            component: ShutdownComponent::DriverLogIngress,
            cause: NGError::JoinError(cause),
        }) if cause.is_cancelled()
    ));
    assert!(matches!(
        recorded.plugin_log_ingress.as_ref(),
        Some(ShutdownStageFailure::Deadline {
            component: ShutdownComponent::PluginLogIngress,
            deadline: original,
        }) if *original == deadline
    ));
    assert!(!plugin.is_finished());
    release
        .send(())
        .map_err(|_| "plugin task lost its retained handle")?;
    plugin.await?;
    let repeated = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(100),
                pending(),
                pending(),
                pending(),
                LoggingDrain {
                    file: async { Ok(false) },
                    close_ingress: || closes.set(closes.get() + 1),
                    cleanup: pending(),
                    driver: pending(),
                    plugin: pending(),
                },
            )
            .await,
    )?;
    assert_eq!(closes.get(), 1);
    assert!(ptr::eq(recorded, evidence(&repeated)?));
    let display = repeated.to_string();
    assert!(display.contains("driver log ingress shutdown failed"));
    assert!(display.contains("plugin log ingress shutdown deadline exceeded"));
    let source = repeated.source().ok_or("missing first role cause")?;
    assert!(matches!(
        source.downcast_ref::<ShutdownStageFailure>(),
        Some(ShutdownStageFailure::Failed {
            component: ShutdownComponent::DriverLogIngress,
            ..
        })
    ));
    Ok(())
}

#[tokio::test]
async fn cold_roles_after_deadline() -> NGResult<()> {
    let deadline = Instant::now() - Duration::from_secs(1);
    let mut progress = ShutdownProgress {
        deadline: Some(deadline),
        web: Some(Ok(())),
        web_database_users_retired: true,
        gateway: Some(Ok(())),
        database: Some(Ok(())),
        logging: Some(Ok(())),
        ..progress()?
    };
    progress
        .drain(
            Instant::now() + Duration::from_secs(60),
            pending(),
            pending(),
            pending(),
            cleanup_only(pending()),
        )
        .await?;
    assert_eq!(progress.deadline, Some(deadline));
    assert!(progress.log_ingress_closed);
    Ok(())
}

#[tokio::test]
async fn late_file_writer_retirement_keeps_the_original_deadline() -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() - Duration::from_secs(1);
    let closed = Cell::new(false);
    let mut progress = ShutdownProgress {
        deadline: Some(deadline),
        web: Some(Ok(())),
        web_database_users_retired: true,
        gateway: Some(Ok(())),
        database: Some(Ok(())),
        logging: Some(Ok(())),
        ..progress()?
    };
    let result = failure(
        progress
            .drain(
                Instant::now() + Duration::from_secs(60),
                pending(),
                pending(),
                pending(),
                LoggingDrain {
                    file: async {
                        closed.set(true);
                        Ok(true)
                    },
                    close_ingress: || {},
                    cleanup: pending(),
                    driver: ready(Ok(false)),
                    plugin: ready(Ok(false)),
                },
            )
            .await,
    )?;
    assert!(closed.get());
    assert!(matches!(
        evidence(&result)?.file_writer,
        Some(ShutdownStageFailure::Deadline {
            component: ShutdownComponent::LogFileWriter,
            deadline: retained,
        }) if retained == deadline
    ));
    Ok(())
}
