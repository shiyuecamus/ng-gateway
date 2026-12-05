//! Actual bounded systemd jobs and original-authority recovery against an independent private Gio peer.

use super::*;
use crate::{
    network::platform::bus::NativeBus,
    request_input_fixture::{revocable_input, InputControl},
};
use ng_gateway_domain::{lifecycle::StartupContext, settings::NetworkBusSettings};
use ng_gateway_runtime::{
    admission::ByteBudget,
    cancellation::{Authority, Cancellation},
};
use std::{
    env,
    error::Error,
    fs,
    num::NonZeroUsize,
    time::{Duration, Instant as StdInstant},
};
use tempfile::TempDir;
use tokio::time::{self, Instant as TokioInstant};
use zbus::Address;

/// Real private native peer inputs never fall back to the system bus.
struct Fixture {
    original: ByteBudget,
    context: RequestInput<()>,
    control: InputControl,
    connection: NativeBus,
    settings: NetworkServiceSettings,
    directory: TempDir,
}
impl Fixture {
    /// Prepare the actual original-budget service owner used by production callers.
    fn manager(&self) -> NGResult<ApServiceManager<'_>> {
        ApServiceManager::receive(&self.context, &self.connection, &self.settings)
    }
    /// The fixed test intent path is owned by this fixture, not a user runtime directory.
    fn pending(&self) -> bool {
        self.directory.path().join("service.intent").exists()
    }
    /// Independently observed remote counts distinguish acknowledgement from completion.
    async fn count(&self, member: &str) -> Result<u32, Box<dyn Error>> {
        let reply = self
            .connection
            .call_method(
                Some(bus::DESTINATION),
                bus::PATH,
                Some("org.nggateway.APTest"),
                member,
                &(),
            )
            .await?;
        Ok(reply.body().deserialize()?)
    }
}

/// Capture one real accepted test entry before any later resource reservation or deadline wait.
async fn fixture(scenario: &str) -> Result<Fixture, Box<dyn Error>> {
    let address = env::var("NG_UC20_AP_SERVICE_PEER_ADDRESS")?;
    if !address.starts_with("unix:path=") || !address.contains("ng-UC20-AP-service-") {
        return Err("requires an owned private systemd bus".into());
    }
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let authority = Authority::new(original.clone())?;
    let startup = StartupContext {
        deadline: StdInstant::now() + Duration::from_secs(10),
        cancellation: Cancellation::from(authority),
    };
    let connection = NativeBus::connect(
        &original,
        &startup,
        NetworkBusSettings {
            max_queued_messages: NonZeroUsize::MIN.get(),
            ..NetworkBusSettings::default()
        },
        Address::try_from(address.as_str())?,
    )
    .await?;
    connection
        .call_method(
            Some(bus::DESTINATION),
            bus::PATH,
            Some("org.nggateway.APTest"),
            "Configure",
            &(scenario,),
        )
        .await?;
    let (context, control) = revocable_input(&original, || ())?;
    let directory = tempfile::tempdir()?;
    let settings = NetworkServiceSettings {
        timeout_ms: 2000,
        cleanup_timeout_ms: 1000,
        intent_path: directory
            .path()
            .join("service.intent")
            .to_str()
            .ok_or("UTF8 path")?
            .into(),
        ..NetworkServiceSettings::default()
    };
    Ok(Fixture {
        original,
        context,
        control,
        connection,
        settings,
        directory,
    })
}

/// Retained setup is active only when RemainAfterExit actually reports active.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn inactive_remain_after_exit_setup_is_not_reported_active() -> Result<(), Box<dyn Error>> {
    let f = fixture("inactive_setup").await?;
    let mut manager = f.manager()?;
    let status = manager.status().await?;
    assert!(!status.setup_active);
    assert!(!status.all_active());
    assert!(!f.pending());
    Ok(())
}

/// Stop refusal is returned after every other safe reverse-order stop reaches its actual result.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn native_stop_refusal_is_returned_after_other_safe_stops() -> Result<(), Box<dyn Error>> {
    let f = fixture("stop_denied").await?;
    let mut manager = f.manager()?;
    let Err(NGError::ApService(error)) = manager.stop_all().await else {
        return Err("native stop refusal was erased".into());
    };
    let evidence = error.evidence().ok_or("evidence missing")?;
    assert_eq!(evidence.primary.reason, Reason::Denied);
    assert!(evidence.cleanup[Unit::Dnsmasq.index()].is_some());
    assert!(evidence.recovery_pending && f.pending());
    assert_eq!(f.count("Completed").await?, 2);
    Ok(())
}

