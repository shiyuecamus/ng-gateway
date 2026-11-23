//! One original native AP service operation owns real systemd jobs and durable uncertainty.
//!
//! Method acknowledgement is not completion. The same bounded receiver, original deadline,
//! accepted cleanup grace and persistent intent survive partial failure and caller cancellation.

mod bus;
mod journal;
#[cfg(all(test, target_os = "linux"))]
#[path = "../../tests/unit/network/ap_manager/native.rs"]
mod native_tests;

use bus::{Bus, Snapshot, State};
use journal::{Journal, State as JournalState};
use ng_gateway_error::{
    network::{
        ApJobResult, ApServiceAction as Action, ApServiceEvidence, ApServiceFailure,
        ApServiceFault as Fault, ApServiceReason as Reason, ApServiceStage as Phase,
        ApServiceUnit as Unit,
    },
    NGError, NGResult,
};
use ng_gateway_models::{settings::NetworkServiceSettings, web::input::RequestInput};
use std::{
    io,
    num::{NonZeroI32, NonZeroU32},
};

/// Actual setup unit retains its interface owner after successful oneshot completion.
pub const AP_SETUP_UNIT: &str = Unit::Setup.name();
/// The AP beacon/authentication unit.
pub const HOSTAPD_UNIT: &str = Unit::Hostapd.name();
/// The AP DHCP/DNS unit.
pub const DNSMASQ_UNIT: &str = Unit::Dnsmasq.name();
/// Installed AP units in actual dependency order.
pub const AP_UNITS: [&str; 3] = [AP_SETUP_UNIT, HOSTAPD_UNIT, DNSMASQ_UNIT];

/// All observations remain known states; an IPC failure cannot fabricate an inactive success.
#[derive(Debug, Clone, Copy)]
pub struct ApServiceStatus {
    /// RemainAfterExit setup must actually be active.
    pub setup_active: bool,
    /// Actual hostapd state.
    pub hostapd_active: bool,
    /// Actual dnsmasq state.
    pub dnsmasq_active: bool,
}
impl ApServiceStatus {
    /// Complete stack activation requires all three actual units.
    pub fn all_active(&self) -> bool {
        self.setup_active && self.hostapd_active && self.dnsmasq_active
    }
    /// Radio broadcasting is separate from complete DHCP/interface stack readiness.
    pub fn ap_broadcasting(&self) -> bool {
        self.hostapd_active
    }
}

/// A real native operation cannot silently retire after acknowledgement or waiter abandonment.
/// The caller commits only after its file/status work succeeds; Drop retains an unresolved intent.
pub struct ApServiceManager<'a> {
    bus: Bus<'a>,
    journal: Journal,
    state: JournalState,
    failure: ApServiceFailure,
    primary: Option<Fault>,
    cleanup: [Option<Fault>; 3],
    subscription: Option<Fault>,
    metadata: Option<Fault>,
    reload_owned: bool,
    retired: bool,
}

impl<'a> ApServiceManager<'a> {
    /// Prepare all original-domain receiving/error/path capacity before a possible native send.
    pub fn receive(
        context: &'a RequestInput<()>,
        connection: &'a zbus::Connection,
        settings: &NetworkServiceSettings,
    ) -> NGResult<Self> {
        settings.validate()?;
        context
            .check()
            .map_err(crate::network::platform::input_failure)?;
        let original = context.origin().allocation_budget();
        let failure =
            ApServiceFailure::reserve(original).map_err(crate::network::platform::input_failure)?;
        let journal = Journal::reserve(original, &settings.intent_path)
            .map_err(crate::network::platform::input_failure)?;
        let bus = Bus::receive(context, connection, settings)
            .map_err(crate::network::platform::input_failure)?;
        Ok(Self {
            bus,
            journal,
            state: JournalState::default(),
            failure,
            primary: None,
            cleanup: [None; 3],
            subscription: None,
            metadata: None,
            reload_owned: false,
            retired: false,
        })
    }

    /// Persist the exact requested/accepted/pending native scope with its independently typed errno.
    fn record(&mut self, unit: Option<Unit>, action: Action, stage: Phase) -> Result<(), Fault> {
        self.journal.record(&self.state).map_err(|error| {
            let mut value = Fault::new(unit, action, stage, Reason::Native(error.kind()), None);
            value.code = error.raw_os_error().and_then(NonZeroI32::new);
            value
        })
    }

