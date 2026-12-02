//! One accepted temporary AP owns creation, identity, activation, cleanup and uncertainty.

mod child;
mod identity;
mod journal;
#[cfg(any(target_os = "linux", all(test, unix)))]
mod link;
#[cfg(test)]
#[path = "../../../../tests/unit/network/capability/probe.rs"]
mod tests;

use self::{identity::Identity, journal::Journal};
use crate::network::platform::settings_data;
use ng_gateway_domain::{
    error::{
        network::{ProbeFailure, ProbeFault, ProbeReason, ProbeStage},
        NGError, NGResult,
    },
    settings::NetworkProbeSettings,
    web::input::RequestInput,
};
use ng_gateway_runtime::admission::{output::Output, ByteLease};
use nix::{errno::Errno, net::if_::if_nametoindex};
use std::{
    ffi::OsString,
    fmt::Write,
    io,
    num::{NonZeroI32, NonZeroU32, NonZeroU64},
    path::Path,
    time::{Duration, Instant},
};

/// All physical work stays in the existing accepted native callback; no waiter owns retirement.
pub(super) struct Probe<'a> {
    /// Actual request/startup input and its process data domain, never a fabricated HTTP arrival.
    receiving: &'a RequestInput<()>,
    /// The real host output owner fences business work and wakes cancellation/deadline waits.
    owner: Output,
    /// Business time always starts at the original entry and respects any earlier deadline.
    deadline: Instant,
    /// Cleanup authority is accepted before creation, independently of business publication.
    cleanup_time: Duration,
    /// Process-owned validated settings retain the configured durable path.
    settings: &'a NetworkProbeSettings,
    /// The actual tool path can be replaced only by module-local behavioral fixtures.
    iw: &'a Path,
    /// Native create operates on the caller's existing STA interface.
    sta: &'a str,
    /// Identity must refer to this exact expected phy.
    phy: &'a str,
    /// A random short name never depends on the STA name's length.
    name: String,
    /// Fixed identity is copied by value into durable/error representations.
    identity: u64,
    /// Maximum-width wdev text backing is admitted before any possible physical effect.
    wdev_text: String,
    /// Linux activation addresses the confirmed ifindex rather than a possibly replaced name.
    #[cfg(target_os = "linux")]
    link: link::Link,
    /// Host fixtures substitute only the OS link operation, preserving the actual probe owner.
    #[cfg(test)]
    link_command: Option<&'a Path>,
    /// Local failure injection exercises an unconfirmed native observation without global hooks.
    #[cfg(test)]
    create_failure: Option<child::Failure>,
    /// Retire all receiving fields before releasing their original-domain admission.
    _credit: ByteLease,
}

impl<'a> Probe<'a> {
    /// Admit all work/cleanup backing and derive the original business deadline before effects.
    pub fn prepare(
        receiving: &'a RequestInput<()>,
        settings: &'a NetworkProbeSettings,
        sta: &'a str,
        phy: &'a str,
    ) -> NGResult<Self> {
        settings.validate()?;
        receiving.check().map_err(NGError::network_admission)?;
        let owner = receiving
            .origin()
            .output_owner()
            .map_err(NGError::network_admission)?;
        owner.check_output().map_err(NGError::network_admission)?;
        let original = receiving.origin().allocation_budget();
        if !original.is_same_domain(owner.allocation_budget()) {
            return Err(NGError::DataAdmission);
        }
        let deadline = receiving
            .origin()
            .received_at()
            .checked_add(Duration::from_millis(settings.timeout_ms))
            .ok_or(NGError::DataAdmission)?;
        let deadline = receiving
            .origin()
            .deadline()
            .map_or(deadline, |earlier| earlier.min(deadline));
        let mut credit = ByteLease::new(original.clone());
        // Read-only info has a complete 4096-byte receiver plus one overflow sentinel. Native
        // route-netlink has one 8192-byte ACK stage. Fixed intent/error stages do not grow.
        let command_records = std::mem::size_of::<OsString>()
            .checked_mul(10)
            .and_then(|value| value.checked_add(std::mem::size_of::<tokio::process::Command>()))
            .ok_or(NGError::DataAdmission)?;
        let text = sta
            .len()
            .checked_add(phy.len())
            .and_then(|value| value.checked_add(128))
            .and_then(|value| {
                settings
                    .intent_path
                    .len()
                    .checked_mul(4)
                    .and_then(|path| value.checked_add(path))
            })
            .and_then(|value| value.checked_mul(2))
            .ok_or(NGError::DataAdmission)?;
        let total = command_records
            .checked_add(text)
            .and_then(|value| value.checked_mul(6))
            .and_then(|value| {
                value.checked_add(
                    child::IDENTITY_BYTES + 1 + 8192 + 3 * 40 + std::mem::size_of::<Self>() + 18,
                )
            })
            .ok_or(NGError::DataAdmission)?;
        if !credit.grow(total) {
            return Err(NGError::network_admission(
                io::ErrorKind::OutOfMemory.into(),
            ));
        }
        let identity = (uuid::Uuid::new_v4().as_u128() & 0xffff_ffff_ffff) as u64;
        let name = settings_data::formatted(&mut credit, format_args!("ngp{identity:012x}"))
            .map_err(NGError::network_admission)?;
        let mut wdev_text = String::new();
        wdev_text
            .try_reserve_exact(18)
            .map_err(|_| NGError::network_admission(io::ErrorKind::OutOfMemory.into()))?;
        if wdev_text.capacity() != 18 {
            return Err(NGError::DataAdmission);
        }
        #[cfg(target_os = "linux")]
        let link = link::Link::open().map_err(|error| {
            failure(
                identity,
                None,
                ProbeStage::Intent,
                ProbeFault::new(ProbeReason::Native, error.raw_os_error()),
                None,
                false,
            )
        })?;
        Ok(Self {
            receiving,
            owner,
            deadline,
            cleanup_time: Duration::from_millis(settings.cleanup_timeout_ms),
            settings,
            iw: Path::new("iw"),
            sta,
            phy,
            name,
            identity,
            wdev_text,
            _credit: credit,
            #[cfg(target_os = "linux")]
            link,
            #[cfg(test)]
            link_command: None,
            #[cfg(test)]
            create_failure: None,
        })
    }

