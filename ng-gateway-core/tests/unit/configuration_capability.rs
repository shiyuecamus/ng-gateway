//! Actual persistent authentication and installed runtime exercise observation fences.
use super::*;
use crate::{capability::CapabilityOwner, lifecycle::StartPolicy};
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority, IdentityMutation},
    domain::{
        app::AppActivation, capability::CapabilityTarget, configuration::ConfigurationRevision,
    },
    ports::capability::{Capabilities, Observation},
    settings::CapabilitySettings,
};
use ng_gateway_models::artifact_platform::BinaryOsType;
use ng_gateway_runtime::admission::blocking::BlockingWork;
use ng_gateway_sdk::capability::Definition;

pub(super) const ID: &str = "ng:southward:fixture:observe";
pub(super) const DEFINITIONS: &[Definition] = &[Definition {
    id: ID,
    permission_scope: "engineering:read",
    resource_permission: None,
    platforms: &[
        BinaryOsType::Linux,
        BinaryOsType::Mac,
        BinaryOsType::Windows,
    ],
    request_schema: "{\"type\":\"null\"}",
    response_schema: "{\"type\":\"object\"}",
    max_request_bytes: 32,
    max_response_bytes: 64,
    timeout_ms: 1000,
    requires_ready: true,
}];
struct Harness {
    topology: Fixture,
    authentication: crate::auth::tests::Fixture,
    principal: AuthenticatedPrincipal,
    owner: Arc<CapabilityOwner>,
    northward: Arc<crate::northward::manager::NGNorthwardManager>,
    plugins: crate::northward::loader::NorthwardRegistry,
}

/// The original Core owner and actual SDK driver callback run without touching their locks first.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn actual_owner_first_admission_and_sdk_response_cold64_trace(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let budget = fixture.owner.observed_allocation_budget().clone();
    let fail = std::env::var("NG_COLD64_NULL_ORDINAL")
        .ok()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(0);
    let window = crate::capability::cold_allocation_tests::begin_host(&budget, fail);
    let invocation =
        crate::capability::cold_allocation_tests::in_phase("Host.admission", fixture.invocation())
            .await;
    let admission = crate::capability::cold_allocation_tests::end_host(window, "admission");
    let invocation = invocation?;
    let window = crate::capability::cold_allocation_tests::begin_host(&budget, fail);
    let response = crate::capability::cold_allocation_tests::in_phase(
        "Host.execution",
        invocation.execute(bytes::Bytes::from_static(b"null")),
    )
    .await;
    let execution = crate::capability::cold_allocation_tests::end_host(window, "execution");
    let response = response?;
    eprintln!("ACTUAL_HOST_FIRST_CAPABILITY_COLD64 admission={admission} execution={execution}");
    drop(response);
    fixture.close().await?;
    Ok(())
}

/// Read the actual policy revision and report ORM allocation observations separately.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn actual_policy_query_returns_revision_and_reports_allocation_phases(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let budget = fixture.owner.observed_allocation_budget().clone();
    let statement = sea_orm::Statement::from_string(
        sea_orm::DatabaseBackend::Sqlite,
        "SELECT revision FROM auth_policy_state WHERE id=1",
    );
    let window = crate::capability::cold_allocation_tests::begin_query_factory(&budget);
    let query = {
        let _phase = crate::capability::cold_allocation_tests::phase("DB.query-one.factory");
        sea_orm::ConnectionTrait::query_one_raw(&fixture.authentication.db, statement)
    };
    let layout = std::alloc::Layout::for_value(&query);
    let allocations = crate::capability::cold_allocation_tests::end_query_factory(window, layout);
    let window = crate::capability::cold_allocation_tests::begin_host(&budget, 0);
    let row = crate::capability::cold_allocation_tests::in_phase("DB.query-one.poll", query).await;
    let polled = crate::capability::cold_allocation_tests::end_host(window, "query-poll");
    let row = row?.ok_or("actual policy revision row absent")?;
    let revision: i64 = row.try_get("", "revision")?;
    assert!(revision >= 0);
    fixture.close().await?;
    eprintln!(
        "ACTUAL_POLICY_QUERY_FACTORY_ALLOCATIONS={allocations} POLL_COLD64={polled} diagnostic_only=true"
    );
    Ok(())
}

/// Check the revision through both SQLite executors and return the connection to the pool.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn actual_policy_sqlite_pool_keeps_revision_through_executor_and_connection_return(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let budget = fixture.owner.observed_allocation_budget().clone();
    let pool = fixture.authentication.db.get_sqlite_connection_pool();
    let window = crate::capability::cold_allocation_tests::begin_host(&budget, 0);
    let acquiring = {
        let _phase = crate::capability::cold_allocation_tests::phase("SQLx.acquire.factory");
        pool.acquire()
    };
    let acquire_factory =
        crate::capability::cold_allocation_tests::end_host(window, "acquire-factory");
    let window = crate::capability::cold_allocation_tests::begin_host(&budget, 0);
    let connection =
        crate::capability::cold_allocation_tests::in_phase("SQLx.acquire.poll", acquiring).await;
    let acquire_poll = crate::capability::cold_allocation_tests::end_host(window, "acquire-poll");
    let mut connection = connection?;

    // Empty native arguments have the same prepared-statement semantics as the
    // actual policy query after SeaORM's argument adapter has converted them.
    let query = sea_orm::sqlx::query_with(
        sea_orm::sqlx::AssertSqlSafe(
            "SELECT revision FROM auth_policy_state WHERE id=1".to_owned(),
        ),
        sea_orm::sqlx::sqlite::SqliteArguments::default(),
    );
    let window = crate::capability::cold_allocation_tests::begin_query_factory(&budget);
    let fetch = {
        let _phase = crate::capability::cold_allocation_tests::phase("SQLx.fetch-one.factory");
        sea_orm::sqlx::Executor::fetch_one(&mut *connection, query)
    };
    let layout = std::alloc::Layout::for_value(&fetch);
    let fetch_match = crate::capability::cold_allocation_tests::end_query_factory(window, layout);
    let window = crate::capability::cold_allocation_tests::begin_host(&budget, 0);
    let row =
        crate::capability::cold_allocation_tests::in_phase("SQLx.fetch-one.poll", fetch).await;
    let fetch_poll = crate::capability::cold_allocation_tests::end_host(window, "fetch-one-poll");
    let row = row?;
    let first_revision: i64 = sea_orm::sqlx::Row::try_get(&row, "revision")?;
    assert!(first_revision >= 0);
    drop(row);

    let query = sea_orm::sqlx::query_with(
        sea_orm::sqlx::AssertSqlSafe(
            "SELECT revision FROM auth_policy_state WHERE id=1".to_owned(),
        ),
        sea_orm::sqlx::sqlite::SqliteArguments::default(),
    );
    let window = crate::capability::cold_allocation_tests::begin_query_factory(&budget);
    let fetch = {
        let _phase = crate::capability::cold_allocation_tests::phase("SQLx.fetch-optional.factory");
        sea_orm::sqlx::Executor::fetch_optional(&mut *connection, query)
    };
    let layout = std::alloc::Layout::for_value(&fetch);
    let optional_match =
        crate::capability::cold_allocation_tests::end_query_factory(window, layout);
    let window = crate::capability::cold_allocation_tests::begin_host(&budget, 0);
    let row =
        crate::capability::cold_allocation_tests::in_phase("SQLx.fetch-optional.poll", fetch).await;
    let optional_poll =
        crate::capability::cold_allocation_tests::end_host(window, "fetch-optional-poll");
    let row = row?.ok_or("actual SQLite policy revision row absent")?;
    let optional_revision: i64 = sea_orm::sqlx::Row::try_get(&row, "revision")?;
    assert_eq!(optional_revision, first_revision);
    drop(row);

    let window = crate::capability::cold_allocation_tests::begin_host(&budget, 0);
    let returning = {
        let _phase = crate::capability::cold_allocation_tests::phase("SQLx.return.factory");
        connection.return_to_pool()
    };
    let return_factory =
        crate::capability::cold_allocation_tests::end_host(window, "return-factory");
    let window = crate::capability::cold_allocation_tests::begin_host(&budget, 0);
    crate::capability::cold_allocation_tests::in_phase("SQLx.return.poll", returning).await;
    let return_poll = crate::capability::cold_allocation_tests::end_host(window, "return-poll");
    drop(connection);
    let connection = pool.acquire().await?;
    let window = crate::capability::cold_allocation_tests::begin_host(&budget, 0);
    {
        let _phase = crate::capability::cold_allocation_tests::phase("SQLx.connection.drop");
        drop(connection);
    }
    let connection_drop =
        crate::capability::cold_allocation_tests::end_host(window, "connection-drop");

    fixture.close().await?;
    eprintln!("ACTUAL_SQLITE_PUBLIC_PHASES acquire_factory64={acquire_factory} acquire_poll64={acquire_poll} fetch_one_factory={fetch_match} fetch_one_poll64={fetch_poll} fetch_optional_factory={optional_match} fetch_optional_poll64={optional_poll} return_factory64={return_factory} return_poll64={return_poll} connection_drop64={connection_drop} diagnostic_only=true");
    Ok(())
}