    /// Read a bounded known state; only a native NoSuchUnit means a known inactive unloaded unit.
    async fn snapshot(&mut self, unit: Unit, cleanup: bool) -> Result<Snapshot, Fault> {
        match self.bus.snapshot(unit, cleanup).await {
            Ok(value) => Ok(value),
            Err(Reason::Missing) => Ok(Snapshot {
                state: State::Inactive,
                job: 0,
            }),
            Err(reason) => Err(Fault::new(
                Some(unit),
                Action::Observe,
                Phase::Observe,
                reason,
                None,
            )),
        }
    }

    /// Status is read-only and keeps the original deadline/data receiver through every reply.
    pub async fn status(&mut self) -> NGResult<ApServiceStatus> {
        let values = self.observations(false).await.map_err(NGError::from)?;
        Ok(ApServiceStatus {
            setup_active: values[0].state == State::Active,
            hostapd_active: values[1].state == State::Active,
            dnsmasq_active: values[2].state == State::Active,
        })
    }

    /// Fixed snapshots preserve preexisting active units and jobs before the control scope is claimed.
    async fn observations(&mut self, cleanup: bool) -> Result<[Snapshot; 3], Fault> {
        let mut values = [Snapshot {
            state: State::Inactive,
            job: 0,
        }; 3];
        for unit in Unit::ALL {
            values[unit.index()] = self.snapshot(unit, cleanup).await?;
        }
        Ok(values)
    }

    /// Subscription and the durable exclusive intent precede every possible job send.
    async fn begin(&mut self, action: Action) -> Result<(), Fault> {
        self.bus
            .scope
            .check(false)
            .map_err(|reason| Fault::new(None, action, Phase::Prepare, reason, None))?;
        self.journal.ensure_clear().map_err(|error| {
            Fault::new(
                None,
                action,
                Phase::Intent,
                if error.kind() == io::ErrorKind::AlreadyExists {
                    Reason::Pending
                } else {
                    Reason::Native(error.kind())
                },
                None,
            )
        })?;
        let snapshots = self.observations(false).await?;
        for unit in Unit::ALL {
            let value = snapshots[unit.index()];
            if value.job != 0 || value.state == State::Transition {
                return Err(Fault::new(
                    Some(unit),
                    action,
                    Phase::Prepare,
                    Reason::Busy,
                    NonZeroU32::new(value.job).map(NonZeroU32::get),
                ));
            }
            if value.state == State::Active {
                self.state.before |= unit.bit();
            }
        }
        self.bus
            .listen()
            .await
            .map_err(|reason| Fault::new(None, action, Phase::Subscribe, reason, None))?;
        self.bus
            .scope
            .check(false)
            .map_err(|reason| Fault::new(None, action, Phase::Intent, reason, None))?;
        self.journal.begin(&self.state).map_err(|error| {
            let mut value = Fault::new(
                None,
                action,
                Phase::Intent,
                Reason::Native(error.kind()),
                None,
            );
            value.code = error.raw_os_error().and_then(NonZeroI32::new);
            value
        })
    }