    /// Capture the existing business refusal without allocating a diagnostic or renewing time.
    fn business(&self) -> Result<(), ProbeFault> {
        self.receiving
            .check()
            .and_then(|()| self.owner.check_output())
            .map_err(|error| {
                ProbeFault::new(ProbeReason::Interrupted(error.kind()), error.raw_os_error())
            })?;
        if Instant::now() >= self.deadline {
            return Err(ProbeFault::new(ProbeReason::Deadline, None));
        }
        Ok(())
    }

    /// A unique name must be absent before creation; a collision never authorizes deletion.
    fn absent(&self) -> Result<bool, ProbeFault> {
        match if_nametoindex(self.name.as_str()) {
            Ok(_) => Ok(false),
            Err(Errno::ENODEV | Errno::ENXIO) => Ok(true),
            Err(error) => Err(ProbeFault::new(ProbeReason::Native, Some(error as i32))),
        }
    }

    /// Preserve the original create-and-activate semantics, with explicit real retirement.
    pub async fn run(mut self) -> NGResult<bool> {
        self.business().map_err(|fault| {
            failure(self.identity, None, ProbeStage::Create, fault, None, false)
        })?;
        if !self
            .absent()
            .map_err(|fault| failure(self.identity, None, ProbeStage::Create, fault, None, false))?
        {
            return Err(failure(
                self.identity,
                None,
                ProbeStage::Create,
                ProbeFault::new(ProbeReason::Identity, None),
                None,
                false,
            )
            .into());
        }
        let mut journal = Journal::start(Path::new(&self.settings.intent_path), self.identity)?;
        let mut bytes = [0u8; child::IDENTITY_BYTES + 1];
        let created = child::run(
            self.iw,
            &[
                "dev",
                self.sta,
                "interface",
                "add",
                &self.name,
                "type",
                "__ap",
            ],
            Some(&self.owner),
            self.deadline,
            &mut bytes,
            false,
        )
        .await;
        #[cfg(test)]
        let created = self.create_failure.take().map_or(created, Err);
        if let Err(error) = created {
            // A never-spawned child cannot have created an interface. For an observed native
            // rejection, kernel absence is also a real no-effect witness. Interrupted/unknown
            // creation is retained durably; a name alone never becomes deletion authority.
            let absent = !error.spawned
                || (error.fault.reason == ProbeReason::Native
                    && error.fault.kill_error.is_none()
                    && error.fault.wait_error.is_none()
                    && self.absent() == Ok(true));
            let cleanup = absent.then(|| journal.finish()).and_then(Result::err);
            return Err(failure(
                self.identity,
                None,
                ProbeStage::Create,
                error.fault,
                cleanup,
                !absent || cleanup.is_some(),
            )
            .into());
        }

        let mut primary = None;
        let mut cleanup_deadline = None;
        // First use the original business lifetime. If interrupted, cleanup may retry this
        // read-only identity query within one preaccepted retirement deadline. That retry can
        // neither create/activate an interface nor renew business time or publish a capability.
        let length = child::run(
            self.iw,
            &["dev", &self.name, "info"],
            Some(&self.owner),
            self.deadline,
            &mut bytes,
            true,
        )
        .await;
        let length = match length {
            Err(error)
                if matches!(
                    error.fault.reason,
                    ProbeReason::Interrupted(_) | ProbeReason::Deadline
                ) =>
            {
                primary = Some((ProbeStage::Identity, error.fault));
                let deadline = Instant::now() + self.cleanup_time;
                cleanup_deadline = Some(deadline);
                child::run(
                    self.iw,
                    &["dev", &self.name, "info"],
                    None,
                    deadline,
                    &mut bytes,
                    true,
                )
                .await
            }
            other => other,
        };
        let confirmed = match length {
            Ok(length) => Identity::parse(&bytes[..length], &self.name, self.phy)
                .ok_or_else(|| ProbeFault::new(ProbeReason::Identity, None)),
            Err(error) => Err(error.fault),
        };
        let confirmed = match confirmed {
            Ok(value) => value,
            Err(fault) => {
                let (stage, primary) = primary.unwrap_or_else(|| {
                    (ProbeStage::Identity, self.business().err().unwrap_or(fault))
                });
                return Err(failure(
                    self.identity,
                    None,
                    stage,
                    primary,
                    (primary != fault).then_some(fault),
                    true,
                )
                .into());
            }
        };
        // The already admitted maximum-width receiver never grows during cleanup.
        write!(&mut self.wdev_text, "0x{:x}", confirmed.wdev).map_err(|_| {
            failure(
                self.identity,
                Some(confirmed),
                ProbeStage::Identity,
                ProbeFault::new(ProbeReason::Identity, None),
                None,
                true,
            )
        })?;
        let intent_error = journal
            .record(Some(confirmed))
            .err()
            .map(|error| error.raw_os_error().unwrap_or(-1));
        if let Some(code) = intent_error {
            primary.get_or_insert((
                ProbeStage::Intent,
                ProbeFault::new(ProbeReason::Journal, Some(code)),
            ));
        }
        let mut concurrent = false;
        if primary.is_none() {
            match self.activate(confirmed, &mut bytes).await {
                Ok(()) => concurrent = true,
                // Native EBUSY/EOPNOTSUPP is a real negative capability observation only after
                // the exact temporary interface has been acknowledged and actually tried.
                Err(fault)
                    if fault.reason == ProbeReason::Native
                        && matches!(
                            fault.code.map(NonZeroI32::get),
                            Some(nix::libc::EBUSY | nix::libc::EOPNOTSUPP)
                        ) => {}
                Err(fault) => primary = Some((ProbeStage::Activate, fault)),
            }
        }
        let cleanup_deadline =
            cleanup_deadline.unwrap_or_else(|| Instant::now() + self.cleanup_time);
        // iw explicitly supports a wdev selector for its interface delete command. Reusing a
        // name (or passing an ifindex to `iw dev`) could target another interface; neither is used.
        let retired = child::run(
            self.iw,
            &["wdev", &self.wdev_text, "del"],
            None,
            cleanup_deadline,
            &mut bytes,
            false,
        )
        .await
        .map_err(|error| error.fault);
        let cleanup = match retired {
            Ok(_) => journal.finish().err(),
            Err(fault) => Some(fault),
        };
        if let Some(fault) = cleanup {
            let (stage, original) = primary.unwrap_or((ProbeStage::Cleanup, fault));
            let mut error = failure(
                self.identity,
                Some(confirmed),
                stage,
                original,
                primary.map(|_| fault),
                true,
            );
            error.intent_error = intent_error.and_then(NonZeroI32::new);
            return Err(error.into());
        }
        if let Some((stage, fault)) = primary {
            let mut error = failure(self.identity, Some(confirmed), stage, fault, None, false);
            error.intent_error = intent_error.and_then(NonZeroI32::new);
            return Err(error.into());
        }
        self.business().map_err(|fault| {
            failure(
                self.identity,
                Some(confirmed),
                ProbeStage::Activate,
                fault,
                None,
                false,
            )
        })?;
        Ok(concurrent)
    }