/// Native publication eligibility follows the actual callback after its supervisor is cancelled.
#[test]
fn native_stage_survives_supervisor_teardown() -> Result<(), Box<dyn std::error::Error>> {
    let host = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let native = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let fixture = host.block_on(Harness::on(native.handle().clone()))?;
    let publication = host.block_on(fixture.owner.admit_certificate_preview(Observation {
        principal: fixture.principal.clone(),
        received_at: Instant::now(),
    }))?;
    let budget = publication.host_budget().clone();
    let (entered, entering) = tokio::sync::oneshot::channel();
    let (release, releasing) = std::sync::mpsc::sync_channel(0);
    let (work, result) = BlockingWork::new(&budget, move || {
        move || {
            entered
                .send(())
                .map_err(|_| std::io::ErrorKind::ConnectionAborted)?;
            releasing
                .recv()
                .map_err(|_| std::io::ErrorKind::ConnectionAborted)?;
            Ok(())
        }
    })?;
    host.block_on(Arc::clone(&publication).spawn_blocking(work)?)?;
    native.block_on(async { tokio::time::timeout(Duration::from_secs(2), entering).await })??;
    native.shutdown_background();

    let (overlap, overlap_result) = BlockingWork::new(&budget, || || Ok(()))?;
    let registration = Arc::clone(&publication).spawn_blocking(overlap);
    let refused_while_running = matches!(&registration, Err(NGError::ResourceExhausted(_)));
    drop(registration);
    drop(overlap_result);
    let completion_failed = host
        .block_on(async { tokio::time::timeout(Duration::from_secs(2), result).await })?
        .is_err();
    release.send(())?;

    host.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let (next, result) = BlockingWork::new(&budget, || || Ok(()))?;
                match Arc::clone(&publication).spawn_blocking(next) {
                    Ok(registration) => {
                        drop(registration);
                        drop(result);
                        return Ok::<(), NGError>(());
                    }
                    Err(NGError::ResourceExhausted(_)) => {
                        drop(result);
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await??;
        Ok::<(), Box<dyn std::error::Error>>(())
    })?;
    drop(publication);
    let shutdown_failed = host.block_on(fixture.owner.shutdown()).is_err();
    host.block_on(async {
        fixture.topology.coordinator.shutdown().await?;
        fixture.topology.coordinator.collector.stop().await?;
        fixture
            .topology
            .coordinator
            .runtime
            .shutdown(tokio::time::Instant::now() + std::time::Duration::from_secs(10))
            .await?;
        fixture.authentication.service.stop().await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    })?;
    assert!(
        refused_while_running,
        "async teardown made an executing publication eligible again"
    );
    assert!(
        completion_failed,
        "a cancelled supervisor cannot publish native success"
    );
    assert!(
        shutdown_failed,
        "shutdown must preserve the cancelled supervisor failure"
    );
    Ok(())
}

