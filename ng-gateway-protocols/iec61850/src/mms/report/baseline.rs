//! GI baseline admission for one report source and one association epoch.
//!
//! A complete report is only a candidate. The runtime must stage its values,
//! commit per-member ordering, and obtain the host ingress receipt before it
//! tells this gate that the source may become Current.

use super::order;
use crate::mms::owner::Ticket;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    AwaitSend,
    AwaitEvidence,
    ReadyForHost,
    Current,
    Invalid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observation {
    Historical,
    GiCandidate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Issue {
    #[error("invalid GI association, source epoch or deadline")]
    Configuration,
    #[error("report belongs to another association or source epoch")]
    WrongSource,
    #[error("GI write acknowledgement belongs to another ticket")]
    WrongTicket,
    #[error("GI request was rejected")]
    GiRejected,
    #[error("GI candidate was repeated or ambiguous")]
    AmbiguousCandidate,
    #[error("host did not accept the complete GI baseline")]
    HostRejected,
    #[error("GI deadline elapsed before current-state confirmation")]
    Deadline,
    #[error("GI monotonic time moved backwards")]
    ClockRegression,
    #[error("GI operation was used in an invalid phase")]
    UnexpectedTransition,
    #[error("GI association ended before current-state confirmation")]
    AssociationLost,
}

/// This gate holds no value cache and has no clock or network access. It cannot
/// turn a report Current until the caller confirms a real host ingress receipt.
pub struct Gate {
    ticket: Ticket,
    source_epoch: u64,
    deadline_ms: u64,
    last_now_ms: u64,
    sent: bool,
    acknowledged: bool,
    candidate: bool,
    state: State,
    failure: Option<Issue>,
}

impl Gate {
    pub fn new(
        ticket: Ticket,
        source_epoch: u64,
        deadline_ms: u64,
        now_ms: u64,
    ) -> Result<Self, Issue> {
        if ticket.association == 0
            || ticket.invoke_id == 0
            || source_epoch == 0
            || deadline_ms <= now_ms
        {
            return Err(Issue::Configuration);
        }
        Ok(Self {
            ticket,
            source_epoch,
            deadline_ms,
            last_now_ms: now_ms,
            sent: false,
            acknowledged: false,
            candidate: false,
            state: State::AwaitSend,
            failure: None,
        })
    }

    pub const fn state(&self) -> State {
        self.state
    }

    pub const fn failure(&self) -> Option<Issue> {
        self.failure
    }

    /// Called only after the first request byte was written by this socket.
    pub fn send_started(&mut self, ticket: Ticket, now_ms: u64) -> Result<(), Issue> {
        self.check_time(now_ms)?;
        if self.state != State::AwaitSend {
            return Err(self.invalidate(Issue::UnexpectedTransition));
        }
        if ticket != self.ticket {
            return Err(self.invalidate(Issue::WrongTicket));
        }
        self.sent = true;
        self.state = State::AwaitEvidence;
        Ok(())
    }

    /// A GI report may arrive before the confirmed Write response. The report
    /// must already have passed exact RCB binding and per-member order planning.
    pub fn observe(
        &mut self,
        association: u64,
        source_epoch: u64,
        plan: &order::Plan<'_>,
        now_ms: u64,
    ) -> Result<Observation, Issue> {
        self.check_time(now_ms)?;
        if association != self.ticket.association || source_epoch != self.source_epoch {
            return Err(self.invalidate(Issue::WrongSource));
        }
        if self.state == State::Current {
            return Err(Issue::UnexpectedTransition);
        }
        if !self.sent || !plan.gi_coverage_candidate() {
            return Ok(Observation::Historical);
        }
        if !matches!(self.state, State::AwaitEvidence | State::ReadyForHost) || self.candidate {
            return Err(self.invalidate(Issue::AmbiguousCandidate));
        }
        self.candidate = true;
        self.advance();
        Ok(Observation::GiCandidate)
    }

    pub fn write_result(
        &mut self,
        ticket: Ticket,
        accepted: bool,
        now_ms: u64,
    ) -> Result<(), Issue> {
        self.check_time(now_ms)?;
        if ticket != self.ticket {
            return Err(self.invalidate(Issue::WrongTicket));
        }
        if !self.sent || !matches!(self.state, State::AwaitEvidence | State::ReadyForHost) {
            return Err(self.invalidate(Issue::UnexpectedTransition));
        }
        if !accepted {
            return Err(self.invalidate(Issue::GiRejected));
        }
        if self.acknowledged {
            return Err(self.invalidate(Issue::UnexpectedTransition));
        }
        self.acknowledged = true;
        self.advance();
        Ok(())
    }

    /// The caller invokes this only after staging accepted member values,
    /// committing their order plan and receiving a host ingress receipt.
    pub fn host_accepted(&mut self, accepted: bool, now_ms: u64) -> Result<(), Issue> {
        self.check_time(now_ms)?;
        if self.state != State::ReadyForHost {
            return Err(self.invalidate(Issue::UnexpectedTransition));
        }
        if !accepted {
            return Err(self.invalidate(Issue::HostRejected));
        }
        self.state = State::Current;
        Ok(())
    }

    pub fn expire(&mut self, now_ms: u64) -> Result<(), Issue> {
        self.check_time(now_ms)
    }

    pub fn association_lost(&mut self) -> Issue {
        self.invalidate(Issue::AssociationLost)
    }

    fn advance(&mut self) {
        if self.acknowledged && self.candidate {
            self.state = State::ReadyForHost;
        }
    }

    fn check_time(&mut self, now_ms: u64) -> Result<(), Issue> {
        if self.state == State::Invalid {
            return Err(self.failure.unwrap_or(Issue::UnexpectedTransition));
        }
        if now_ms < self.last_now_ms {
            return Err(self.invalidate(Issue::ClockRegression));
        }
        self.last_now_ms = now_ms;
        if self.state != State::Current && now_ms >= self.deadline_ms {
            return Err(self.invalidate(Issue::Deadline));
        }
        Ok(())
    }

    fn invalidate(&mut self, issue: Issue) -> Issue {
        let issue = self.failure.unwrap_or(issue);
        self.state = State::Invalid;
        self.failure = Some(issue);
        issue
    }
}