/// An older active hostapd cannot certify the accepted DNS job or claim preexisting units for rollback.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn accepted_dns_job_failure_cannot_publish_start_success() -> Result<(), Box<dyn Error>> {
    let f = fixture("start_dns_failure").await?;
    let mut manager = f.manager()?;
    let Err(NGError::ApServiceFault(error)) = manager.start_all().await else {
        return Err("failed DNS job published success".into());
    };
    assert_eq!(error.reason, Reason::Job(ApJobResult::Failed));
    manager.rollback().await?;
    assert!(!f.pending());
    let status = manager.status().await?;
    assert!(status.setup_active && status.hostapd_active && !status.dnsmasq_active);
    Ok(())
}

/// A restart's own accepted terminal event precedes success, even while the old unit remains active.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn restart_acknowledgement_waits_for_its_own_terminal_job() -> Result<(), Box<dyn Error>> {
    let f = fixture("restart_delayed").await?;
    let mut manager = f.manager()?;
    manager.restart_hostapd().await?;
    assert_eq!(f.count("Completed").await?, 1);
    assert!(f.pending());
    manager.commit().await?;
    assert!(!f.pending());
    Ok(())
}

/// Every new start is terminal and verified; all original-domain receiving returns after retirement.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn all_three_jobs_commit_only_after_actual_terminal_states() -> Result<(), Box<dyn Error>> {
    let f = fixture("start_success").await?;
    let baseline = f.original.used_bytes();
    let mut manager = f.manager()?;
    manager.start_all().await?;
    assert_eq!(f.count("Completed").await?, 3);
    assert!(manager.status().await?.all_active());
    assert!(f.pending());
    manager.commit().await?;
    assert!(!f.pending());
    drop(manager);
    assert_eq!(f.original.used_bytes(), baseline);
    Ok(())
}

/// Register-before-send and scalar early receiving close the completion-before-ack race.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn early_terminal_events_are_not_lost_before_acknowledgement() -> Result<(), Box<dyn Error>> {
    let f = fixture("job_early").await?;
    let mut manager = f.manager()?;
    manager.start_all().await?;
    manager.commit().await?;
    assert_eq!(f.count("Completed").await?, 3);
    assert!(!f.pending());
    Ok(())
}

/// Only exact accepted numeric/path/unit identity can consume a completion.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn unrelated_jobs_do_not_complete_the_owned_job() -> Result<(), Box<dyn Error>> {
    let f = fixture("unrelated_jobs").await?;
    let mut manager = f.manager()?;
    manager.start_all().await?;
    manager.commit().await?;
    assert_eq!(f.count("Completed").await?, 3);
    Ok(())
}

/// A real already-spent original entry cannot be renewed at the method or job stage.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn original_arrival_expiry_refuses_before_any_control_enqueue() -> Result<(), Box<dyn Error>>
{
    let mut f = fixture("expired").await?;
    f.settings.timeout_ms = 10;
    time::sleep(Duration::from_millis(25)).await;
    assert!(f.manager().is_err());
    assert_eq!(f.count("Accepted").await?, 0);
    assert!(!f.pending());
    Ok(())
}

/// Cancellation observes an actual persisted acknowledgement, then compensates only owned new work.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn cancelled_acknowledged_job_is_not_published_or_followed_by_new_start(
) -> Result<(), Box<dyn Error>> {
    let f = fixture("cancel_no_followup").await?;
    let mut manager = f.manager()?;
    let cancel = async {
        let until = TokioInstant::now() + Duration::from_secs(1);
        loop {
            if let Ok(bytes) = fs::read(&f.settings.intent_path) {
                if bytes.len() == 256 && u32::from_le_bytes(bytes[40..44].try_into()?) != 0 {
                    break;
                }
            }
            if TokioInstant::now() >= until {
                return Err::<(), Box<dyn Error>>("actual job acknowledgement not observed".into());
            }
            time::sleep(Duration::from_millis(2)).await;
        }
        f.control.cancel();
        Ok(())
    };
    let (result, stopped) = tokio::join!(manager.start_all(), cancel);
    stopped?;
    assert!(result.is_err());
    manager.rollback().await?;
    assert!(!f.pending());
    assert!(manager.status().await.is_err());
    Ok(())
}

