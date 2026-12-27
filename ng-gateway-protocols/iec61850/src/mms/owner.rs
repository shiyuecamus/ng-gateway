//! Pure ownership of MMS confirmed requests within one association.
//!
//! IDs are never reused or wrapped within an association. Timed-out transmitted
//! requests retain their remote outstanding slot until a late reply arrives or
//! the association is closed. A bounded grace period prevents permanent orphan
//! accumulation. Interrupting a writer requires destroying that association;
//! this module never equates timeout/cancellation with remote failure.
//!
//! The network owner supplies one monotonic time domain, carries the immutable
//! association token from its actual socket, rechecks the lease deadline before
//! every write/flush, and calls `transport_closed` only after the writer is joined.
//! No IO, task, lock, automatic resend or system clock exists here.

use super::{
    codec::{self, Pdu, Request, Response, VariableAccess},
    initiate::Negotiated,
};
use crate::{
    asn1::{DecodeBudget, InboundValue},
    ber::EncodeLimits,
    error::ProtocolError,
    mms::{
        codec::{InformationReport, Limits as CodecLimits},
        initiate::Service,
    },
};
use bytes::Bytes;
use std::mem::size_of;

/// Identity of an issued request; the association component never goes on wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub association: u64,
    pub invoke_id: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Open,
    Closing,
    Closed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetirementReason {
    Deadline,
    Cancelled,
    TransportClosed,
}
/// Precise local evidence; `Unconfirmed` says nothing about a remote side effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retirement {
    NotSent {
        ticket: Ticket,
        reason: RetirementReason,
    },
    Unconfirmed {
        ticket: Ticket,
        reason: RetirementReason,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Queued,
    Sending,
    AwaitingResponse,
}
struct ActiveWriter {
    ticket: Ticket,
    wire: Bytes,
}
struct Pending {
    ticket: Ticket,
    deadline_ms: u64,
    phase: Phase,
    retired: Option<RetirementReason>,
    orphan_until: Option<u64>,
    wire: Bytes,
}
/// A writer may hold one immutable frame. Dropping this lease alone cannot prove
/// cleanup of a partially written transport; the network owner must close/join it.
#[derive(Debug)]
pub struct SendLease {
    pub ticket: Ticket,
    pub deadline_ms: u64,
    pub bytes: Bytes,
}
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_pending: usize,
    pub max_retained_bytes: usize,
    pub retired_response_grace_ms: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_pending: 64,
            max_retained_bytes: 4 * 1024 * 1024,
            retired_response_grace_ms: 5000,
        }
    }
}
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("request owner is closing or closed")]
    NotOpen,
    #[error("ticket belongs to another association")]
    StaleAssociation,
    #[error("unknown request ticket")]
    UnknownTicket,
    #[error("request is not queued or is already retired")]
    NotQueued,
    #[error("negotiated outstanding request window is full")]
    WindowFull,
    #[error("the association already has an active writer lease")]
    WriterBusy,
    #[error("ticket does not own the active writer lease")]
    NotWriting,
    #[error("pending request capacity is full")]
    PendingFull,
    #[error("retained request byte quota is full")]
    BytesFull,
    #[error("invoke identifiers exhausted; a new association is required")]
    InvokeIdsExhausted,
    #[error("request deadline has already elapsed")]
    DeadlineElapsed,
    #[error("MMS peer did not advertise this service")]
    ServiceNotSupported,
    #[error("request owner time moved backwards")]
    NonMonotonicTime,
    #[error("protocol validation failed: {0}")]
    Protocol(#[from] ProtocolError),
}
/// Output of deadline/cancellation processing; execute `close_required` before
/// admitting any replacement association or treating shutdown as confirmed.
#[derive(Debug)]
pub struct Sweep {
    pub retired: Vec<Retirement>,
    pub close_required: bool,
}
#[derive(Debug)]
pub struct UnconfirmedFrame<'a> {
    raw: &'a [u8],
    report: InformationReport<'a>,
}

impl<'a> UnconfirmedFrame<'a> {
    /// Construct a paired frame for offline replay without an association.
    pub fn decode(
        raw: &'a [u8],
        limits: CodecLimits,
        budget: &mut DecodeBudget,
    ) -> Result<Self, ProtocolError> {
        let Pdu::Unconfirmed(report) = codec::decode(raw, limits, budget)? else {
            return Err(ProtocolError::InvalidMms(
                "frame is not an unconfirmed InformationReport",
            ));
        };
        Ok(Self { raw, report })
    }