    /// A known acknowledgement/result updates only its own native identity and original journal.
    async fn job(&mut self, unit: Unit, action: Action, cleanup: bool) -> Result<(), Fault> {
        let before = self.snapshot(unit, cleanup).await?;
        if before.job != 0 {
            return Err(Fault::new(
                Some(unit),
                action,
                Phase::Send,
                Reason::Busy,
                Some(before.job),
            ));
        }
        self.bus
            .scope
            .check(cleanup)
            .map_err(|reason| Fault::new(Some(unit), action, Phase::Send, reason, None))?;
        let bit = unit.bit();
        let index = unit.index();
        self.state.attempted |= bit;
        self.state.pending |= bit;
        self.state.jobs[index].action = action as u8;
        if let Err(error) = self.record(Some(unit), action, Phase::Intent) {
            self.state.pending &= !bit;
            return Err(error);
        }
        let id = match self.bus.enqueue(unit, action, cleanup).await {
            Ok(id) => id,
            Err(reason) => {
                if matches!(reason, Reason::Denied | Reason::Missing | Reason::Busy) {
                    self.state.pending &= !bit;
                    if let Err(error) = self.record(Some(unit), action, Phase::Intent) {
                        self.metadata = Some(error);
                    }
                }
                return Err(Fault::new(Some(unit), action, Phase::Send, reason, None));
            }
        };
        self.state.accepted |= bit;
        if cleanup {
            self.state.jobs[index].cleanup = id;
        } else {
            self.state.jobs[index].original = id;
        }
        if action == Action::Start && self.state.before & bit == 0 {
            self.state.changed |= bit;
        }
        if action == Action::Restart && !cleanup {
            self.reload_owned = true;
        }
        self.record(Some(unit), action, Phase::Intent)?;
        let result = self
            .bus
            .completed(unit, id, cleanup)
            .await
            .map_err(|reason| Fault::new(Some(unit), action, Phase::Complete, reason, Some(id)))?;
        self.state.pending &= !bit;
        self.state.jobs[index].result = result as u8 + 1;
        self.record(Some(unit), action, Phase::Intent)?;
        if result != ApJobResult::Done {
            return Err(Fault::new(
                Some(unit),
                action,
                Phase::Complete,
                Reason::Job(result),
                Some(id),
            ));
        }
        let actual = self.snapshot(unit, cleanup).await?;
        let expected = if action == Action::Stop {
            State::Inactive
        } else {
            State::Active
        };
        if actual.job != 0 || actual.state != expected {
            return Err(Fault::new(
                Some(unit),
                action,
                Phase::Verify,
                Reason::State,
                Some(id),
            ));
        }
        Ok(())
    }

    /// Each requested start reaches its own successful terminal job before the next unit is queued.
    pub async fn start_all(&mut self) -> NGResult<()> {
        let value = self.start().await;
        if let Err(error) = value {
            self.primary = Some(error);
            return Err(error.into());
        }
        Ok(())
    }
    async fn start(&mut self) -> Result<(), Fault> {
        self.begin(Action::Start).await?;
        for unit in Unit::ALL {
            if self.state.before & unit.bit() == 0 {
                self.job(unit, Action::Start, false).await?;
            }
        }
        for unit in Unit::ALL {
            let value = self.snapshot(unit, false).await?;
            if value.state != State::Active || value.job != 0 {
                return Err(Fault::new(
                    Some(unit),
                    Action::Start,
                    Phase::Verify,
                    Reason::State,
                    None,
                ));
            }
        }
        Ok(())
    }

    /// Every reverse-order stop is attempted; native failures are not downgraded to an Ok result.
    pub async fn stop_all(&mut self) -> NGResult<()> {
        if let Err(error) = self.begin(Action::Stop).await {
            self.primary = Some(error);
            return Err(error.into());
        }
        for unit in Unit::ALL.into_iter().rev() {
            match self.snapshot(unit, false).await {
                Ok(value) if value.state == State::Inactive && value.job == 0 => continue,
                Ok(_) => {}
                Err(error) => {
                    self.primary.get_or_insert(error);
                    self.cleanup[unit.index()] = Some(error);
                    continue;
                }
            }
            if let Err(error) = self.job(unit, Action::Stop, false).await {
                self.primary.get_or_insert(error);
                self.cleanup[unit.index()] = Some(error);
            }
        }
        if self.primary.is_some() {
            return Err(self.evidence().into());
        }
        Ok(())
    }

    /// A restart waits for its own accepted job, not an older ActiveState observation.
    pub async fn restart_hostapd(&mut self) -> NGResult<()> {
        let value = async {
            self.begin(Action::Restart).await?;
            self.job(Unit::Hostapd, Action::Restart, false).await
        }
        .await;
        if let Err(error) = value {
            self.primary = Some(error);
            return Err(error.into());
        }
        Ok(())
    }

    /// Caller file/status work must succeed before this actual job owner is committed.
    pub async fn commit(&mut self) -> NGResult<()> {
        if let Err(reason) = self.bus.scope.check(false) {
            let error = Fault::new(None, Action::Observe, Phase::Retire, reason, None);
            self.primary = Some(error);
            return Err(error.into());
        }
        if self.state.pending != 0 || self.primary.is_some() {
            return Err(self.evidence().into());
        }
        self.state.decision = 1;
        self.retire().await
    }