/// An unacknowledged send remains Unknown and fences a new real request in the same process domain.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn unknown_acknowledgement_remains_durable_and_is_not_replayed() -> Result<(), Box<dyn Error>>
{
    let mut f = fixture("ack_unknown").await?;
    f.settings.timeout_ms = 30;
    f.settings.cleanup_timeout_ms = 80;
    let mut manager = f.manager()?;
    assert!(manager.start_all().await.is_err());
    assert!(manager.rollback().await.is_err());
    assert!(f.pending());
    let count = f.count("Accepted").await?;
    drop(manager);
    let (next, _control) = revocable_input(&f.original, || ())?;
    let mut repeated = ApServiceManager::receive(&next, &f.connection, &f.settings)?;
    let Err(NGError::ApServiceFault(error)) = repeated.start_all().await else {
        return Err("unknown job intent was replayed".into());
    };
    assert_eq!(error.reason, Reason::Pending);
    assert_eq!(f.count("Accepted").await?, count);
    Ok(())
}

/// Large native values are refused before generic variant decoding or an owned status string copy.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn oversized_state_reply_is_not_an_inactive_fallback() -> Result<(), Box<dyn Error>> {
    let f = fixture("oversized_state").await?;
    let mut manager = f.manager()?;
    let Err(NGError::ApServiceFault(error)) = manager.status().await else {
        return Err("oversized state was accepted".into());
    };
    assert_eq!(error.reason, Reason::OutputLimit);
    assert_eq!(f.count("Accepted").await?, 0);
    Ok(())
}

/// Receiving/error/path admission refusal precedes native control and recovers in the same domain.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn original_quota_refusal_cannot_enqueue_a_native_job() -> Result<(), Box<dyn Error>> {
    let f = fixture("idle").await?;
    let baseline = f.original.used_bytes();
    let held = f
        .original
        .reserve(f.original.limit() - baseline)
        .ok_or("pressure")?;
    assert!(f.manager().is_err());
    assert!(!f.pending());
    assert_eq!(f.count("Accepted").await?, 0);
    drop(held);
    let mut manager = f.manager()?;
    assert!(manager.status().await?.all_active());
    drop(manager);
    assert_eq!(f.original.used_bytes(), baseline);
    Ok(())
}

/// A skipped/malformed identity cannot be replaced by another active observation.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn malformed_acknowledged_job_path_retains_unknown_fence() -> Result<(), Box<dyn Error>> {
    let f = fixture("bad_job_path").await?;
    let mut manager = f.manager()?;
    assert!(manager.start_all().await.is_err());
    assert!(manager.rollback().await.is_err());
    assert!(f.pending());
    Ok(())
}

/// A successful event still requires the actual unit state postcondition.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn terminal_done_with_wrong_unit_state_is_not_success() -> Result<(), Box<dyn Error>> {
    let f = fixture("done_bad_state").await?;
    let mut manager = f.manager()?;
    let Err(NGError::ApServiceFault(error)) = manager.start_all().await else {
        return Err("wrong final unit state was accepted".into());
    };
    assert_eq!(error.reason, Reason::State);
    manager.rollback().await?;
    assert!(!f.pending());
    Ok(())
}

/// Initial native failure and a distinct failed compensation remain observable and fenced.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn primary_and_cleanup_job_failures_are_both_retained() -> Result<(), Box<dyn Error>> {
    let f = fixture("start_dns_and_cleanup_failure").await?;
    let mut manager = f.manager()?;
    assert!(manager.start_all().await.is_err());
    let Err(NGError::ApService(error)) = manager.rollback().await else {
        return Err("failed native compensation was erased".into());
    };
    let evidence = error.evidence().ok_or("missing failure tree")?;
    assert_eq!(evidence.primary.reason, Reason::Job(ApJobResult::Failed));
    assert_eq!(
        evidence.cleanup[Unit::Dnsmasq.index()]
            .ok_or("missing cleanup cause")?
            .reason,
        Reason::Job(ApJobResult::Failed)
    );
    assert!(evidence.recovery_pending && f.pending());
    Ok(())
}
