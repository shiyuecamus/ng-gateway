//! Software-only native children exercise the actual probe owner without touching a user radio.

use super::*;
use futures::task::AtomicWaker;
use ng_gateway_domain::web::input::RequestOrigin;
use ng_gateway_runtime::{
    admission::{blocking::BlockingWork, future::AdmittedFuture, output::OutputOwner, ByteBudget},
    allocation::Shared,
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::Context,
};

/// Real original-domain cancellation remains observable after the foreground waiter stops.
#[derive(Debug)]
struct Gate {
    /// The same domain admits the input, command, cleanup and retained native owner.
    original: ByteBudget,
    /// Arrival is captured once rather than reset at each command or retry.
    received_at: Instant,
    /// Existing business revocation must not revoke the already accepted exact cleanup.
    stopped: AtomicBool,
    /// Wake the actual child select rather than polling an unrelated flag.
    wake: AtomicWaker,
}

impl Gate {
    /// Stop business work and wake the real native wait.
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.wake.wake();
    }

    /// Share the exact original domain with each genuinely new request fixture.
    fn input(
        original: &ByteBudget,
        received_at: Instant,
    ) -> io::Result<(RequestInput<()>, Arc<Self>)> {
        let gate = Arc::new(Self {
            original: original.clone(),
            received_at,
            stopped: AtomicBool::new(false),
            wake: AtomicWaker::new(),
        });
        let origin = Shared::try_new(original, || Origin(Arc::clone(&gate)))?;
        let origin = Shared::map(origin, |value| value as &dyn RequestOrigin);
        let input = RequestInput::new(origin, || Ok(((), ByteLease::new(original.clone()))))?;
        Ok((input, gate))
    }
}

/// The real public contracts are exercised; no production owner or HTTP arrival is fabricated.
#[derive(Debug)]
struct Origin(Arc<Gate>);
impl RequestOrigin for Origin {
    fn allocation_budget(&self) -> &ByteBudget {
        &self.0.original
    }
    fn received_at(&self) -> Instant {
        self.0.received_at
    }
    fn deadline(&self) -> Option<Instant> {
        None
    }
    fn check(&self) -> io::Result<()> {
        if self.0.stopped.load(Ordering::Acquire) {
            Err(io::ErrorKind::ConnectionAborted.into())
        } else {
            Ok(())
        }
    }
    fn output_owner(&self) -> io::Result<Output> {
        Output::new(Self(Arc::clone(&self.0)))
    }
}
impl OutputOwner for Origin {
    fn check_output(&self) -> io::Result<()> {
        self.check()
    }
    fn poll_output(&self, context: &mut Context<'_>) -> io::Result<()> {
        self.0.wake.register(context.waker());
        self.check()
    }
    fn allocation_budget(&self) -> &ByteBudget {
        &self.0.original
    }
    fn spawn_blocking(
        &self,
        _: BlockingWork,
    ) -> io::Result<AdmittedFuture<'static, io::Result<()>>> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn cancel_output(&self) {
        self.0.stop();
    }
}

/// Private native programs expose real process/status/pipe behavior with no global PATH mutation.
struct Fixture {
    /// Each test owns every file and child it creates.
    directory: tempfile::TempDir,
    /// A real executable substitutes only iw's OS boundary.
    program: PathBuf,
    /// Settings use an isolated durable path; production defaults remain unchanged.
    settings: NetworkProbeSettings,
    /// The actual input carries the original domain and arrival.
    input: RequestInput<()>,
    /// Revocation is shared with the actual Output contract.
    gate: Arc<Gate>,
}