    pub fn raw(&self) -> &'a [u8] {
        self.raw
    }

    pub fn report(&self) -> &InformationReport<'a> {
        &self.report
    }

    pub fn into_report(self) -> InformationReport<'a> {
        self.report
    }
}

#[derive(Debug)]
pub enum ReceiveOutcome<'a> {
    /// An unsolicited report is delivered independently of confirmed invoke IDs.
    Unconfirmed(UnconfirmedFrame<'a>),
    /// A correlated remote message, which may contain per-item failures or a
    /// whole-service error/reject. This is not a blanket service-success result.
    Matched {
        ticket: Ticket,
        pdu: Pdu<'a>,
    },
    /// An issued-but-retired ID cannot complete a different request. A response
    /// first observed after its deadline also carries the missing local retirement.
    Late {
        invoke_id: u32,
        newly_retired: Option<Retirement>,
    },
    StaleAssociation,
    IgnoredClosing,
    CloseRequired {
        reason: ProtocolError,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteCompletion {
    AwaitingResponse,
    IgnoredRetired,
    CloseRequired { newly_retired: Option<Retirement> },
}
/// Association-bound request ledger with a fixed descriptor allocation and
/// exact owned-frame byte accounting. Received values are returned, never stored.
pub struct RequestOwner {
    association: u64,
    state: State,
    limits: Limits,
    negotiated: Negotiated,
    codec_limits: CodecLimits,
    pending: Vec<Pending>,
    writer: Option<ActiveWriter>,
    retained_bytes: usize,
    base_bytes: usize,
    last_issued: u32,
    now_ms: u64,
}
impl RequestOwner {
    pub fn new(
        association: u64,
        limits: Limits,
        negotiated: Negotiated,
        codec_limits: CodecLimits,
        now_ms: u64,
    ) -> Result<Self, Error> {
        let base_bytes = limits
            .max_pending
            .checked_mul(size_of::<Pending>())
            .ok_or(Error::BytesFull)?;
        if association == 0
            || limits.max_pending == 0
            || limits.retired_response_grace_ms == 0
            || base_bytes > limits.max_retained_bytes
        {
            return Err(Error::Protocol(ProtocolError::InvalidConfiguration(
                "invalid MMS request-owner limit/association",
            )));
        }
        let mut codec_limits = codec_limits;
        codec_limits.data.max_depth = codec_limits
            .data
            .max_depth
            .min(usize::from(negotiated.max_nesting()));
        let mut pending = Vec::new();
        pending
            .try_reserve_exact(limits.max_pending)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        Ok(Self {
            association,
            state: State::Open,
            limits,
            negotiated,
            codec_limits,
            pending,
            writer: None,
            retained_bytes: base_bytes,
            base_bytes,
            last_issued: 0,
            now_ms,
        })
    }
    pub const fn state(&self) -> State {
        self.state
    }
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
    pub const fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }
    pub fn outstanding_count(&self) -> usize {
        self.pending
            .iter()
            .filter(|p| p.phase != Phase::Queued)
            .count()
    }
    pub const fn calling_window(&self) -> u16 {
        self.negotiated.max_outstanding_calling()
    }
    pub fn next_deadline_ms(&self) -> Option<u64> {
        if self.state != State::Open {
            return None;
        }
        self.pending
            .iter()
            .filter_map(|p| {
                if p.retired.is_some() {
                    p.orphan_until
                } else {
                    Some(p.deadline_ms)
                }
            })
            .min()
    }
    /// Query the peer's actual called-service advertisement before admission.
    pub fn supports_service(&self, service: Service) -> bool {
        self.negotiated.supports(service)
    }
    fn time(&mut self, now: u64) -> Result<(), Error> {
        if now < self.now_ms {
            return Err(Error::NonMonotonicTime);
        }
        self.now_ms = now;
        if self.state == State::Open
            && self.pending.iter().any(|pending| {
                pending.orphan_until.is_some_and(|deadline| now >= deadline)
                    || (pending.phase == Phase::AwaitingResponse
                        && pending.retired.is_none()
                        && now >= pending.deadline_ms
                        && pending
                            .deadline_ms
                            .checked_add(self.limits.retired_response_grace_ms)
                            .is_none_or(|deadline| now >= deadline))
            })
        {
            self.state = State::Closing;
        }
        Ok(())
    }
    fn open(&self) -> Result<(), Error> {
        if self.state == State::Open {
            Ok(())
        } else {
            Err(Error::NotOpen)
        }
    }
    fn position(&self, ticket: Ticket) -> Result<usize, Error> {
        if ticket.association != self.association {
            return Err(Error::StaleAssociation);
        }
        self.pending
            .iter()
            .position(|p| p.ticket == ticket)
            .ok_or(Error::UnknownTicket)
    }
    fn remove(&mut self, index: usize) -> Pending {
        let pending = self.pending.swap_remove(index);
        if !self
            .writer
            .as_ref()
            .is_some_and(|writer| writer.ticket == pending.ticket)
        {
            self.retained_bytes -= pending.wire.len();
        }
        pending
    }
    /// Encode and atomically admit a real supported request. There is no raw
    /// envelope escape hatch and no service-acceptance claim at this boundary.
    pub fn admit(
        &mut self,
        request: &Request<'_>,
        deadline_ms: u64,
        now_ms: u64,
        encoding: EncodeLimits,
        validation: &mut DecodeBudget,
    ) -> Result<Ticket, Error> {
        self.time(now_ms)?;
        self.open()?;
        if deadline_ms <= now_ms {
            return Err(Error::DeadlineElapsed);
        }
        if !self.negotiated.supports(request.service()) {
            return Err(Error::ServiceNotSupported);
        }
        if self.pending.len() >= self.limits.max_pending {
            return Err(Error::PendingFull);
        }
        let invoke_id = self
            .last_issued
            .checked_add(1)
            .ok_or(Error::InvokeIdsExhausted)?;
        let encoding = EncodeLimits {
            max_output_bytes: encoding
                .max_output_bytes
                .min(self.negotiated.send_pdu_bytes()),
            ..encoding
        };
        let wire =
            codec::encode_request(invoke_id, request, self.codec_limits, encoding, validation)?;
        let retained = self
            .retained_bytes
            .checked_add(wire.len())
            .filter(|sum| *sum <= self.limits.max_retained_bytes)
            .ok_or(Error::BytesFull)?;
        let ticket = Ticket {
            association: self.association,
            invoke_id,
        };
        self.pending.push(Pending {
            ticket,
            deadline_ms,
            phase: Phase::Queued,
            retired: None,
            orphan_until: None,
            wire,
        });
        self.retained_bytes = retained;
        self.last_issued = invoke_id;
        Ok(ticket)
    }
    /// Claim a queued request immediately before the network writer begins. The
    /// same absolute deadline remains attached to every subsequent write chunk.
    pub fn begin_send(&mut self, ticket: Ticket, now_ms: u64) -> Result<SendLease, Error> {
        if ticket.association != self.association {
            return Err(Error::StaleAssociation);
        }
        self.time(now_ms)?;
        self.open()?;
        let index = self.position(ticket)?;
        if self.writer.is_some() {
            return Err(Error::WriterBusy);
        }
        let pending = &self.pending[index];
        if pending.phase != Phase::Queued || pending.retired.is_some() {
            return Err(Error::NotQueued);
        }
        if now_ms >= pending.deadline_ms {
            return Err(Error::DeadlineElapsed);
        }
        if self.outstanding_count() >= usize::from(self.negotiated.max_outstanding_calling()) {
            return Err(Error::WindowFull);
        }
        let pending = &mut self.pending[index];
        pending.phase = Phase::Sending;
        self.writer = Some(ActiveWriter {
            ticket,
            wire: pending.wire.clone(),
        });
        Ok(SendLease {
            ticket,
            deadline_ms: pending.deadline_ms,
            bytes: pending.wire.clone(),
        })
    }
    /// This is local transport evidence only. A response can retire the request
    /// before the writer's completion notification; that late notification is ignored.
    pub fn written(&mut self, ticket: Ticket, now_ms: u64) -> Result<WriteCompletion, Error> {
        if ticket.association != self.association {
            return Err(Error::StaleAssociation);
        }
        self.time(now_ms)?;
        if self.state != State::Open {
            return Ok(WriteCompletion::CloseRequired {
                newly_retired: None,
            });
        }
        if !self
            .writer
            .as_ref()
            .is_some_and(|writer| writer.ticket == ticket)
        {
            return if ticket.invoke_id != 0
                && ticket.invoke_id <= self.last_issued
                && !self.pending.iter().any(|pending| pending.ticket == ticket)
            {
                Ok(WriteCompletion::IgnoredRetired)
            } else {
                Err(Error::NotWriting)
            };
        }
        let Some(index) = self
            .pending
            .iter()
            .position(|pending| pending.ticket == ticket)
        else {
            if let Some(writer) = self.writer.take() {
                self.retained_bytes -= writer.wire.len();
            }
            return Ok(WriteCompletion::IgnoredRetired);
        };
        let pending = &mut self.pending[index];
        if pending.phase != Phase::Sending {
            return Err(Error::NotQueued);
        }
        if now_ms >= pending.deadline_ms || pending.retired.is_some() {
            let newly_retired = self.retire(index, RetirementReason::Deadline, now_ms);
            self.state = State::Closing;
            return Ok(WriteCompletion::CloseRequired { newly_retired });
        }
        pending.phase = Phase::AwaitingResponse;
        self.writer = None;
        Ok(WriteCompletion::AwaitingResponse)
    }
    fn retire(&mut self, index: usize, reason: RetirementReason, now: u64) -> Option<Retirement> {
        if self.pending[index].retired.is_some() {
            return None;
        }
        if self.pending[index].phase == Phase::Queued {
            let pending = self.remove(index);
            return Some(Retirement::NotSent {
                ticket: pending.ticket,
                reason,
            });
        }
        let pending = &mut self.pending[index];
        pending.retired = Some(reason);
        if pending.phase == Phase::Sending {
            self.state = State::Closing;
        } else {
            let grace_start = if reason == RetirementReason::Deadline {
                pending.deadline_ms
            } else {
                now
            };
            pending.orphan_until = grace_start.checked_add(self.limits.retired_response_grace_ms);
            if pending.orphan_until.is_none_or(|deadline| now >= deadline) {
                self.state = State::Closing;
            }
        }
        Some(Retirement::Unconfirmed {
            ticket: pending.ticket,
            reason,
        })
    }
    /// Process all due deadlines. Remote outstanding slots are not freed by
    /// timeout. The result vector is bounded by the fixed pending descriptor count.
    pub fn expire(&mut self, now_ms: u64) -> Result<Sweep, Error> {
        self.time(now_ms)?;
        let mut retired = Vec::new();
        retired
            .try_reserve_exact(self.pending.len())
            .map_err(|_| ProtocolError::AllocationFailed)?;
        let mut index = 0;
        while index < self.pending.len() {
            if self.pending[index].retired.is_some() {
                if self.pending[index]
                    .orphan_until
                    .is_some_and(|deadline| now_ms >= deadline)
                {
                    self.state = State::Closing;
                }
                index += 1;
                continue;
            }
            if now_ms < self.pending[index].deadline_ms {
                index += 1;
                continue;
            }
            let was_queued = self.pending[index].phase == Phase::Queued;
            if let Some(result) = self.retire(index, RetirementReason::Deadline, now_ms) {
                retired.push(result);
            }
            if !was_queued {
                index += 1;
            }
        }
        Ok(Sweep {
            retired,
            close_required: self.state == State::Closing,
        })
    }
    /// Cancel this exact ticket. A sending request forces association teardown;
    /// an awaiting request becomes an orphan with a bounded response grace period.
    pub fn cancel(&mut self, ticket: Ticket, now_ms: u64) -> Result<Sweep, Error> {
        if ticket.association != self.association {
            return Err(Error::StaleAssociation);
        }
        self.time(now_ms)?;
        self.open()?;
        let index = self.position(ticket)?;
        let mut retired = Vec::new();
        retired
            .try_reserve_exact(1)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        if let Some(result) = self.retire(index, RetirementReason::Cancelled, now_ms) {
            retired.push(result);
        }
        Ok(Sweep {
            retired,
            close_required: self.state == State::Closing,
        })
    }
    /// Consume a reply from the socket's captured association generation. Late
    /// replies free only their own outstanding slot and never deliver point values.
    pub fn receive<'a>(
        &mut self,
        association: u64,
        frame: InboundValue<'a, '_>,
        now_ms: u64,
    ) -> Result<ReceiveOutcome<'a>, Error> {
        if association != self.association {
            return Ok(ReceiveOutcome::StaleAssociation);
        }
        let previous_state = self.state;
        self.time(now_ms)?;
        if self.state != State::Open {
            return Ok(if previous_state == State::Open {
                self.close_error("retired-response grace elapsed")
            } else {
                ReceiveOutcome::IgnoredClosing
            });
        }
        let InboundValue {
            wire: bytes,
            root,
            budget: validation,
        } = frame;
        if bytes.len() > self.negotiated.receive_pdu_bytes() {
            self.state = State::Closing;
            return Ok(ReceiveOutcome::CloseRequired {
                reason: ProtocolError::LimitExceeded {
                    resource: "negotiated MMS receive PDU",
                    limit: self.negotiated.receive_pdu_bytes(),
                },
            });
        }
        let decoded = match root {
            Some(element) => codec::decode_element(element, self.codec_limits, validation),
            None => codec::decode(bytes, self.codec_limits, validation),
        };
        let pdu = match decoded {
            Ok(pdu) => pdu,
            Err(reason) => {
                self.state = State::Closing;
                return Ok(ReceiveOutcome::CloseRequired { reason });
            }
        };
        if let Pdu::Unconfirmed(report) = pdu {
            return Ok(ReceiveOutcome::Unconfirmed(UnconfirmedFrame {
                raw: bytes,
                report,
            }));
        }
        let invoke_id = match &pdu {
            Pdu::Response { invoke_id, .. } | Pdu::ConfirmedError { invoke_id, .. } => *invoke_id,
            Pdu::Reject(reject) => match reject.invoke_id {
                Some(id) => id,
                None => return Ok(self.close_error("uncorrelated MMS Reject")),
            },
            _ => return Ok(self.close_error("unexpected MMS PDU in response owner")),
        };
        let Some(index) = self
            .pending
            .iter()
            .position(|p| p.ticket.invoke_id == invoke_id)
        else {
            return if invoke_id != 0 && invoke_id <= self.last_issued {
                Ok(ReceiveOutcome::Late {
                    invoke_id,
                    newly_retired: None,
                })
            } else {
                Ok(self.close_error("response invoke identifier was never issued"))
            };
        };
        if self.pending[index].phase == Phase::Queued {
            return Ok(self.close_error("response for an unsent queued request"));
        }
        if self.pending[index].retired.is_some() || now_ms >= self.pending[index].deadline_ms {
            let pending = self.remove(index);
            let newly_retired = pending
                .retired
                .is_none()
                .then_some(Retirement::Unconfirmed {
                    ticket: pending.ticket,
                    reason: RetirementReason::Deadline,
                });
            return Ok(ReceiveOutcome::Late {
                invoke_id,
                newly_retired,
            });
        }
        if let Pdu::Response { service, .. } = &pdu {
            if let Err(error) = validate_response(
                &self.pending[index].wire,
                service,
                self.codec_limits,
                validation,
            ) {
                self.state = State::Closing;
                return Ok(ReceiveOutcome::CloseRequired { reason: error });
            }
        }
        let pending = self.remove(index);
        Ok(ReceiveOutcome::Matched {
            ticket: pending.ticket,
            pdu,
        })
    }
    fn close_error<'a>(&mut self, reason: &'static str) -> ReceiveOutcome<'a> {
        self.state = State::Closing;
        ReceiveOutcome::CloseRequired {
            reason: ProtocolError::InvalidMms(reason),
        }
    }
    /// Call after actual transport/writer shutdown, not just after requesting it.
    /// Outstanding requests without a prior retirement become unconfirmed; queued
    /// requests are known not sent. No replacement epoch is created implicitly.
    pub fn transport_closed(&mut self) -> Result<Vec<Retirement>, Error> {
        self.state = State::Closed;
        let mut retired = Vec::new();
        retired
            .try_reserve_exact(self.pending.len())
            .map_err(|_| ProtocolError::AllocationFailed)?;
        self.writer = None;
        for pending in self.pending.drain(..) {
            if pending.retired.is_none() {
                retired.push(if pending.phase == Phase::Queued {
                    Retirement::NotSent {
                        ticket: pending.ticket,
                        reason: if self.now_ms >= pending.deadline_ms {
                            RetirementReason::Deadline
                        } else {
                            RetirementReason::TransportClosed
                        },
                    }
                } else {
                    Retirement::Unconfirmed {
                        ticket: pending.ticket,
                        reason: if self.now_ms >= pending.deadline_ms {
                            RetirementReason::Deadline
                        } else {
                            RetirementReason::TransportClosed
                        },
                    }
                });
            }
        }
        self.retained_bytes = self.base_bytes;
        self.state = State::Closed;
        Ok(retired)
    }
}
fn validate_response(
    wire: &[u8],
    response: &Response<'_>,
    limits: CodecLimits,
    budget: &mut DecodeBudget,
) -> Result<(), ProtocolError> {
    let Pdu::Request {
        service: request, ..
    } = codec::decode(wire, limits, budget)?
    else {
        return Err(ProtocolError::InvalidMms(
            "retained message is not a request",
        ));
    };
    if request.service() != response.service() {
        return Err(ProtocolError::InvalidMms(
            "response service differs from the issued request",
        ));
    }
    match (request, response) {
        (
            Request::Read {
                specification_with_result,
                access: expected,
            },
            Response::Read { access, results },
        ) => {
            if let VariableAccess::Explicit(variables) = &expected {
                if results.len() != variables.len() {
                    return Err(ProtocolError::InvalidMms(
                        "Read access-result count differs from requested variable count",
                    ));
                }
            }
            if specification_with_result && access.is_none() {
                return Err(ProtocolError::InvalidMms(
                    "Read response omitted requested variable specification",
                ));
            }
            if access.as_ref().is_some_and(|actual| *actual != expected) {
                return Err(ProtocolError::InvalidMms(
                    "Read variable specification differs from the request",
                ));
            }
        }
        (Request::Write { values, .. }, Response::Write { results })
            if values.len() != results.len() =>
        {
            return Err(ProtocolError::InvalidMms(
                "Write result count differs from submitted data count",
            ));
        }
        (
            Request::GetNameList { continue_after, .. },
            Response::GetNameList {
                names,
                more_follows,
            },
        ) if *more_follows
            && (names.is_empty()
                || continue_after
                    .as_ref()
                    .is_some_and(|cursor| names.last() == Some(cursor))) =>
        {
            return Err(ProtocolError::InvalidMms(
                "GetNameList continuation made no progress",
            ))
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        asn1::Limits as BudgetLimits,
        ber::BitString,
        mms::{
            codec::{Limits as CodecLimits, ObjectClass, ObjectScope},
            initiate::{Initiate, Kind, NegotiationLimits},
        },
    };
    #[test]
    fn invoke_space_exhaustion_never_reuses_a_live_or_retired_identifier() -> Result<(), Error> {
        let proposal = Initiate {
            kind: Kind::Request,
            local_detail: Some(1024),
            max_outstanding_calling: 1,
            max_outstanding_called: 1,
            nesting_level: Some(8),
            version: 1,
            parameter_support: BitString::new(0, &[0])?.into(),
            services_supported: BitString::new(0, &[0x40])?.into(),
        };
        let response = Initiate {
            kind: Kind::Response,
            local_detail: Some(1024),
            max_outstanding_calling: 1,
            max_outstanding_called: 1,
            nesting_level: Some(8),
            version: 1,
            parameter_support: BitString::new(0, &[0])?.into(),
            services_supported: BitString::new(0, &[0x40])?.into(),
        };
        let negotiated =
            Negotiated::from_response(&proposal, &response, NegotiationLimits::default())?;
        let mut owner =
            RequestOwner::new(1, Limits::default(), negotiated, CodecLimits::default(), 0)?;
        owner.last_issued = u32::MAX - 1;
        let request = Request::GetNameList {
            class: ObjectClass::Domain,
            scope: ObjectScope::Vmd,
            continue_after: None,
        };
        let ticket = owner.admit(
            &request,
            100,
            0,
            EncodeLimits::default(),
            &mut DecodeBudget::new(BudgetLimits::default())?,
        )?;
        assert_eq!(ticket.invoke_id, u32::MAX);
        owner.cancel(ticket, 1)?;
        assert!(matches!(
            owner.admit(
                &request,
                100,
                2,
                EncodeLimits::default(),
                &mut DecodeBudget::new(BudgetLimits::default())?
            ),
            Err(Error::InvokeIdsExhausted)
        ));
        assert_eq!(owner.pending_count(), 0);
        assert_eq!(owner.last_issued, u32::MAX);
        Ok(())
    }
}