/// A departed native waiter cannot detach accepted work from actual host shutdown.
#[tokio::test]
async fn native_work_keeps_original_admission_and_host_shutdown_joins_after_waiter_leaves(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let publication = fixture
        .owner
        .admit_certificate_preview(Observation {
            principal: fixture.principal.clone(),
            received_at: Instant::now(),
        })
        .await?;
    let budget = publication.host_budget().clone();
    let (started, starting) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::sync_channel(0);
    let (work, result) = BlockingWork::new(&budget, move || {
        move || {
            started
                .send(())
                .map_err(|_| std::io::ErrorKind::ConnectionAborted)?;
            released
                .recv()
                .map_err(|_| std::io::ErrorKind::ConnectionAborted)?;
            Ok(())
        }
    })?;
    Arc::clone(&publication).spawn_blocking(work)?.await?;
    tokio::time::timeout(Duration::from_secs(1), starting).await??;
    let (overlap, rejected) = BlockingWork::new(&budget, || || Ok(()))?;
    assert!(matches!(
        Arc::clone(&publication).spawn_blocking(overlap),
        Err(NGError::ResourceExhausted(_))
    ));
    assert!(rejected.await.is_err());
    publication.context().cancellation().cancel();
    drop(result);
    drop(publication);
    assert!(
        budget.used_bytes()
            > ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    assert!(matches!(
        fixture.invocation().await,
        Err(NGError::ResourceExhausted(_))
    ));
    let mut stopped = Box::pin(fixture.owner.shutdown());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), stopped.as_mut())
            .await
            .is_err()
    );
    assert!(
        budget.used_bytes()
            > ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    release.send(())?;
    tokio::time::timeout(Duration::from_secs(1), stopped.as_mut()).await??;
    drop(stopped);
    fixture.close().await?;
    assert_eq!(
        budget.used_bytes(),
        fixture.owner.observed_authority_bytes()
            + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(fixture);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Completed native task output is reaped before count admission, without a second quota pool.
#[tokio::test]
async fn completed_native_work_is_reaped_before_the_next_original_count_admission(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let (_, registry_baseline) = fixture.owner.admission_state();
    let publication = fixture
        .owner
        .admit_certificate_preview(Observation {
            principal: fixture.principal.clone(),
            received_at: Instant::now(),
        })
        .await?;
    let budget = publication.host_budget().clone();
    let (work, result) = BlockingWork::new(&budget, || || Ok(41_u64))?;
    Arc::clone(&publication).spawn_blocking(work)?.await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), result).await??,
        41
    );
    // Each observed result must make the same original native execution stage eligible again.
    for value in 0..64_u64 {
        let (work, result) = BlockingWork::new(&budget, move || move || Ok(value))?;
        Arc::clone(&publication).spawn_blocking(work)?.await?;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), result).await??,
            value
        );
    }
    drop(publication);
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            match fixture.invocation().await {
                Ok(invocation) => {
                    drop(invocation);
                    break Ok::<(), NGError>(());
                }
                Err(NGError::ResourceExhausted(_)) => tokio::task::yield_now().await,
                Err(error) => break Err(error),
            }
        }
    })
    .await??;
    assert_eq!(budget.used_bytes(), registry_baseline);
    fixture.close().await?;
    assert_eq!(
        budget.used_bytes(),
        fixture.owner.observed_authority_bytes()
            + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(fixture);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Foreign domains and dropped registration futures cannot consume or strand native eligibility.
#[tokio::test]
async fn native_registration_refuses_foreign_credit_and_recovers_after_unpolled_submission(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let publication = fixture
        .owner
        .admit_certificate_preview(Observation {
            principal: fixture.principal.clone(),
            received_at: Instant::now(),
        })
        .await?;
    let budget = publication.host_budget().clone();
    let foreign = ng_gateway_runtime::admission::ByteBudget::try_new(budget.limit())
        .expect("test budget admission");
    let (work, refused) = BlockingWork::new(&foreign, || || Ok(()))?;
    assert!(matches!(
        Arc::clone(&publication).spawn_blocking(work),
        Err(NGError::ConfigurationError(_))
    ));
    assert!(refused.await.is_err());
    assert_eq!(
        foreign.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    let (work, abandoned) = BlockingWork::new(&budget, || || Ok(()))?;
    drop(Arc::clone(&publication).spawn_blocking(work)?);
    assert!(abandoned.await.is_err());
    let ran = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&ran);
    let (work, refused) = BlockingWork::new(&budget, move || {
        move || {
            observed.store(true, Ordering::Release);
            Ok(())
        }
    })?;
    let registration = Arc::clone(&publication).spawn_blocking(work)?;
    let full = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("supervised native future quota fixture")?;
    assert!(matches!(
        registration.await,
        Err(NGError::ResourceExhausted(_))
    ));
    drop(full);
    assert!(refused.await.is_err());
    assert!(!ran.load(Ordering::Acquire));
    let (work, result) = BlockingWork::new(&budget, || || Ok(9_u64))?;
    Arc::clone(&publication).spawn_blocking(work)?.await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), result).await??,
        9
    );
    drop(publication);
    fixture.close().await?;
    assert_eq!(
        budget.used_bytes(),
        fixture.owner.observed_authority_bytes()
            + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(fixture);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Completed registry metadata must not retain an idle operation grant after its final consumer.
#[tokio::test]
async fn native_completed_work_does_not_retain_original_grant_while_host_is_idle(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let (available, registry_baseline) = fixture.owner.admission_state();
    let publication = fixture
        .owner
        .admit_certificate_preview(Observation {
            principal: fixture.principal.clone(),
            received_at: Instant::now(),
        })
        .await?;
    let budget = publication.host_budget().clone();
    let (work, result) = BlockingWork::new(&budget, || || Ok(43_u64))?;
    Arc::clone(&publication).spawn_blocking(work)?.await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), result).await??,
        43
    );
    drop(publication);
    let idle = tokio::time::timeout(Duration::from_secs(1), async {
        while fixture.owner.admission_state().0 != available {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let retained = budget.used_bytes();
    assert!(retained >= registry_baseline);
    // Always close the real host before reporting a controlled regression failure.
    fixture.close().await?;
    assert_eq!(
        budget.used_bytes(),
        fixture.owner.observed_authority_bytes()
            + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(fixture);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    assert!(
        idle.is_ok(),
        "native idle operation grant was not returned; {retained} bytes before cleanup; cleanup restored {}",
        budget.used_bytes()
    );
    Ok(())
}

/// Real backend refusal destroys inputs before delivery and returns native
/// execution eligibility, without detaching a refused callback into the pool.
#[cfg(all(target_os = "macos", target_pointer_width = "64"))]
#[test]
fn native_thread_creation_refusal_retires_inputs_and_reuses_original_admission(
) -> Result<(), Box<dyn std::error::Error>> {
    /// Observe the actual captured input destructor before the result is delivered.
    struct Input(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for Input {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    let host = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // One owned pool requests a page-aligned stack beyond this host's virtual
    // address space. No process limit, system configuration or live pool changes.
    let invalid_stack = (usize::MAX / 2) & !((1usize << 20) - 1);
    let native = tokio::runtime::Builder::new_current_thread()
        .thread_stack_size(invalid_stack)
        .build()?;
    let fixture = host.block_on(Harness::on(native.handle().clone()))?;
    let (_, registry_baseline) = fixture.owner.admission_state();
    let publication = host.block_on(fixture.owner.admit_certificate_preview(Observation {
        principal: fixture.principal.clone(),
        received_at: Instant::now(),
    }))?;
    let budget = publication.host_budget().clone();
    let destroyed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let executed = Arc::new(AtomicBool::new(false));
    for expected in 1..=2 {
        let input = Input(Arc::clone(&destroyed));
        let callback = Arc::clone(&executed);
        let (work, result) = BlockingWork::new(&budget, move || {
            move || {
                callback.store(true, Ordering::Release);
                drop(input);
                Ok(47_u64)
            }
        })?;
        // A second registration on the same publication proves the first
        // rejected worker returned its actual intrinsic native execution stage.
        host.block_on(Arc::clone(&publication).spawn_blocking(work)?)?;
        let result = native.block_on(result);
        assert!(matches!(result, Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock));
        assert_eq!(destroyed.load(Ordering::Acquire), expected);
        assert!(!executed.load(Ordering::Acquire));
    }
    drop(publication);
    drop(host.block_on(fixture.invocation())?);
    assert_eq!(budget.used_bytes(), registry_baseline);
    host.block_on(fixture.close())?;
    assert_eq!(
        budget.used_bytes(),
        fixture.owner.observed_authority_bytes()
            + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(fixture);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(native);
    drop(host);
    Ok(())
}
impl Harness {
    /// Use the current host runtime for ordinary capability tests.
    async fn new() -> Result<Self, Box<dyn std::error::Error>> {
        Self::on(tokio::runtime::Handle::current()).await
    }

    /// Bind only the capability task owner to the supplied real runtime.
    async fn on(runtime: tokio::runtime::Handle) -> Result<Self, Box<dyn std::error::Error>> {
        let topology = Fixture::new(Southward::default()).await?;
        topology.coordinator.reactivate(1, 1).await?;
        let authentication = crate::auth::tests::Fixture::new().await?;
        let principal = authentication.ready().await?;
        let plugins = Arc::new(dashmap::DashMap::new());
        let northward = crate::northward::manager::NGNorthwardManager::new(
            Arc::clone(&plugins),
            Arc::new(ng_gateway_common::metrics::NGMetricsHub::new()?),
            Arc::clone(&topology.coordinator.runtime),
            topology
                .installed
                .as_ref()
                .ok_or("missing original topology installation")?
                .1
                .app_extensions(),
            tokio::runtime::Handle::current(),
            ng_gateway_domain::settings::ExtensionStoreSettings::default(),
        )?;
        let owner = CapabilityOwner::new(
            runtime,
            Arc::clone(&topology.coordinator.runtime),
            Arc::clone(&northward),
            Arc::clone(&authentication.service) as Arc<dyn AuthenticationAuthority>,
            CapabilitySettings {
                max_pending: 1,
                max_pending_bytes: 16 * 1024 * 1024,
            },
            std::time::Duration::from_secs(15),
        )?;
        Ok(Self {
            topology,
            authentication,
            principal,
            owner,
            northward,
            plugins,
        })
    }
    async fn invocation(
        &self,
    ) -> NGResult<Box<dyn ng_gateway_domain::ports::capability::CapabilityInvocation>> {
        self.owner
            .admit(
                CapabilityTarget::Channel(1),
                ID.into(),
                "1".parse::<ConfigurationRevision>()?,
                Observation {
                    principal: self.principal.clone(),
                    received_at: std::time::Instant::now(),
                },
            )
            .await
    }
    async fn close(&self) -> NGResult<()> {
        self.owner.shutdown().await?;
        self.topology.coordinator.shutdown().await?;
        self.topology.coordinator.collector.stop().await?;
        self.topology
            .coordinator
            .runtime
            .shutdown(tokio::time::Instant::now() + std::time::Duration::from_secs(10))
            .await?;
        self.authentication.service.stop().await?;
        Ok(())
    }
}
#[tokio::test]
async fn registry_revision_and_response_lifetime_use_actual_host_admission(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let inventory = fixture
        .owner
        .inventory(
            CapabilityTarget::Channel(1),
            Observation {
                principal: fixture.principal.clone(),
                received_at: std::time::Instant::now(),
            },
        )
        .await?;
    let value: serde_json::Value = serde_json::from_slice(inventory.as_ref())?;
    assert_eq!(value["configurationRevision"], "1");
    assert_eq!(value["definitions"][0]["id"], ID);
    assert!(matches!(
        fixture.invocation().await,
        Err(NGError::ResourceExhausted(_))
    ));
    drop(inventory);
    assert!(matches!(
        fixture
            .owner
            .admit(
                CapabilityTarget::Channel(1),
                "arbitrary-read".into(),
                "1".parse()?,
                Observation {
                    principal: fixture.principal.clone(),
                    received_at: std::time::Instant::now()
                }
            )
            .await,
        Err(NGError::ConfigurationError(_))
    ));
    assert!(matches!(
        fixture
            .owner
            .admit(
                CapabilityTarget::Channel(1),
                ID.into(),
                "2".parse()?,
                Observation {
                    principal: fixture.principal.clone(),
                    received_at: std::time::Instant::now()
                }
            )
            .await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert_eq!(
        fixture
            .topology
            .controls
            .capability_calls
            .load(Ordering::Acquire),
        0
    );
    let response = fixture
        .invocation()
        .await?
        .execute(bytes::Bytes::from_static(b"null"))
        .await?;
    let payload = bytes::Bytes::from(response);
    let clone = payload.clone();
    drop(payload);
    assert!(matches!(
        fixture.invocation().await,
        Err(NGError::ResourceExhausted(_))
    ));
    drop(clone);
    drop(fixture.invocation().await?);
    fixture.close().await?;
    Ok(())
}
#[tokio::test]
async fn runtime_replacement_and_unready_owner_cannot_receive_old_admitted_work(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let invocation = fixture.invocation().await?;
    fixture
        .topology
        .coordinator
        .apply_fixture(update_channel(1, "replaced", serde_json::json!({})))
        .await?;
    assert!(matches!(
        invocation.execute(bytes::Bytes::from_static(b"null")).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    fixture
        .topology
        .controls
        .unavailable
        .store(true, Ordering::Release);
    fixture
        .topology
        .coordinator
        .apply_fixture(update_channel(1, "unavailable", serde_json::json!({})))
        .await?;
    assert!(matches!(
        fixture
            .owner
            .admit(
                CapabilityTarget::Channel(1),
                ID.into(),
                "3".parse()?,
                Observation {
                    principal: fixture.principal.clone(),
                    received_at: std::time::Instant::now()
                }
            )
            .await,
        Err(NGError::ServiceUnavailable)
    ));
    assert_eq!(
        fixture
            .topology
            .controls
            .capability_calls
            .load(Ordering::Acquire),
        0
    );
    fixture.close().await?;
    Ok(())
}
#[tokio::test]
async fn session_logout_cancels_an_observation_and_shutdown_joins_its_worker(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    fixture
        .topology
        .controls
        .capability_pause
        .store(true, Ordering::Release);
    let invocation = fixture.invocation().await?;
    let response = tokio::spawn(invocation.execute(bytes::Bytes::from_static(b"null")));
    tokio::time::timeout(
        Duration::from_secs(1),
        fixture.topology.controls.capability_entered.notified(),
    )
    .await?;
    fixture
        .authentication
        .service
        .logout(&fixture.principal)
        .await?;
    assert!(matches!(response.await?, Err(NGError::Authentication(_))));
    tokio::time::timeout(Duration::from_secs(1), fixture.owner.shutdown()).await??;
    fixture.close().await?;
    Ok(())
}
#[tokio::test]
async fn live_permission_removal_stops_observation_without_returning_stale_authority(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let service = &fixture.authentication.service;
    service
        .mutate_fixture(
            &fixture.principal,
            IdentityMutation::CreateUser(ng_gateway_domain::domain::user::NewUser {
                username: "second-admin".into(),
                password: "Another private password 789".into(),
                nickname: "second".into(),
                avatar: None,
                phone: None,
                email: None,
                additional_info: None,
            }),
        )
        .await?;
    let row = fixture.authentication.db.query_one_raw(Statement::from_string(DatabaseBackend::Sqlite,
        "SELECT u.id AS user_id,r.id AS role_id FROM user u,role r WHERE u.username='second-admin' AND r.code='SYSTEM_ADMIN'")).await?.ok_or("missing second administrator")?;
    let second_user: i32 = row.try_get("", "user_id")?;
    let role_id: i32 = row.try_get("", "role_id")?;
    service
        .mutate_fixture(
            &fixture.principal,
            IdentityMutation::SetUserRoles {
                user_id: second_user,
                role_ids: vec![role_id],
            },
        )
        .await?;
    let login = service
        .login_fixture(ng_gateway_domain::domain::auth::LoginAttempt {
            request_id: Uuid::new_v4(),
            username: Some("second-admin".into()),
            password: Some("Another private password 789".into()),
        })
        .await?;
    let second = service.authenticate(&login.token).await?;
    service
        .change_password_fixture(
            &second,
            "Another private password 789".into(),
            "Replacement private password 123".into(),
        )
        .await?;
    fixture
        .topology
        .controls
        .capability_pause
        .store(true, Ordering::Release);
    let invocation = fixture.invocation().await?;
    let response = tokio::spawn(invocation.execute(bytes::Bytes::from_static(b"null")));
    tokio::time::timeout(
        Duration::from_secs(1),
        fixture.topology.controls.capability_entered.notified(),
    )
    .await?;
    fixture
        .authentication
        .service
        .mutate_fixture(
            &fixture.principal,
            IdentityMutation::SetUserRoles {
                user_id: fixture.principal.user_id,
                role_ids: vec![],
            },
        )
        .await?;
    assert!(matches!(response.await?, Err(NGError::Authentication(_))));
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn captured_binding_fences_same_revision_runtime_replacement_and_total_deadline(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let cancelled = tokio_util::sync::CancellationToken::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let binding = fixture
        .owner
        .bind(
            CapabilityTarget::Channel(1),
            vec![ID.into()],
            "1".parse()?,
            fixture.principal.clone(),
            deadline,
            cancelled.clone(),
        )
        .await?;
    let reply = binding
        .admit(ID.into())
        .await?
        .execute(bytes::Bytes::from_static(b"null"))
        .await?;
    assert_eq!(reply.configuration_revision, 1);
    drop(reply);
    fixture.topology.coordinator.reactivate(1, 1).await?;
    assert!(matches!(
        binding.verify().await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert!(matches!(
        binding.admit(ID.into()).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    drop(binding);
    assert!(!cancelled.is_cancelled());
    let deadline = std::time::Instant::now() + Duration::from_millis(80);
    let binding = fixture
        .owner
        .bind(
            CapabilityTarget::Channel(1),
            vec![ID.into()],
            "1".parse()?,
            fixture.principal.clone(),
            deadline,
            cancelled,
        )
        .await?;
    let invocation = binding.admit(ID.into()).await?;
    assert!(invocation.deadline() <= deadline);
    drop(invocation);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(matches!(
        binding.admit(ID.into()).await,
        Err(NGError::Timeout(_))
    ));
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn captured_binding_cancellation_cancels_native_work_and_keeps_host_shutdown_joinable(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    fixture
        .topology
        .controls
        .capability_pause
        .store(true, Ordering::Release);
    let cancelled = tokio_util::sync::CancellationToken::new();
    let binding = fixture
        .owner
        .bind(
            CapabilityTarget::Channel(1),
            vec![ID.into()],
            "1".parse()?,
            fixture.principal.clone(),
            std::time::Instant::now() + Duration::from_secs(2),
            cancelled.clone(),
        )
        .await?;
    let operation = binding.admit(ID.into()).await?;
    let waiter = tokio::spawn(operation.execute(bytes::Bytes::from_static(b"null")));
    tokio::time::timeout(
        Duration::from_secs(1),
        fixture.topology.controls.capability_entered.notified(),
    )
    .await?;
    cancelled.cancel();
    assert!(matches!(waiter.await?, Err(NGError::ServiceUnavailable)));
    tokio::time::timeout(Duration::from_secs(1), fixture.owner.shutdown()).await??;
    fixture.close().await?;
    Ok(())
}

/// Original arrival time applies before both inventory and operation authentication.
#[tokio::test]
async fn original_ingress_cannot_renew_inventory_or_operation_deadlines(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let before = fixture
        .topology
        .controls
        .capability_calls
        .load(Ordering::Acquire);
    let old = std::time::Instant::now()
        .checked_sub(Duration::from_secs(6))
        .ok_or("fixture old arrival")?;
    assert!(matches!(
        fixture
            .owner
            .inventory(
                CapabilityTarget::Channel(1),
                Observation {
                    principal: fixture.principal.clone(),
                    received_at: old,
                }
            )
            .await,
        Err(NGError::Timeout(_))
    ));
    assert!(matches!(
        fixture
            .owner
            .admit(
                CapabilityTarget::Channel(1),
                ID.into(),
                "1".parse()?,
                Observation {
                    principal: fixture.principal.clone(),
                    received_at: old
                }
            )
            .await,
        Err(NGError::Timeout(_))
    ));
    assert_eq!(
        fixture
            .topology
            .controls
            .capability_calls
            .load(Ordering::Acquire),
        before
    );
    let recovered = fixture
        .invocation()
        .await?
        .execute(bytes::Bytes::from_static(b"null"))
        .await?;
    drop(recovered);
    fixture.close().await?;
    Ok(())
}

const APP_ID: &str = "ng:northward:fixture:observe";
const APP_DEFINITIONS: &[Definition] = &[
    Definition {
        id: APP_ID,
        permission_scope: "northward-app:read",
        resource_permission: Some(ng_gateway_sdk::capability::ResourcePermission {
            resource: "NORTHWARD_APP",
            operation: "READ",
        }),
        platforms: &[
            BinaryOsType::Linux,
            BinaryOsType::Mac,
            BinaryOsType::Windows,
        ],
        request_schema: r#"{"type":"null"}"#,
        response_schema: r#"{"type":"object"}"#,
        max_request_bytes: 4,
        max_response_bytes: 64,
        timeout_ms: 1000,
        requires_ready: false,
    },
    ng_gateway_sdk::northward::opcua_server::CAPABILITIES[0],
    ng_gateway_sdk::northward::opcua_server::CAPABILITIES[1],
];

#[derive(Debug)]
struct AppConfig;
impl ng_gateway_sdk::northward::PluginConfig for AppConfig {}
struct AppPlugin {
    state: tokio::sync::watch::Sender<Arc<ConnectionState>>,
    observer: Arc<dyn ng_gateway_sdk::supervision::observer::Observer>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}
#[async_trait]
impl ng_gateway_sdk::northward::Plugin for AppPlugin {
    async fn start(&self) -> ng_gateway_sdk::error::NorthwardResult<()> {
        self.observer.on_state(&self.state.borrow());
        Ok(())
    }
    async fn stop(&self) -> ng_gateway_sdk::error::NorthwardResult<()> {
        Ok(())
    }
    fn subscribe_connection_state(&self) -> tokio::sync::watch::Receiver<Arc<ConnectionState>> {
        self.state.subscribe()
    }
    async fn submit_delivery(
        &self,
        _: ng_gateway_sdk::delivery::DeliveryRequest,
    ) -> ng_gateway_sdk::error::NorthwardResult<ng_gateway_sdk::delivery::DeliveryTicket> {
        Err(ng_gateway_sdk::error::NorthwardError::NotConnected)
    }
    async fn invoke_capability(
        &self,
        id: &str,
        request: bytes::Bytes,
        context: ng_gateway_sdk::capability::Context,
    ) -> ng_gateway_sdk::error::NorthwardResult<ng_gateway_sdk::capability::Reply> {
        if id != APP_ID || serde_json::from_slice::<()>(&request).is_err() {
            return Err(ng_gateway_sdk::error::NorthwardError::ValidationFailed {
                reason: "invalid fixture observation".into(),
            });
        }
        self.calls.fetch_add(1, Ordering::AcqRel);
        context
            .respond(&serde_json::json!({"app": 1}))
            .map_err(Into::into)
    }
}
struct AppFactory(Arc<std::sync::atomic::AtomicUsize>);
#[async_trait]
impl ng_gateway_sdk::northward::PluginFactory for AppFactory {
    fn capabilities(&self) -> &'static [Definition] {
        APP_DEFINITIONS
    }
    async fn create_plugin(
        &self,
        context: ng_gateway_sdk::northward::NorthwardInitContext,
    ) -> ng_gateway_sdk::error::NorthwardResult<
        ng_gateway_sdk::allocation::Shared<dyn ng_gateway_sdk::northward::Plugin>,
    > {
        let output_storage =
            ng_gateway_sdk::allocation::PreparedShared::try_new(&context.allocation_budget)
                .map_err(
                    |error| ng_gateway_sdk::error::NorthwardError::RuntimeError {
                        reason: format!("fixture plugin output admission refused: {error}"),
                    },
                )?;

        let (state, _) = tokio::sync::watch::channel(ConnectionState::arc_now(Phase::Connected, 1));
        let observer = context.observer_factory.create_northward(
            ng_gateway_sdk::supervision::observer::NorthwardObserverLabels {
                app_id: context.app_id,
                plugin_kind: Arc::from("capability-fixture"),
            },
        );
        Ok(output_storage
            .initialize(AppPlugin {
                state,
                observer,
                calls: Arc::clone(&self.0),
            })
            .map_err(
                |error| ng_gateway_sdk::error::NorthwardError::RuntimeError {
                    reason: format!("plugin output initialization failed: {error}"),
                },
            )?
            .map(|value| value as &dyn ng_gateway_sdk::northward::Plugin))
    }
    fn convert_plugin_config(
        &self,
        _: serde_json::Value,
    ) -> ng_gateway_sdk::error::NorthwardResult<Arc<dyn ng_gateway_sdk::northward::PluginConfig>>
    {
        Ok(Arc::new(AppConfig))
    }
    fn validate_config_transition(
        &self,
        _: &dyn ng_gateway_sdk::northward::PluginConfig,
        _: &dyn ng_gateway_sdk::northward::PluginConfig,
    ) -> ng_gateway_sdk::error::NorthwardResult<()> {
        Ok(())
    }
}
struct AppSetup {
    activation: AppActivation,
    events: Arc<crate::northward::bus::NorthwardEventsBus>,
    _receiver: ng_gateway_common::metrics::channel::InstrumentedReceiver<
        crate::northward::bus::NorthwardEventEnvelope,
    >,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}
impl Harness {
    /// Install a real actor through the actual northward manager lifecycle.
    async fn install_app(&self) -> Result<AppSetup, Box<dyn std::error::Error>> {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory: ng_gateway_runtime::allocation::Shared<
            dyn ng_gateway_sdk::northward::PluginFactory,
        > = ng_gateway_runtime::allocation::Shared::try_new(
            &self.topology.coordinator.runtime.allocation_budget,
            || AppFactory(Arc::clone(&calls)),
        )
        .map_err(|error| {
            ng_gateway_domain::error::NGError::Error(format!(
                "fixture factory admission refused: {error}"
            ))
        })?
        .map(|value| value as &dyn ng_gateway_sdk::northward::PluginFactory);
        self.plugins.insert(
            3,
            crate::northward::loader::NorthwardRegistration::fixture(
                factory,
                ng_gateway_domain::domain::native_artifact::NorthwardProbeInfo {
                    plugin_type: "observation-fixture".into(),
                    name: "observation-fixture".into(),
                    description: None,
                    version: "1.0.0".into(),
                    boot_contract: ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.into(),
                    sdk_version: ng_gateway_sdk::sdk::SDK_VERSION.into(),
                    build_id: "fixture".into(),
                    metadata: Vec::new(),
                    size: 1,
                    checksum: "a".repeat(64),
                    os_type: BinaryOsType::current(),
                    os_arch: ng_gateway_models::artifact_platform::BinaryArch::current(),
                },
            ),
        );
        let activation = AppActivation {
            id: 1,
            plugin_id: 3,
            name: "observation-fixture".into(),
            config: serde_json::json!({}),
            retry_policy: serde_json::to_value(ng_gateway_sdk::retry::RetryPolicy::default())?,
            queue_policy: serde_json::to_value(
                ng_gateway_sdk::northward::model::QueuePolicy::default(),
            )?,
            status: ng_gateway_domain::enums::common::Status::Enabled,
            revision: 1,
        };
        let metrics = ng_gateway_common::metrics::NGMetricsHub::new()?;
        let (sender, receiver) = ng_gateway_common::metrics::channel::bounded(
            &metrics,
            "observation-fixture-events",
            4,
        )?;
        let events = Arc::new(crate::northward::bus::NorthwardEventsBus::new(
            sender,
            &ng_gateway_domain::settings::Northward::default(),
        )?);
        self.northward
            .create_app_with_policy(
                &activation,
                None,
                Arc::clone(&events),
                CancellationToken::new(),
                StartPolicy::SyncWaitConnected { timeout_ms: 1000 },
            )
            .await?;
        Ok(AppSetup {
            activation,
            events,
            _receiver: receiver,
            calls,
        })
    }
}

/// Channel/app ID namespaces are distinct while both retain the actual shared host admission.
#[tokio::test]
async fn northward_registered_observation_shares_host_admission_without_channel_id_aliasing(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let app = fixture.install_app().await?;
    let inventory = fixture
        .owner
        .inventory(
            CapabilityTarget::App(1),
            Observation {
                principal: fixture.principal.clone(),
                received_at: std::time::Instant::now(),
            },
        )
        .await?;
    let value: serde_json::Value = serde_json::from_slice(inventory.as_ref())?;
    assert_eq!(value["definitions"][0]["id"], APP_ID);
    drop(inventory);
    assert!(matches!(
        fixture
            .owner
            .admit(
                CapabilityTarget::Channel(1),
                APP_ID.into(),
                "1".parse()?,
                Observation {
                    principal: fixture.principal.clone(),
                    received_at: std::time::Instant::now(),
                }
            )
            .await,
        Err(NGError::ConfigurationError(_))
    ));
    let observation = fixture
        .owner
        .admit(
            CapabilityTarget::App(1),
            APP_ID.into(),
            "1".parse()?,
            Observation {
                principal: fixture.principal.clone(),
                received_at: std::time::Instant::now(),
            },
        )
        .await?;
    let reply = observation
        .execute(bytes::Bytes::from_static(b"null"))
        .await?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(reply.as_ref())?["app"],
        1
    );
    assert_eq!(app.calls.load(Ordering::Acquire), 1);
    assert!(matches!(
        fixture.invocation().await,
        Err(NGError::ResourceExhausted(_))
    ));
    let held = fixture.owner.quota_snapshot();
    assert_eq!(held.observations.used.0, 1);
    assert_eq!(held.observations.peak.0, 1);
    assert_eq!(held.refused_slots.0, 1);
    drop(reply);
    assert_eq!(fixture.owner.quota_snapshot().observations.used.0, 0);
    let healthy_channel = fixture.invocation().await?;
    drop(healthy_channel);
    fixture.northward.stop_and_remove_app(1).await?;
    fixture.close().await?;
    Ok(())
}

/// Replacing an app at the same configuration revision cannot consume an older admitted intent.
#[tokio::test]
async fn northward_same_revision_replacement_fences_the_exact_admitted_actor(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let app = fixture.install_app().await?;
    let operation = fixture
        .owner
        .admit(
            CapabilityTarget::App(1),
            APP_ID.into(),
            "1".parse()?,
            Observation {
                principal: fixture.principal.clone(),
                received_at: std::time::Instant::now(),
            },
        )
        .await?;
    let old = fixture.northward.get_app(1).ok_or("old app missing")?;
    fixture
        .northward
        .restart_app(
            &app.activation,
            None,
            Arc::clone(&app.events),
            CancellationToken::new(),
            1000,
        )
        .await?;
    let current = fixture.northward.get_app(1).ok_or("new app missing")?;
    assert!(!Arc::ptr_eq(&old, &current));
    assert!(matches!(
        operation.execute(bytes::Bytes::from_static(b"null")).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert_eq!(app.calls.load(Ordering::Acquire), 0);
    fixture.northward.stop_and_remove_app(1).await?;
    fixture.close().await?;
    Ok(())
}

/// Native completion does not revoke its response; the actual final backing keeps admission.
#[tokio::test]
async fn completed_publication_keeps_original_authority_and_last_body_credit(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let result = fixture
        .invocation()
        .await?
        .execute(bytes::Bytes::from_static(b"null"))
        .await?;
    result.publication().verify().await?;
    result.publication().check()?;
    let publication = Arc::clone(result.publication());
    let bytes = bytes::Bytes::from(result);
    let alias = bytes.clone();
    drop(bytes);
    publication.check()?;
    drop(publication);
    assert!(matches!(
        fixture.invocation().await,
        Err(NGError::ResourceExhausted(_))
    ));
    drop(alias);
    let recovered = fixture.invocation().await?;
    drop(recovered);
    fixture.close().await?;
    Ok(())
}

/// Logout after a completed native read still fences every later response consumer.
#[tokio::test]
async fn logout_after_native_completion_revokes_the_retained_publication(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let result = fixture
        .invocation()
        .await?
        .execute(bytes::Bytes::from_static(b"null"))
        .await?;
    result.publication().check()?;
    fixture
        .authentication
        .service
        .logout(&fixture.principal)
        .await?;
    assert!(matches!(
        result.publication().check(),
        Err(NGError::Authentication(_))
    ));
    assert!(matches!(
        result.publication().verify().await,
        Err(NGError::Authentication(_))
    ));
    drop(result);
    fixture.close().await?;
    Ok(())
}

/// A completed app response cannot publish after replacement by another actor at the same revision.
#[tokio::test]
async fn app_replacement_after_native_completion_fences_the_retained_publication(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let app = fixture.install_app().await?;
    let operation = fixture
        .owner
        .admit(
            CapabilityTarget::App(1),
            APP_ID.into(),
            "1".parse()?,
            Observation {
                principal: fixture.principal.clone(),
                received_at: std::time::Instant::now(),
            },
        )
        .await?;
    let result = operation
        .execute(bytes::Bytes::from_static(b"null"))
        .await?;
    result.publication().check()?;
    fixture
        .northward
        .restart_app(
            &app.activation,
            None,
            Arc::clone(&app.events),
            CancellationToken::new(),
            1000,
        )
        .await?;
    assert!(matches!(
        result.publication().check(),
        Err(NGError::ConfigurationConflict(_))
    ));
    assert!(matches!(
        result.publication().verify().await,
        Err(NGError::ConfigurationConflict(_))
    ));
    drop(result);
    fixture.northward.stop_and_remove_app(1).await?;
    fixture.close().await?;
    Ok(())
}

/// Local preview consumes the exact native operation pool and original encoded response reservation.
#[tokio::test]
async fn local_preview_keeps_original_admission_through_the_final_response_alias(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let (_, registry_baseline) = fixture.owner.admission_state();
    let publication = fixture
        .owner
        .admit_certificate_preview(Observation {
            principal: fixture.principal.clone(),
            received_at: Instant::now(),
        })
        .await?;
    let budget = publication.host_budget().clone();
    let before = budget.used_bytes();
    assert!(
        before > ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    assert!(matches!(
        fixture.invocation().await,
        Err(NGError::ResourceExhausted(_))
    ));
    let blocker = budget
        .reserve(budget.limit() - before)
        .ok_or("preview domain blocker")?;
    assert!(budget.reserve(1).is_none());
    drop(blocker);
    let work = budget
        .reserve(4096)
        .ok_or("original preview domain recovery")?;
    drop(work);
    let reply = publication
        .context()
        .respond(&serde_json::json!({"certificate":"facts"}))?;
    let response = ng_gateway_domain::ports::capability::ObservationResponse::new(
        reply,
        Arc::clone(&publication),
    )?;
    let bytes = bytes::Bytes::from(response);
    let alias = bytes.slice(1..bytes.len() - 1);
    drop(publication);
    drop(bytes);
    assert!(
        budget.used_bytes()
            > ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    assert!(matches!(
        fixture.invocation().await,
        Err(NGError::ResourceExhausted(_))
    ));
    drop(alias);
    assert_eq!(budget.used_bytes(), registry_baseline);
    drop(fixture.invocation().await?);
    fixture.close().await?;
    assert_eq!(
        budget.used_bytes(),
        fixture.owner.observed_authority_bytes()
            + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(fixture);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Admission uses the original arrival and dropping a child grant never logs out its principal.
#[tokio::test]
async fn local_preview_expired_ingress_and_child_lifetime_do_not_renew_or_revoke_session(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    assert!(matches!(
        fixture
            .owner
            .admit_certificate_preview(Observation {
                principal: fixture.principal.clone(),
                received_at: Instant::now()
                    .checked_sub(Duration::from_secs(16))
                    .ok_or("old ingress")?,
            })
            .await,
        Err(NGError::Timeout(_))
    ));
    let publication = fixture
        .owner
        .admit_certificate_preview(Observation {
            principal: fixture.principal.clone(),
            received_at: Instant::now(),
        })
        .await?;
    drop(publication);
    let session = fixture
        .authentication
        .service
        .session_lease(&fixture.principal)
        .await?;
    assert!(!session.cancellation.is_cancelled());
    let publication = fixture
        .owner
        .admit_certificate_preview(Observation {
            principal: fixture.principal.clone(),
            received_at: Instant::now(),
        })
        .await?;
    fixture
        .authentication
        .service
        .logout(&fixture.principal)
        .await?;
    tokio::time::timeout(Duration::from_secs(1), Arc::clone(&publication).revoked()?).await?;
    assert!(matches!(
        publication.check(),
        Err(NGError::Authentication(_))
    ));
    drop(publication);
    fixture.close().await?;
    Ok(())
}

/// Host shutdown wakes a blocked local upload and its real grant is released on the final owner.
#[tokio::test]
async fn local_preview_host_stop_revokes_unfinished_consumers(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let publication = fixture
        .owner
        .admit_certificate_preview(Observation {
            principal: fixture.principal.clone(),
            received_at: Instant::now(),
        })
        .await?;
    let budget = publication.host_budget().clone();
    fixture.owner.shutdown().await?;
    tokio::time::timeout(Duration::from_secs(1), Arc::clone(&publication).revoked()?).await?;
    assert!(matches!(
        publication.check(),
        Err(NGError::ServiceUnavailable)
    ));
    assert!(
        budget.used_bytes()
            > ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(publication);
    fixture.close().await?;
    assert_eq!(
        budget.used_bytes(),
        fixture.owner.observed_authority_bytes()
            + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(fixture);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// A non-admin principal exercises each original permission alternative and live policy revocation.
#[tokio::test]
async fn local_preview_preserves_exact_resource_and_scope_alternatives(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Harness::new().await?;
    let service = &fixture.authentication.service;
    service
        .mutate_fixture(
            &fixture.principal,
            IdentityMutation::CreateRole(ng_gateway_domain::domain::role::NewRole {
                name: "Preview fixture".into(),
                code: "PREVIEW_FIXTURE".into(),
                sort: None,
                r#type: ng_gateway_domain::enums::role::RoleType::Custom,
                additional_info: None,
            }),
        )
        .await?;
    service
        .mutate_fixture(
            &fixture.principal,
            IdentityMutation::CreateUser(ng_gateway_domain::domain::user::NewUser {
                username: "preview-operator".into(),
                password: "Preview private password 123".into(),
                nickname: "Preview operator".into(),
                avatar: None,
                phone: None,
                email: None,
                additional_info: None,
            }),
        )
        .await?;
    let row = fixture.authentication.db.query_one_raw(Statement::from_string(DatabaseBackend::Sqlite,
        "SELECT u.id AS user_id,r.id AS role_id FROM user u,role r WHERE u.username='preview-operator' AND r.code='PREVIEW_FIXTURE'"
    )).await?.ok_or("preview fixture identity missing")?;
    let user_id: i32 = row.try_get("", "user_id")?;
    let role_id: i32 = row.try_get("", "role_id")?;
    service
        .mutate_fixture(
            &fixture.principal,
            IdentityMutation::SetUserRoles {
                user_id,
                role_ids: vec![role_id],
            },
        )
        .await?;
    let login = service
        .login_fixture(ng_gateway_domain::domain::auth::LoginAttempt {
            request_id: Uuid::new_v4(),
            username: Some("preview-operator".into()),
            password: Some("Preview private password 123".into()),
        })
        .await?;
    let operator = service.authenticate(&login.token).await?;
    service
        .change_password_fixture(
            &operator,
            "Preview private password 123".into(),
            "Changed preview password 456".into(),
        )
        .await?;
    let login = service
        .login_fixture(ng_gateway_domain::domain::auth::LoginAttempt {
            request_id: Uuid::new_v4(),
            username: Some("preview-operator".into()),
            password: Some("Changed preview password 456".into()),
        })
        .await?;
    let operator = service.authenticate(&login.token).await?;
    assert!(
        !service
            .authorize(
                operator.user_id,
                operator.credential_generation,
                &ng_gateway_domain::authentication::Permission::AnyRole(
                    vec!["SYSTEM_ADMIN".into()]
                )
            )
            .await?
            .allowed
    );
    assert!(matches!(
        fixture
            .owner
            .admit_certificate_preview(Observation {
                principal: operator.clone(),
                received_at: Instant::now(),
            })
            .await,
        Err(NGError::Authentication(_))
    ));
    for (kind, resource, operation) in [
        ("resource", "NORTHWARD_APP", "WRITE"),
        ("resource", "CHANNEL", "WRITE"),
        ("scope", "certificate:preview", "access"),
    ] {
        service
            .mutate_fixture(
                &fixture.principal,
                IdentityMutation::SetRolePermissions {
                    role_id,
                    permissions: vec![ng_gateway_domain::authentication::RolePermission {
                        kind: kind.into(),
                        resource: resource.into(),
                        operation: operation.into(),
                    }],
                },
            )
            .await?;
        let publication = fixture
            .owner
            .admit_certificate_preview(Observation {
                principal: operator.clone(),
                received_at: Instant::now(),
            })
            .await?;
        publication.verify().await?;
        service
            .mutate_fixture(
                &fixture.principal,
                IdentityMutation::SetRolePermissions {
                    role_id,
                    permissions: vec![],
                },
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(1), Arc::clone(&publication).revoked()?).await?;
        assert!(matches!(
            publication.check(),
            Err(NGError::Authentication(_))
        ));
        assert!(matches!(
            publication.verify().await,
            Err(NGError::Authentication(_))
        ));
        drop(publication);
    }
    service
        .mutate_fixture(
            &fixture.principal,
            IdentityMutation::SetRolePermissions {
                role_id,
                permissions: vec![ng_gateway_domain::authentication::RolePermission {
                    kind: "resource".into(),
                    resource: "NORTHWARD_APP".into(),
                    operation: "READ".into(),
                }],
            },
        )
        .await?;
    assert!(matches!(
        fixture
            .owner
            .admit_certificate_preview(Observation {
                principal: operator.clone(),
                received_at: Instant::now(),
            })
            .await,
        Err(NGError::Authentication(_))
    ));
    let _app = fixture.install_app().await?;
    for definition in ng_gateway_sdk::northward::opcua_server::CAPABILITIES {
        let admitted = fixture
            .owner
            .admit(
                CapabilityTarget::App(1),
                definition.id.into(),
                "1".parse()?,
                Observation {
                    principal: operator.clone(),
                    received_at: Instant::now(),
                },
            )
            .await?;
        drop(admitted);
    }
    fixture.close().await?;
    Ok(())
}