impl Fixture {
    /// Prepare one finite native scenario, leaving execution to the actual production Probe.
    fn new(mode: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let directory = tempfile::Builder::new()
            .prefix("ng-uc20-probe-")
            .tempdir()?;
        let program = directory.path().join("iw-fixture");
        fs::write(directory.path().join("mode"), mode)?;
        fs::write(
            &program,
            r#"#!/bin/sh
root=${0%/*}
mode=$(cat "$root/mode")
printf '%s\n' "$*" >> "$root/commands"
case "$1" in
  dev)
    case "$3" in
      interface)
        printf '%s' "$5" > "$root/name"
        printf '%s' "$$" > "$root/create.pid"
        case "$mode" in
          createwait) touch "$root/create.entered"; exec sleep 30 ;;
          createreject) exit 17 ;;
        esac
        exit 0 ;;
      info)
        case "$mode" in
          infowait*)
            if test "$mode" = infoalwayswait || ! test -f "$root/info.once"; then
              touch "$root/info.once"
              printf '%s' "$$" > "$root/info.pid"
              touch "$root/info.entered"
              exec sleep 30
            fi ;;
          infoalwayswait)
            printf '%s' "$$" > "$root/info.pid"
            touch "$root/info.entered"
            exec sleep 30 ;;
          infofail) exit 22 ;;
          infohuge) dd if=/dev/zero bs=4097 count=1 2>/dev/null; exit 0 ;;
        esac
        printf 'Interface %s\n\tifindex 101\n\twdev 0x100000001\n\ttype AP\n\twiphy 1\n' "$2"
        exit 0 ;;
    esac ;;
  up)
    printf '%s' "$$" > "$root/up.pid"
    touch "$root/up.entered"
    case "$mode" in
      upwait*) exec sleep 30 ;;
      upbusy) exit 16 ;;
      updenied) exit 1 ;;
      upsignal) kill -TERM "$$" ;;
    esac
    exit 0 ;;
  wdev)
    test "$2" = 0x100000001 && test "$3" = del || exit 80
    touch "$root/delete.entered"
    case "$mode" in
      *cleanupfail*) exit 23 ;;
      *cleanupwait*) printf '%s' "$$" > "$root/delete.pid"; exec sleep 30 ;;
    esac
    exit 0 ;;
esac
exit 81
"#,
        )?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700))?;
        let settings = NetworkProbeSettings {
            timeout_ms: 5_000,
            cleanup_timeout_ms: 2_000,
            intent_path: directory
                .path()
                .join("probe.intent")
                .to_string_lossy()
                .into_owned(),
        };
        let original = ByteBudget::try_new(1024 * 1024)?;
        let (input, gate) = Gate::input(&original, Instant::now())?;
        Ok(Self {
            directory,
            program,
            settings,
            input,
            gate,
        })
    }

    /// Keep the actual state machine, data admission, clocks and journal while replacing OS tools.
    fn probe(&self) -> NGResult<Probe<'_>> {
        let mut value = Probe::prepare(&self.input, &self.settings, "wlan01234567890", "phy1")?;
        value.iw = &self.program;
        value.link_command = Some(&self.program);
        Ok(value)
    }

    /// A concrete child-written handle proves the expected native phase has really started.
    async fn entered(&self, name: &str) -> Result<(), Box<dyn std::error::Error>> {
        let path = self.directory.path().join(name);
        tokio::time::timeout(Duration::from_secs(3), async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        Ok(())
    }

    /// Observe only private commands, never the user's radio or original Gateway.
    fn commands(&self) -> io::Result<String> {
        match fs::read_to_string(self.directory.path().join("commands")) {
            Ok(value) => Ok(value),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            Err(error) => Err(error),
        }
    }
}

/// Full identities reject wrong names/types/phy, invalid widths and duplicate record fields.
#[test]
fn complete_identity_requires_one_exact_native_interface() {
    let valid = b"Interface ngp123456789abc\n ifindex 101\n wdev 0x100000001\n type AP\n wiphy 1\n";
    assert_eq!(
        Identity::parse(valid, "ngp123456789abc", "phy1"),
        Some(Identity {
            ifindex: 101,
            wdev: 0x100000001
        })
    );
    for changed in [
        String::from_utf8_lossy(valid).replace("type AP", "type AP/VLAN"),
        String::from_utf8_lossy(valid).replace("ifindex 101", "ifindex 0"),
        String::from_utf8_lossy(valid).replace("ifindex 101", "ifindex 4294967295"),
        String::from_utf8_lossy(valid).replace("wdev 0x100000001", "wdev 0x0"),
        String::from_utf8_lossy(valid).replace("wiphy 1", "wiphy 2"),
        String::from_utf8_lossy(valid).replace("wiphy 1", "wiphy 1\n wiphy 1"),
        String::from_utf8_lossy(valid).replace("ngp123456789abc", "other"),
    ] {
        assert_eq!(
            Identity::parse(changed.as_bytes(), "ngp123456789abc", "phy1"),
            None
        );
    }
    assert_eq!(Identity::parse(b"\xff", "ngp123456789abc", "phy1"), None);
}

/// Both activation and exact native deletion must succeed before a capability is published.
#[tokio::test]
async fn complete_probe_uses_short_unique_name_and_exact_wdev_cleanup(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new("normal")?;
    let original = fixture.gate.original.clone();
    let root = original.used_bytes();
    let first = fixture.probe()?;
    let first_name = first.name.clone();
    assert_eq!(first_name.len(), 15);
    assert_ne!(first_name, "wlan01234567890_probe");
    assert!(first.run().await?);
    let second = fixture.probe()?;
    assert_ne!(first_name, second.name);
    assert!(second.run().await?);
    let commands = fixture.commands()?;
    assert_eq!(commands.matches("wdev 0x100000001 del").count(), 2);
    assert!(!commands.contains("ip link"));
    assert!(!Path::new(&fixture.settings.intent_path).exists());
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

/// A genuine native busy outcome is negative capability; permission/tool failures are errors.
#[tokio::test]
async fn native_busy_is_negative_only_after_confirmed_cleanup(
) -> Result<(), Box<dyn std::error::Error>> {
    for (mode, negative) in [
        ("upbusy", true),
        ("updenied", false),
        ("upsignal", false),
        ("createreject", false),
    ] {
        let fixture = Fixture::new(mode)?;
        let result = fixture.probe()?.run().await;
        if negative {
            assert!(!result?);
        } else {
            let Err(NGError::NetworkProbe(error)) = result else {
                return Err("native failure was hidden".into());
            };
            if mode == "upsignal" {
                assert_eq!(
                    error.primary.code.map(NonZeroI32::get),
                    Some(-nix::libc::SIGTERM)
                );
                assert!(!error.recovery_pending);
            }
        }
        assert!(!Path::new(&fixture.settings.intent_path).exists());
    }
    Ok(())
}

/// A cleanup error can never masquerade as successful concurrent capability or vanish on restart.
#[tokio::test]
async fn cleanup_failure_keeps_exact_identity_and_durable_replay_fence(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new("cleanupfail")?;
    let result = fixture.probe()?.run().await;
    let Err(NGError::NetworkProbe(failure)) = result else {
        return Err("cleanup failure was lost".into());
    };
    assert_eq!(failure.stage, ProbeStage::Cleanup);
    assert_eq!(failure.wdev.map(NonZeroU64::get), Some(0x100000001));
    assert!(failure.recovery_pending);
    let before = fixture.commands()?;
    let Err(NGError::NetworkProbe(pending)) = fixture.probe()?.run().await else {
        return Err("pending intent was replayed".into());
    };
    assert_eq!(pending.stage, ProbeStage::Recovery);
    assert_eq!(pending.identity, failure.identity);
    assert_eq!(pending.wdev, failure.wdev);
    assert_eq!(fixture.commands()?, before);
    Ok(())
}

/// The original deadline and cancellation reap the actual child before returning either outcome.
#[tokio::test]
async fn cancellation_retains_preaccepted_cleanup_under_complete_quota_pressure(
) -> Result<(), Box<dyn std::error::Error>> {
    for mode in ["upwait", "upwait_cleanupfail"] {
        let fixture = Fixture::new(mode)?;
        let original = fixture.gate.original.clone();
        let baseline = original.used_bytes();
        let probe = fixture.probe()?;
        let (result, held) = tokio::join!(probe.run(), async {
            fixture.entered("up.entered").await?;
            let held = original
                .reserve(original.limit() - original.used_bytes())
                .ok_or("could not retain pressure")?;
            fixture.gate.stop();
            Ok::<_, Box<dyn std::error::Error>>(held)
        });
        let held = held?;
        let Err(NGError::NetworkProbe(failure)) = result else {
            return Err("cancelled activation was published".into());
        };
        assert_eq!(
            failure.primary.reason,
            ProbeReason::Interrupted(io::ErrorKind::ConnectionAborted)
        );
        assert_eq!(failure.cleanup.is_some(), mode.contains("cleanupfail"));
        assert_eq!(failure.recovery_pending, mode.contains("cleanupfail"));
        assert!(fixture.directory.path().join("delete.entered").exists());
        let pid = fs::read_to_string(fixture.directory.path().join("up.pid"))?.parse::<i32>()?;
        assert_eq!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
            Err(Errno::ESRCH)
        );
        drop(held);
        assert_eq!(original.used_bytes(), baseline);
    }
    Ok(())
}

/// An expired original admission cannot create a child or an intent.
#[tokio::test]
async fn expired_arrival_rejects_before_native_creation() -> Result<(), Box<dyn std::error::Error>>
{
    let mut fixture = Fixture::new("normal")?;
    fixture.settings.timeout_ms = 1;
    let (input, gate) = Gate::input(
        &fixture.gate.original,
        Instant::now() - Duration::from_secs(1),
    )?;
    fixture.input = input;
    fixture.gate = gate;
    let Err(NGError::NetworkProbe(failure)) = fixture.probe()?.run().await else {
        return Err("original arrival was reset".into());
    };
    assert_eq!(failure.stage, ProbeStage::Create);
    assert_eq!(failure.primary.reason, ProbeReason::Deadline);
    assert!(!failure.recovery_pending, "{failure}");
    assert!(fixture.commands()?.is_empty());
    assert!(!Path::new(&fixture.settings.intent_path).exists());
    Ok(())
}

/// Keep the actual activation child and exact cleanup bound to the original deadline.
#[tokio::test]
async fn activation_deadline_reaps_the_confirmed_child() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new("upwait")?;
    let probe = fixture.probe()?;
    let (result, activation) = tokio::join!(probe.run(), async {
        fixture.entered("up.entered").await?;
        let pid = fs::read_to_string(fixture.directory.path().join("up.pid"))?.parse::<i32>()?;
        Ok::<_, Box<dyn std::error::Error>>(pid)
    });
    let Err(NGError::NetworkProbe(failure)) = result else {
        return Err("pending child escaped deadline".into());
    };
    let pid = activation.map_err(|error| {
        io::Error::other(format!("activation was not observed: {error}; {failure}"))
    })?;
    assert_eq!(failure.stage, ProbeStage::Activate, "{failure}");
    assert_eq!(failure.primary.reason, ProbeReason::Deadline, "{failure}");
    assert_eq!(failure.ifindex.map(NonZeroU32::get), Some(101));
    assert_eq!(failure.wdev.map(NonZeroU64::get), Some(0x100000001));
    assert!(
        failure.primary.kill_error.is_none() && failure.primary.wait_error.is_none(),
        "{failure}"
    );
    assert!(
        failure.cleanup.is_none() && failure.intent_error.is_none(),
        "{failure}"
    );
    assert!(!failure.recovery_pending, "{failure}");
    assert!(fixture.directory.path().join("delete.entered").exists());
    assert!(!Path::new(&fixture.settings.intent_path).exists());
    assert_eq!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
        Err(Errno::ESRCH)
    );
    Ok(())
}

/// No identity means no deletion authority; oversized/failed info remains explicitly unresolved.
#[tokio::test]
async fn uncertain_identity_and_cancelled_create_block_blind_cleanup_and_replay(
) -> Result<(), Box<dyn std::error::Error>> {
    for mode in ["infofail", "infohuge"] {
        let fixture = Fixture::new(mode)?;
        let Err(NGError::NetworkProbe(failure)) = fixture.probe()?.run().await else {
            return Err("unknown identity was hidden".into());
        };
        assert_eq!(failure.stage, ProbeStage::Identity);
        assert!(failure.recovery_pending);
        assert_eq!(failure.wdev, None);
        assert!(!fixture.commands()?.contains("wdev "));
        assert!(!fixture.commands()?.contains("up "));
        if mode == "infohuge" {
            assert_eq!(failure.primary.reason, ProbeReason::OutputLimit);
        }
    }
    let fixture = Fixture::new("createwait")?;
    let probe = fixture.probe()?;
    let (result, stopped) = tokio::join!(probe.run(), async {
        fixture.entered("create.entered").await?;
        fixture.gate.stop();
        Ok::<_, Box<dyn std::error::Error>>(())
    });
    stopped?;
    let Err(NGError::NetworkProbe(failure)) = result else {
        return Err("unacknowledged create was hidden".into());
    };
    assert!(failure.recovery_pending);
    assert!(Path::new(&fixture.settings.intent_path).exists());
    assert_eq!(fixture.commands()?.lines().count(), 1);
    let (fresh, _gate) = Gate::input(&fixture.gate.original, Instant::now())?;
    let mut probe = Probe::prepare(&fresh, &fixture.settings, "wlan01234567890", "phy1")?;
    probe.iw = &fixture.program;
    probe.link_command = Some(&fixture.program);
    assert!(matches!(
        probe.run().await,
        Err(NGError::NetworkProbe(ProbeFailure {
            stage: ProbeStage::Recovery,
            ..
        }))
    ));
    assert_eq!(fixture.commands()?.lines().count(), 1);
    let pid = fs::read_to_string(fixture.directory.path().join("create.pid"))?.parse::<i32>()?;
    assert_eq!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
        Err(Errno::ESRCH)
    );
    Ok(())
}

/// Interrupted identity reading can use only the preaccepted cleanup query, never a new activation.
#[tokio::test]
async fn interrupted_identity_read_preserves_primary_and_one_cleanup_deadline(
) -> Result<(), Box<dyn std::error::Error>> {
    for mode in ["infowait", "infoalwayswait"] {
        let mut fixture = Fixture::new(mode)?;
        // Only the intentionally stalled retry needs a short cleanup budget.
        if mode == "infoalwayswait" {
            fixture.settings.cleanup_timeout_ms = 200;
        }
        let probe = fixture.probe()?;
        let (result, stopped) = tokio::join!(probe.run(), async {
            fixture.entered("info.entered").await?;
            fixture.gate.stop();
            Ok::<_, Box<dyn std::error::Error>>(())
        });
        stopped?;
        let Err(NGError::NetworkProbe(error)) = result else {
            return Err("interrupted identity was published".into());
        };
        assert_eq!(error.stage, ProbeStage::Identity);
        assert_eq!(
            error.primary.reason,
            ProbeReason::Interrupted(io::ErrorKind::ConnectionAborted)
        );
        assert_eq!(fixture.commands()?.matches(" info").count(), 2);
        assert!(!fixture
            .commands()?
            .lines()
            .any(|line| line.starts_with("up ")));
        assert_eq!(
            error.recovery_pending,
            mode == "infoalwayswait",
            "{mode}: {error:?}"
        );
        if mode == "infowait" {
            assert_eq!(error.wdev.map(NonZeroU64::get), Some(0x100000001));
            assert!(fixture.directory.path().join("delete.entered").exists());
            assert_eq!(error.cleanup, None);
        } else {
            assert_eq!(error.wdev, None);
            assert_eq!(
                error.cleanup.map(|fault| fault.reason),
                Some(ProbeReason::Deadline)
            );
            assert!(!fixture.directory.path().join("delete.entered").exists());
        }
        let pid = fs::read_to_string(fixture.directory.path().join("info.pid"))?.parse::<i32>()?;
        assert_eq!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
            Err(Errno::ESRCH)
        );
    }
    Ok(())
}

/// Cleanup timeout is an unconfirmed retirement, with the real cleanup child killed and waited.
#[tokio::test]
async fn cleanup_deadline_keeps_failure_and_reaps_actual_delete_child(
) -> Result<(), Box<dyn std::error::Error>> {
    for mode in ["cleanupwait", "upwait_cleanupwait"] {
        let mut fixture = Fixture::new(mode)?;
        fixture.settings.cleanup_timeout_ms = 200;
        let probe = fixture.probe()?;
        let result = if mode.starts_with("upwait") {
            let (result, stopped) = tokio::join!(probe.run(), async {
                fixture.entered("up.entered").await?;
                fixture.gate.stop();
                Ok::<_, Box<dyn std::error::Error>>(())
            });
            stopped?;
            result
        } else {
            probe.run().await
        };
        let Err(NGError::NetworkProbe(error)) = result else {
            return Err("timed-out cleanup was accepted".into());
        };
        assert!(error.recovery_pending);
        if mode.starts_with("upwait") {
            assert_eq!(
                error.primary.reason,
                ProbeReason::Interrupted(io::ErrorKind::ConnectionAborted)
            );
            assert_eq!(
                error.cleanup.map(|fault| fault.reason),
                Some(ProbeReason::Deadline)
            );
        } else {
            assert_eq!(error.stage, ProbeStage::Cleanup);
            assert_eq!(error.primary.reason, ProbeReason::Deadline);
        }
        let pid =
            fs::read_to_string(fixture.directory.path().join("delete.pid"))?.parse::<i32>()?;
        assert_eq!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
            Err(Errno::ESRCH)
        );
        assert!(Path::new(&fixture.settings.intent_path).exists());
    }
    Ok(())
}

/// Corrupt/oversized/symlink intents cannot manufacture a known identity or authorize new work.
#[tokio::test]
async fn corrupt_and_replaced_intents_fail_closed_without_deleting_replacements(
) -> Result<(), Box<dyn std::error::Error>> {
    for mode in ["short", "oversized", "symlink"] {
        let fixture = Fixture::new("normal")?;
        let path = Path::new(&fixture.settings.intent_path);
        if mode == "symlink" {
            let target = fixture.directory.path().join("preserve");
            fs::write(&target, b"preserve")?;
            std::os::unix::fs::symlink(&target, path)?;
        } else {
            fs::write(path, vec![0u8; if mode == "short" { 3 } else { 41 }])?;
        }
        let before = fs::read(path)?;
        let Err(NGError::NetworkProbe(pending)) = fixture.probe()?.run().await else {
            return Err("corrupt intent was replayed".into());
        };
        assert_eq!(pending.stage, ProbeStage::Recovery);
        assert_eq!(pending.identity, None);
        assert_eq!(pending.wdev, None);
        assert!(pending.recovery_pending);
        assert!(fixture.commands()?.is_empty());
        assert_eq!(fs::read(path)?, before);
    }
    let fixture = Fixture::new("normal")?;
    let path = Path::new(&fixture.settings.intent_path);
    let journal = Journal::start(path, 123)?;
    let saved = fixture.directory.path().join("original.intent");
    fs::rename(path, &saved)?;
    fs::write(path, b"preserve replacement")?;
    assert_eq!(
        journal.finish().map_err(|fault| fault.reason),
        Err(ProbeReason::Journal)
    );
    assert_eq!(fs::read(path)?, b"preserve replacement");
    assert!(saved.is_file());
    Ok(())
}

/// Invalid externally loaded limits/path refuse before any physical native probe is possible.
#[tokio::test]
async fn invalid_probe_settings_are_rejected_before_effects(
) -> Result<(), Box<dyn std::error::Error>> {
    for (business, cleanup, path) in [
        (0, 1, "x"),
        (300_001, 1, "x"),
        (1, 0, "x"),
        (1, 30_001, "x"),
        (1, 1, ""),
        (1, 1, "a\0b"),
    ] {
        let mut fixture = Fixture::new("normal")?;
        fixture.settings.timeout_ms = business;
        fixture.settings.cleanup_timeout_ms = cleanup;
        fixture.settings.intent_path = path.into();
        assert!(matches!(
            fixture.probe(),
            Err(NGError::ConfigurationError(_))
        ));
        assert!(fixture.commands()?.is_empty());
    }
    Ok(())
}

/// Kernel absence cannot retire uncertainty while actual child/group retirement is unconfirmed.
#[tokio::test]
async fn unconfirmed_native_child_retirement_keeps_intent_despite_current_kernel_absence(
) -> Result<(), Box<dyn std::error::Error>> {
    for (kill, wait) in [
        (Some(nix::libc::EPERM), None),
        (None, Some(nix::libc::ECHILD)),
        (Some(nix::libc::EPERM), Some(nix::libc::ECHILD)),
    ] {
        let fixture = Fixture::new("normal")?;
        let mut probe = fixture.probe()?;
        let mut fault = ProbeFault::new(ProbeReason::Native, Some(nix::libc::ECHILD));
        fault.kill_error = kill.and_then(NonZeroI32::new);
        fault.wait_error = wait.and_then(NonZeroI32::new);
        probe.create_failure = Some(child::Failure {
            fault,
            spawned: true,
        });
        let Err(NGError::NetworkProbe(error)) = probe.run().await else {
            return Err("unconfirmed child was treated as retired".into());
        };
        assert_eq!(error.stage, ProbeStage::Create);
        assert_eq!(error.primary, fault);
        assert!(error.recovery_pending);
        assert!(Path::new(&fixture.settings.intent_path).is_file());
        let before = fixture.commands()?;
        assert_eq!(before.lines().count(), 1);
        let Err(NGError::NetworkProbe(pending)) = fixture.probe()?.run().await else {
            return Err("unconfirmed child was replayed".into());
        };
        assert_eq!(pending.stage, ProbeStage::Recovery);
        assert_eq!(fixture.commands()?, before);
    }
    Ok(())
}

/// Zero/partial headroom refuses before effects and recovers in the same original domain.
#[tokio::test]
async fn probe_admission_refuses_before_native_create_then_recovers_without_new_domain(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new("normal")?;
    let original = fixture.gate.original.clone();
    let baseline = original.used_bytes();
    for headroom in [0, 1024] {
        let held = original
            .reserve(original.limit() - original.used_bytes() - headroom)
            .ok_or("pressure admission failed")?;
        assert!(matches!(
            fixture.probe(),
            Err(NGError::NetworkAdmission(
                ng_gateway_domain::error::network::NetworkAdmissionError::Capacity(_)
            ))
        ));
        assert!(fixture.commands()?.is_empty());
        assert!(!Path::new(&fixture.settings.intent_path).exists());
        drop(held);
        assert_eq!(original.used_bytes(), baseline);
    }
    assert!(fixture.probe()?.run().await?);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
