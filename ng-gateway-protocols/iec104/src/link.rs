//! Explicit STARTDT/STOPDT/TESTFR obligations driven by caller time and completed writes.

use crate::frame::Function;
use std::time::Duration;

/// Invalid link transitions cannot extend a deadline or change data-transfer permission.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    /// t1/t3 must be positive durations.
    #[error("invalid IEC104 link timing")]
    Configuration,
    /// A second activation cannot replace an outstanding confirmation obligation.
    #[error("IEC104 link activation already pending")]
    Pending,
    /// Confirmation has no corresponding completed local activation.
    #[error("IEC104 link confirmation is unsolicited")]
    Confirmation,
    /// The matching activation's t1 bound elapsed before confirmation arrived.
    #[error("IEC104 link confirmation arrived after t1")]
    Expired,
    /// The caller supplied time before the last actual transition.
    #[error("IEC104 link monotonic input moved backward")]
    Time,
}

/// Read-only due work never represents a sent activation or accepted confirmation.
#[derive(Debug, PartialEq, Eq)]
pub enum Due {
    /// No link frame or expiry action is required.
    None,
    /// Idle t3 requires a prospective TESTFR activation.
    Test,
    /// A completed activation lacked its matching confirmation within t1.
    Expired(Function),
}

/// Association-local link permission and three independent confirmation obligations.
pub struct Link {
    t1: Duration,
    t3: Duration,
    last_activity: Duration,
    last_transition: Duration,
    start: Option<Duration>,
    stop: Option<Duration>,
    test: Option<Duration>,
    active: bool,
}

impl Link {
    /// A new TCP association starts inactive; t0 remains owned by transport establishment.
    pub fn new(t1: Duration, t3: Duration, now: Duration) -> Result<Self, Error> {
        if t1.is_zero() || t3.is_zero() {
            return Err(Error::Configuration);
        }
        Ok(Self {
            t1,
            t3,
            last_activity: now,
            last_transition: now,
            start: None,
            stop: None,
            test: None,
            active: false,
        })
    }
    /// Data transfer permission is independent of local queue admission.
    pub fn active(&self) -> bool {
        self.active
    }
    /// Received valid traffic refreshes idle time without granting a confirmation.
    pub fn traffic(&mut self, now: Duration) -> Result<(), Error> {
        if now < self.last_transition {
            return Err(Error::Time);
        }
        self.last_activity = now;
        self.last_transition = now;
        Ok(())
    }
    /// Check before sending; this cannot itself arm or reset a confirmation deadline.
    pub fn prepare(&self, function: Function) -> Result<(), Error> {
        let pending = match function {
            Function::StartActivation => self.start,
            Function::StopActivation => self.stop,
            Function::TestActivation => self.test,
            _ => None,
        };
        if pending.is_some() {
            return Err(Error::Pending);
        }
        Ok(())
    }
    /// Only a completed local U-frame write changes the protocol obligation.
    pub fn written(&mut self, function: Function, now: Duration) -> Result<(), Error> {
        if now < self.last_transition {
            return Err(Error::Time);
        }
        self.prepare(function)?;
        match function {
            Function::StartActivation => self.start = Some(now),
            Function::StopActivation => self.stop = Some(now),
            Function::TestActivation => self.test = Some(now),
            Function::StartConfirmation => self.active = true,
            Function::StopConfirmation => self.active = false,
            Function::TestConfirmation => {}
        }
        self.last_activity = now;
        self.last_transition = now;
        Ok(())
    }
    /// A received confirmation must match an exact prior completed activation in this association.
    pub fn confirmed(&mut self, function: Function, now: Duration) -> Result<(), Error> {
        if now < self.last_transition {
            return Err(Error::Time);
        }
        let sent = match function {
            Function::StartConfirmation => self.start,
            Function::StopConfirmation => self.stop,
            Function::TestConfirmation => self.test,
            _ => None,
        }
        .ok_or(Error::Confirmation)?;
        if now.saturating_sub(sent) >= self.t1 {
            return Err(Error::Expired);
        }
        match function {
            Function::StartConfirmation if self.start.is_some() => {
                self.start = None;
                self.active = true;
            }
            Function::StopConfirmation if self.stop.is_some() => {
                self.stop = None;
                self.active = false;
            }
            Function::TestConfirmation if self.test.is_some() => {
                self.test = None;
            }
            _ => return Err(Error::Confirmation),
        }
        self.last_activity = now;
        self.last_transition = now;
        Ok(())
    }
    /// t1 expiry takes priority over prospective idle t3 work and never clears the outstanding fact.
    pub fn due(&self, now: Duration) -> Result<Due, Error> {
        if now < self.last_transition {
            return Err(Error::Time);
        }
        let expired = [
            (Function::StartActivation, self.start),
            (Function::StopActivation, self.stop),
            (Function::TestActivation, self.test),
        ]
        .into_iter()
        .filter_map(|(function, sent)| {
            sent.filter(|sent| now.saturating_sub(*sent) >= self.t1)
                .map(|sent| (function, sent))
        })
        .min_by_key(|(_, sent)| *sent);
        if let Some((function, _)) = expired {
            return Ok(Due::Expired(function));
        }
        if self.test.is_none() && now.saturating_sub(self.last_activity) >= self.t3 {
            return Ok(Due::Test);
        }
        Ok(Due::None)
    }
}