    /// Independent cleanup uses only its preaccepted scope/grace and never a fresh original input.
    pub async fn rollback(&mut self) -> NGResult<()> {
        if self.retired {
            return Ok(());
        }
        if !self.journal.pending() {
            if let Err(reason) = self.bus.retire().await {
                self.subscription = Some(Fault::new(
                    None,
                    Action::Observe,
                    Phase::Retire,
                    reason,
                    None,
                ));
                return Err(self.evidence().into());
            }
            self.retired = true;
            return Ok(());
        }
        for unit in Unit::ALL {
            if self.state.pending & unit.bit() == 0 {
                continue;
            }
            let slot = self.state.jobs[unit.index()];
            let id = if slot.cleanup != 0 {
                slot.cleanup
            } else {
                slot.original
            };
            if id == 0 {
                continue;
            }
            let cancel = self.bus.cancel(id).await;
            match self.bus.completed(unit, id, true).await {
                Ok(result) => {
                    self.state.pending &= !unit.bit();
                    self.state.jobs[unit.index()].result = result as u8 + 1;
                    if let Err(error) = self.record(Some(unit), Action::Cancel, Phase::Intent) {
                        self.metadata = Some(error);
                    }
                }
                Err(reason) => {
                    self.cleanup[unit.index()] = Some(Fault::new(
                        Some(unit),
                        Action::Cancel,
                        Phase::Rollback,
                        reason,
                        Some(id),
                    ));
                    if let Err(reason) = cancel {
                        self.metadata = Some(Fault::new(
                            Some(unit),
                            Action::Cancel,
                            Phase::Rollback,
                            reason,
                            Some(id),
                        ));
                    }
                }
            }
        }
        for unit in Unit::ALL.into_iter().rev() {
            if self.state.changed & unit.bit() == 0 || self.state.pending & unit.bit() != 0 {
                continue;
            }
            match self.job(unit, Action::Stop, true).await {
                Ok(()) => self.state.changed &= !unit.bit(),
                Err(error) => self.cleanup[unit.index()] = Some(error),
            }
        }
        if self.reload_owned && self.state.pending & Unit::Hostapd.bit() == 0 {
            if let Err(error) = self.job(Unit::Hostapd, Action::Restart, true).await {
                self.cleanup[Unit::Hostapd.index()] = Some(error);
            } else {
                self.reload_owned = false;
            }
        }
        if self.state.pending != 0
            || self.state.changed != 0
            || self.cleanup.iter().any(Option::is_some)
            || self.metadata.is_some()
        {
            return Err(self.evidence().into());
        }
        self.state.decision = 2;
        self.retire().await
    }

    /// Retirement waits for the public native receiver cleanup before removing its durable fence.
    async fn retire(&mut self) -> NGResult<()> {
        if let Err(reason) = self.bus.retire().await {
            self.subscription = Some(Fault::new(
                None,
                Action::Observe,
                Phase::Retire,
                reason,
                None,
            ));
            return Err(self.evidence().into());
        }
        if let Err(error) = self.journal.retire(&self.state) {
            let mut value = Fault::new(
                None,
                Action::Observe,
                Phase::Retire,
                Reason::Native(error.kind()),
                None,
            );
            value.code = error.raw_os_error().and_then(NonZeroI32::new);
            self.metadata = Some(value);
            return Err(self.evidence().into());
        }
        self.retired = true;
        Ok(())
    }

    /// One immutable admitted tree keeps initial and every independent cleanup outcome.
    fn evidence(&self) -> ApServiceFailure {
        let primary = self
            .primary
            .or_else(|| self.cleanup.iter().flatten().copied().next())
            .or(self.metadata)
            .or(self.subscription)
            .unwrap_or_else(|| {
                Fault::new(
                    None,
                    Action::Observe,
                    Phase::Rollback,
                    Reason::Pending,
                    None,
                )
            });
        self.failure.clone().record(ApServiceEvidence {
            primary,
            cleanup: self.cleanup,
            subscription: self.subscription,
            metadata: self.metadata,
            active_before: self.state.before,
            accepted: self.state.accepted,
            pending: self.state.pending,
            recovery_pending: self.journal.pending(),
        })
    }
}