    /// Bring up only the captured index; fixtures preserve all surrounding owner transitions.
    async fn activate(
        &self,
        confirmed: Identity,
        bytes: &mut [u8; child::IDENTITY_BYTES + 1],
    ) -> Result<(), ProbeFault> {
        self.business()?;
        #[cfg(test)]
        if let Some(program) = self.link_command {
            return child::run(
                program,
                &["up", &self.wdev_text],
                Some(&self.owner),
                self.deadline,
                bytes,
                false,
            )
            .await
            .map(|_| ())
            .map_err(|error| error.fault);
        }
        #[cfg(not(test))]
        let _ = bytes;
        #[cfg(target_os = "linux")]
        {
            self.link
                .up(confirmed.ifindex, &self.owner, self.deadline)
                .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = confirmed;
            Err(ProbeFault::new(ProbeReason::Native, None))
        }
    }
}

/// Keep both outcomes and exact ownership metadata in a fixed typed error.
fn failure(
    identity: u64,
    confirmed: Option<Identity>,
    stage: ProbeStage,
    primary: ProbeFault,
    cleanup: Option<ProbeFault>,
    recovery_pending: bool,
) -> ProbeFailure {
    ProbeFailure {
        identity: Some(identity),
        ifindex: confirmed.and_then(|value| NonZeroU32::new(value.ifindex)),
        wdev: confirmed.and_then(|value| NonZeroU64::new(value.wdev)),
        stage,
        primary,
        cleanup,
        intent_error: None,
        recovery_pending,
    }
}
