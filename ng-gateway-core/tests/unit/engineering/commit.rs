use super::{
    transaction::{receipt, Event, Transaction},
    EngineeringService, Job, SourceCommit, SourceOwner,
};
use crate::{auth::tests::Fixture, engineering::input::Source};
use bytes::Bytes;
use ng_gateway_domain::{
    authentication::{AuthenticationAuthority, Permission},
    error::{NGError, NGResult},
    ports::{engineering::Engineering, engineering_publication::CaptureBinding},
    rbac,
    settings::EngineeringSettings,
};
use ng_proto_iec61850::scl::Limits;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use std::{
    error::Error,
    fs,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{runtime::Handle, time::Instant};
use tokio_util::sync::CancellationToken;

struct CommitBinding {
    revoked: AtomicBool,
}

impl CaptureBinding for CommitBinding {
    fn check_runtime(&self) -> NGResult<()> {
        if self.revoked.load(Ordering::Acquire) {
            return Err(NGError::ConfigurationConflict(
                "fixture replaced captured runtime".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Logout,
    BeforeTransaction,
    AfterInsert,
    AfterReceipt,
    None,
}

#[tokio::test]
async fn source_commit_rechecks_persistent_session_and_rolls_back_runtime_change_after_insert(
) -> Result<(), Box<dyn Error>> {
    for (change, expected) in [
        (Change::BeforeTransaction, &[][..]),
        (Change::Logout, &[Event::Rollback]),
        (Change::AfterInsert, &[Event::Insert, Event::Rollback]),
        (
            Change::AfterReceipt,
            &[Event::Insert, Event::Receipt, Event::Rollback],
        ),
        (
            Change::None,
            &[Event::Insert, Event::Receipt, Event::Commit],
        ),
    ] {
        let auth = Fixture::new().await?;
        let principal = auth.ready().await?;
        let directory = tempfile::tempdir()?;
        let sources = directory.path().join("sources");
        let service = EngineeringService::new(
            EngineeringSettings {
                asset_dir: sources.clone(),
                ..EngineeringSettings::default()
            },
            auth.asset_reader(),
            auth.capture_store(),
            Handle::current(),
            Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
            auth.original_runtime.clone(),
        )
        .await?;
        let decision = auth
            .service
            .authorize(
                principal.user_id,
                principal.credential_generation,
                &Permission::AnyRole(vec![rbac::SYSTEM_ADMIN_ROLE_CODE.into()]),
            )
            .await?;
        if change == Change::Logout {
            auth.service.logout(&principal).await?;
        }
        let prior = receipt(&auth.db).await?;
        let binding = Arc::new(CommitBinding {
            revoked: AtomicBool::new(false),
        });
        let runtime = Arc::clone(&binding);
        let trace = Transaction::observe(&auth.writer, move |event| {
            if matches!(
                (change, event),
                (Change::AfterInsert, Event::Insert) | (Change::AfterReceipt, Event::Receipt)
            ) {
                runtime.revoked.store(true, Ordering::Release);
            }
            true
        })
        .await?;
        // Repeating a preflight must not advance the revocation point.
        binding.check_runtime()?;
        let bytes = include_bytes!(
            "../../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd"
        );
        let source = Source::parse_scl(Bytes::from_static(bytes), Limits::default())?;
        let digest = source.digest;
        binding.check_runtime()?;
        if change == Change::BeforeTransaction {
            binding.revoked.store(true, Ordering::Release);
        }
        let deadline = Instant::now() + Duration::from_millis(service.settings.request_timeout_ms);
        let result = service
            .persist(
                &mut Job::admit(&service.jobs, None)?,
                SourceOwner {
                    source,
                    _model: None,
                    _source_admission: None,
                },
                &CancellationToken::new(),
                deadline,
                SourceCommit {
                    principal: &principal,
                    policy_revision: decision.policy_revision,
                    binding: Some(binding),
                },
            )
            .await;
        let actual = trace.finish().await?;
        assert_eq!(
            actual, expected,
            "wrong transaction phase for {change:?}: {result:?}"
        );
        let file = sources.join(format!("{digest}.source"));
        let current = receipt(&auth.db).await?;
        let stored = auth.asset_reader().get(digest).await?;
        let usage = auth.asset_reader().usage().await?;
        if change == Change::None {
            assert_eq!(result?.digest, digest);
            assert_ne!(current, prior);
            assert_eq!(stored.ok_or("unreadable committed row")?.digest, digest);
            assert_eq!(usage, (1, bytes.len() as u64));
            assert_eq!(fs::read(file)?, bytes);
            assert_eq!(service.original(digest).await?.bytes.as_ref(), bytes);
            assert_eq!(service.preview(digest, 0, 1).await?.page.total_servers, 1);
        } else {
            assert!(
                match change {
                    Change::Logout => matches!(&result, Err(NGError::Authentication(_))),
                    _ => matches!(&result, Err(NGError::ConfigurationConflict(_))),
                },
                "unexpected result for {change:?}: {result:?}"
            );
            assert_eq!(current, prior);
            assert!(stored.is_none());
            assert_eq!(usage, (0, 0));
            assert!(!file.try_exists()?);
        }
        assert_eq!(
            service
                .cache
                .lock()
                .map_err(|_| "cache")?
                .entries
                .contains_key(&digest),
            change == Change::None
        );
        service.shutdown().await?;
        auth.service.stop().await?;
        auth.close_database().await?;
    }
    Ok(())
}

/// Both opaque imports and duplicate originals require a live durable session at commit.
#[tokio::test]
async fn imports_and_duplicate_originals_reject_logout_and_stale_policy_at_source_commit(
) -> Result<(), Box<dyn Error>> {
    for document in [false, true] {
        for duplicate in [false, true] {
            for logout in [false, true] {
                let auth = Fixture::new().await?;
                let principal = auth.ready().await?;
                let directory = tempfile::tempdir()?;
                let settings = EngineeringSettings {
                    asset_dir: directory.path().join("sources"),
                    ..EngineeringSettings::default()
                };
                let service = EngineeringService::new(
                    settings,
                    auth.asset_reader(),
                    auth.capture_store(),
                    Handle::current(),
                    Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
                    auth.original_runtime.clone(),
                )
                .await?;
                let source = if document {
                    Source::document(
                        Bytes::from_static(b"opaque laboratory material"),
                        Limits::default(),
                    )?
                } else {
                    Source::parse_scl(Bytes::from_static(include_bytes!("../../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd")), Limits::default())?
                };
                let digest = source.digest;
                let decision = service.authorize_import(&principal).await?;
                if duplicate {
                    service.persist(&mut Job::admit(&service.jobs, None)?, SourceOwner { source: if document { Source::document(Bytes::from_static(b"opaque laboratory material"), Limits::default())? } else { Source::parse_scl(Bytes::from_static(include_bytes!("../../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd")), Limits::default())? }, _model: None, _source_admission: None }, &CancellationToken::new(), Instant::now()+Duration::from_secs(3), SourceCommit { binding: None, principal: &principal, policy_revision: decision.policy_revision }).await?;
                }
                if logout {
                    auth.service.logout(&principal).await?;
                } else {
                    auth.db
                        .execute_raw(Statement::from_string(
                            DatabaseBackend::Sqlite,
                            "UPDATE auth_policy_state SET revision=revision+1 WHERE id=1",
                        ))
                        .await?;
                }
                let result = service
                    .persist(
                        &mut Job::admit(&service.jobs, None)?,
                        SourceOwner {
                            source,
                            _model: None,
                            _source_admission: None,
                        },
                        &CancellationToken::new(),
                        Instant::now() + Duration::from_secs(3),
                        SourceCommit {
                            binding: None,
                            principal: &principal,
                            policy_revision: decision.policy_revision,
                        },
                    )
                    .await;
                assert!(
                    matches!(result, Err(NGError::Authentication(_))),
                    "document={document}, duplicate={duplicate}, logout={logout}"
                );
                assert_eq!(auth.asset_reader().usage().await?.0, u64::from(duplicate));
                assert_eq!(
                    directory
                        .path()
                        .join("sources")
                        .join(format!("{digest}.source"))
                        .exists(),
                    duplicate
                );
                service.shutdown().await?;
                auth.service.stop().await?;
            }
        }
    }
    Ok(())
}
