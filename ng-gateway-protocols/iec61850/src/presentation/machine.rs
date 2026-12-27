//! X.226 §6.2 proposal/result correlation and §6.1/§8.4 context-use rules.
//!
//! The Session owner supplies the actual connect/normal-release service result.
//! Presentation does not invent a release PPDU or infer release from user bytes:
//! §7.2 maps release directly to Session. ACSE handles its release APDUs separately.
//! No selector, abstract syntax, or transfer syntax is inferred as an IEC profile.

use super::codec::{
    self, ConnectAccept, ConnectReject, ConnectRequest, ContextResult, Limits as CodecLimits, Ppdu,
    Service, UserAbort, UserData,
};
use crate::{
    asn1::{DecodeBudget, EmbeddedValue, InboundValue, ObjectIdentifier},
    error::ProtocolError,
};
use bytes::Bytes;
use std::mem::size_of;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Initiator,
    Responder,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    AwaitAccept,
    AwaitResponse,
    Connected,
    Closed,
}
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub codec: CodecLimits,
    pub max_retained_bytes: usize,
    pub max_work_per_event: usize,
    pub wait_timeout_ms: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            codec: CodecLimits::default(),
            max_retained_bytes: 64 * 1024,
            max_work_per_event: 65_536,
            wait_timeout_ms: 10_000,
        }
    }
}
#[derive(Debug)]
struct Proposal {
    id: i128,
    abstract_syntax: Bytes,
    transfer_syntaxes: Vec<Bytes>,
}
/// An accepted context with independently owned, bounded syntax identifiers.
#[derive(Debug)]
pub struct NegotiatedContext {
    pub id: i128,
    pub abstract_syntax: Bytes,
    pub transfer_syntax: Bytes,
}
/// One connection's Defined Context Set. Reusing an instance after closure is
/// forbidden; callers must construct a new owner for a new association attempt.
pub struct Presentation {
    role: Role,
    state: State,
    limits: Limits,
    proposed: Vec<Proposal>,
    negotiated: Vec<NegotiatedContext>,
    retained_bytes: usize,
    last_now: u64,
    deadline: Option<u64>,
}
impl Presentation {
    pub fn new(role: Role, limits: Limits, now_ms: u64) -> Result<Self, ProtocolError> {
        if limits.wait_timeout_ms == 0
            || limits.codec.max_contexts == 0
            || limits.max_retained_bytes == 0
            || limits.max_work_per_event == 0
        {
            return Err(ProtocolError::InvalidConfiguration(
                "zero Presentation state quota",
            ));
        }
        Ok(Self {
            role,
            state: State::Idle,
            limits,
            proposed: Vec::new(),
            negotiated: Vec::new(),
            retained_bytes: 0,
            last_now: now_ms,
            deadline: None,
        })
    }
    pub const fn state(&self) -> State {
        self.state
    }
    pub const fn next_deadline_ms(&self) -> Option<u64> {
        self.deadline
    }
    pub fn contexts(&self) -> &[NegotiatedContext] {
        &self.negotiated
    }
    /// §8.4.1.3 requires simple encoding for a single-context kernel DCS.
    pub fn uses_simple_encoding(&self) -> bool {
        self.negotiated.len() == 1
    }
    /// Bound the wait without silently assuming any remote outcome.
    pub fn tick(&mut self, now: u64) -> Result<(), ProtocolError> {
        if now < self.last_now {
            return Err(ProtocolError::NonMonotonicTime);
        }
        self.last_now = now;
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.close();
            return Err(invalid("local presentation connect deadline elapsed"));
        }
        Ok(())
    }
    /// CP proposal is validated before retaining any copy. `incoming` must match
    /// the configured role; the Session owner transmits or indicates the same CP.
    pub fn propose(
        &mut self,
        request: &ConnectRequest<'_>,
        incoming: bool,
        now: u64,
    ) -> Result<(), ProtocolError> {
        self.tick(now)?;
        if self.state != State::Idle || incoming != (self.role == Role::Responder) {
            return Err(invalid("CP service not legal in this state/role"));
        }
        if !request.version_one {
            return Err(unsupported("no common presentation version"));
        }
        validate_session(request.user_session_requirements)?;
        let count = request.contexts.len();
        if count == 0 {
            return Err(unsupported("default context without explicit proposals"));
        }
        if count > self.limits.codec.max_contexts {
            return Err(ProtocolError::LimitExceeded {
                resource: "Presentation retained contexts",
                limit: self.limits.codec.max_contexts,
            });
        }
        self.work(
            count
                .checked_mul(count)
                .ok_or(ProtocolError::AllocationFailed)?,
        )?;
        if let Some(data) = &request.user_data {
            self.data_work(data, count)?;
        }
        let deadline = now
            .checked_add(self.limits.wait_timeout_ms)
            .ok_or(ProtocolError::DeadlineOverflow)?;
        let mut used = 0;
        let max = self.limits.max_retained_bytes;
        let mut proposed: Vec<Proposal> = bounded_vec(count, &mut used, max)?;
        for item in &request.contexts {
            if item.id % 2 == 0 || proposed.iter().any(|other| other.id == item.id) {
                return Err(invalid("CP identifiers must be unique odd integers"));
            }
            if item.transfer_syntaxes.is_empty()
                || item.transfer_syntaxes.len() > self.limits.codec.max_transfer_syntaxes
            {
                return Err(invalid("CP transfer syntax count"));
            }
            let abstract_syntax = copy_oid(&item.abstract_syntax, self.limits, &mut used)?;
            let mut syntaxes = bounded_vec(item.transfer_syntaxes.len(), &mut used, max)?;
            for syntax in &item.transfer_syntaxes {
                syntaxes.push(copy_oid(syntax, self.limits, &mut used)?);
            }
            proposed.push(Proposal {
                id: item.id,
                abstract_syntax,
                transfer_syntaxes: syntaxes,
            });
        }
        if let Some(data) = &request.user_data {
            validate_proposed_data(data, &proposed)?;
        }
        self.proposed = proposed;
        self.retained_bytes = used;
        self.deadline = Some(deadline);
        self.state = if incoming {
            State::AwaitResponse
        } else {
            State::AwaitAccept
        };
        Ok(())
    }
    /// CPA result count/order is tied to the exact retained CP. A rejected context
    /// never becomes a fallback mapping. The old proposal is replaced atomically.
    pub fn accept(
        &mut self,
        response: &ConnectAccept<'_>,
        incoming: bool,
        now: u64,
    ) -> Result<(), ProtocolError> {
        self.tick(now)?;
        let expected = if incoming {
            State::AwaitAccept
        } else {
            State::AwaitResponse
        };
        if self.state != expected {
            return Err(invalid("CPA service not legal in this state"));
        }
        let result = self.negotiate(response);
        if result.is_err() && incoming {
            self.close();
        }
        result
    }
    fn work(&self, work: usize) -> Result<(), ProtocolError> {
        if work > self.limits.max_work_per_event {
            return Err(ProtocolError::LimitExceeded {
                resource: "Presentation state work",
                limit: self.limits.max_work_per_event,
            });
        }
        Ok(())
    }
    fn data_work(&self, data: &UserData<'_>, contexts: usize) -> Result<(), ProtocolError> {
        match data {
            UserData::Simple(bytes) => self.work(bytes.len()),
            UserData::Fully(pdvs) => {
                if pdvs.len() > self.limits.codec.max_pdvs {
                    return Err(ProtocolError::LimitExceeded {
                        resource: "Presentation state PDVs",
                        limit: self.limits.codec.max_pdvs,
                    });
                }
                self.work(
                    pdvs.len()
                        .checked_mul(contexts.saturating_add(1))
                        .and_then(|n| {
                            n.checked_mul(self.limits.codec.max_oid_bytes.saturating_add(1))
                        })
                        .ok_or(ProtocolError::AllocationFailed)?,
                )
            }
        }
    }
    fn negotiate(&mut self, response: &ConnectAccept<'_>) -> Result<(), ProtocolError> {
        validate_session(response.user_session_requirements)?;
        if response.results.len() != self.proposed.len() {
            return Err(invalid("CPA result count differs from CP proposal"));
        }
        self.work(
            response
                .results
                .len()
                .checked_mul(self.limits.codec.max_transfer_syntaxes)
                .and_then(|n| n.checked_mul(self.limits.codec.max_oid_bytes))
                .ok_or(ProtocolError::AllocationFailed)?,
        )?;
        if let Some(data) = &response.user_data {
            self.data_work(data, self.proposed.len())?;
        }
        let mut used = self.retained_bytes;
        let mut negotiated = bounded_vec(
            response.results.len(),
            &mut used,
            self.limits.max_retained_bytes,
        )?;
        for (proposal, result) in self.proposed.iter().zip(&response.results) {
            match result {
                ContextResult::Accepted(syntax) => {
                    let selected = proposal
                        .transfer_syntaxes
                        .iter()
                        .find(|offered| offered.as_ref() == syntax.contents())
                        .ok_or(invalid("CPA selected an unoffered transfer syntax"))?;
                    negotiated.push(NegotiatedContext {
                        id: proposal.id,
                        abstract_syntax: proposal.abstract_syntax.clone(),
                        transfer_syntax: selected.clone(),
                    });
                }
                ContextResult::ProviderRejected(4..) => return Err(invalid("CPA provider reason")),
                _ => {}
            }
        }
        if negotiated.is_empty() {
            return Err(unsupported("empty DCS requires a default context"));
        }
        if let Some(data) = &response.user_data {
            validate_data(data, &negotiated)?;
        }
        self.negotiated = negotiated;
        self.proposed = Vec::new();
        self.deadline = None;
        self.state = State::Connected;
        // Bytes are shared with the discarded proposals; only the selected values remain.
        self.retained_bytes = self.negotiated.capacity() * size_of::<NegotiatedContext>()
            + self
                .negotiated
                .iter()
                .map(|c| c.abstract_syntax.len() + c.transfer_syntax.len())
                .sum::<usize>();
        Ok(())
    }
    /// Validate CPR correlation then close. A provider rejection has no user data.
    pub fn reject(
        &mut self,
        response: &ConnectReject<'_>,
        incoming: bool,
        now: u64,
    ) -> Result<(), ProtocolError> {
        self.tick(now)?;
        if self.state
            != if incoming {
                State::AwaitAccept
            } else {
                State::AwaitResponse
            }
        {
            return Err(invalid("CPR service not legal in this state"));
        }
        let result = (|| {
            self.work(
                response
                    .results
                    .len()
                    .checked_mul(self.limits.codec.max_transfer_syntaxes)
                    .and_then(|n| n.checked_mul(self.limits.codec.max_oid_bytes))
                    .ok_or(ProtocolError::AllocationFailed)?,
            )?;
            if let Some(data) = &response.user_data {
                self.data_work(data, self.proposed.len())?;
            }
            if response.provider_reason.is_some_and(|reason| reason > 7) {
                return Err(invalid("CPR provider reason"));
            }
            if response.provider_reason.is_some() && response.user_data.is_some() {
                return Err(invalid("provider CPR cannot contain user data"));
            }
            if !response.results.is_empty() {
                if response.results.len() != self.proposed.len() {
                    return Err(invalid("CPR result count differs from CP proposal"));
                }
                for (proposal, result) in self.proposed.iter().zip(&response.results) {
                    if let ContextResult::Accepted(syntax) = result {
                        if !proposal
                            .transfer_syntaxes
                            .iter()
                            .any(|offered| offered.as_ref() == syntax.contents())
                        {
                            return Err(invalid("CPR transfer syntax not proposed"));
                        }
                    }
                }
            }
            if let Some(data) = &response.user_data {
                if response.results.is_empty() {
                    return Err(unsupported(
                        "CPR user data without an explicit returned context list",
                    ));
                }
                let mut used = self.retained_bytes;
                let mut contexts = bounded_vec(
                    response.results.len(),
                    &mut used,
                    self.limits.max_retained_bytes,
                )?;
                for (proposal, result) in self.proposed.iter().zip(&response.results) {
                    if let ContextResult::Accepted(syntax) = result {
                        let selected = proposal
                            .transfer_syntaxes
                            .iter()
                            .find(|offered| offered.as_ref() == syntax.contents())
                            .ok_or(invalid("CPR transfer syntax not proposed"))?;
                        contexts.push(NegotiatedContext {
                            id: proposal.id,
                            abstract_syntax: proposal.abstract_syntax.clone(),
                            transfer_syntax: selected.clone(),
                        });
                    }
                }
                validate_data(data, &contexts)?;
            }
            Ok(())
        })();
        if incoming || result.is_ok() {
            self.close();
        }
        result
    }
    /// Decode one P-DATA value in a caller-selected negotiated context.
    /// The embedded root and its complete original encoding (including any EOC)
    /// move together, so the next schema has no reason to reparse the BER.
    pub fn receive_single<'wire, 'budget>(
        &mut self,
        input: &'wire [u8],
        context_id: i128,
        now: u64,
        budget: &'budget mut DecodeBudget,
    ) -> Result<InboundValue<'wire, 'budget>, ProtocolError> {
        let Ppdu::Data(data) = codec::decode(
            input,
            Service::Data { simple: false },
            self.limits.codec,
            budget,
        )?
        else {
            return Err(invalid("expected Presentation data"));
        };
        self.validate_user_data(&data, now)?;
        let UserData::Fully(mut pdvs) = data else {
            return Err(invalid("single ASN.1 value requires fully encoded data"));
        };
        let pdv = pdvs
            .pop()
            .ok_or_else(|| invalid("missing Presentation data value"))?;
        if !pdvs.is_empty() || pdv.context_id != context_id {
            return Err(invalid("single Presentation context mismatch"));
        }
        let EmbeddedValue::SingleAsn1(root) = pdv.value else {
            return Err(invalid("expected single ASN.1 encoding"));
        };
        let wire = root
            .offset
            .checked_add(root.encoded_len)
            .and_then(|end| input.get(root.offset..end))
            .ok_or_else(|| invalid("Presentation content outside source"))?;
        Ok(InboundValue {
            wire,
            root: Some(root),
            budget,
        })
    }

    /// Used for P-DATA and for SS-user data on the normal-release primitives.
    /// The Session owner separately enforces send/receive sequencing during release.
    pub fn validate_user_data(
        &mut self,
        data: &UserData<'_>,
        now: u64,
    ) -> Result<(), ProtocolError> {
        self.tick(now)?;
        if self.state != State::Connected {
            return Err(invalid("user data before presentation establishment"));
        }
        self.data_work(data, self.negotiated.len())?;
        validate_data(data, &self.negotiated)
    }
    /// ARU received while CP is pending names proposed contexts; after CPA it may
    /// only refer to the retained DCS. Malformed ARU still tears down the connection.
    pub fn user_abort(&mut self, abort: &UserAbort<'_>, now: u64) -> Result<(), ProtocolError> {
        self.tick(now)?;
        let result = (|| {
            self.work(
                abort
                    .contexts
                    .len()
                    .checked_mul(self.limits.codec.max_contexts)
                    .and_then(|n| n.checked_mul(self.limits.codec.max_oid_bytes))
                    .ok_or(ProtocolError::AllocationFailed)?,
            )?;
            if let Some(data) = &abort.user_data {
                self.data_work(data, self.limits.codec.max_contexts)?;
            }
            if !matches!(
                self.state,
                State::AwaitAccept | State::AwaitResponse | State::Connected
            ) {
                return Err(invalid("ARU outside an active presentation attempt"));
            }
            for (id, syntax) in &abort.contexts {
                let valid = if self.state == State::Connected {
                    self.negotiated.iter().any(|item| {
                        item.id == *id && item.transfer_syntax.as_ref() == syntax.contents()
                    })
                } else {
                    self.proposed.iter().any(|item| {
                        item.id == *id
                            && item
                                .transfer_syntaxes
                                .iter()
                                .any(|offered| offered.as_ref() == syntax.contents())
                    })
                };
                if !valid {
                    return Err(invalid("ARU context was not available"));
                }
            }
            if let Some(data) = &abort.user_data {
                if self.state == State::Connected {
                    validate_data(data, &self.negotiated)?;
                } else {
                    validate_proposed_data(data, &self.proposed)?;
                }
            }
            Ok(())
        })();
        self.close();
        result
    }
    /// Apply an actual affirmative Session release completion or provider abort.
    /// Calling this never claims a successful ACSE release or remote control action.
    pub fn close(&mut self) {
        self.state = State::Closed;
        self.deadline = None;
        self.proposed = Vec::new();
        self.negotiated = Vec::new();
        self.retained_bytes = 0;
    }
}
fn invalid(reason: &'static str) -> ProtocolError {
    ProtocolError::InvalidSchema {
        layer: "Presentation",
        reason,
    }
}
fn unsupported(feature: &'static str) -> ProtocolError {
    ProtocolError::UnsupportedAssociation {
        layer: "Presentation",
        feature,
    }
}
fn validate_session(requirements: Option<u16>) -> Result<(), ProtocolError> {
    if let Some(requirements) = requirements {
        if requirements != 2 {
            return Err(unsupported("session requirements outside kernel/duplex"));
        }
        // In this subset the revised Session requirements are also duplex. X.226
        // §8.2 requires this redundant parameter to be omitted when equal.
        return Err(invalid(
            "user-session-requirements equals revised duplex requirements",
        ));
    }
    Ok(())
}
fn bounded_vec<T>(count: usize, used: &mut usize, max: usize) -> Result<Vec<T>, ProtocolError> {
    let bytes = count
        .checked_mul(size_of::<T>())
        .ok_or(ProtocolError::AllocationFailed)?;
    reserve(bytes, used, max)?;
    let mut values = Vec::new();
    values
        .try_reserve_exact(count)
        .map_err(|_| ProtocolError::AllocationFailed)?;
    Ok(values)
}
fn reserve(bytes: usize, used: &mut usize, max: usize) -> Result<(), ProtocolError> {
    *used =
        used.checked_add(bytes)
            .filter(|sum| *sum <= max)
            .ok_or(ProtocolError::LimitExceeded {
                resource: "Presentation retained bytes",
                limit: max,
            })?;
    Ok(())
}
fn copy_oid(
    oid: &ObjectIdentifier<'_>,
    limits: Limits,
    used: &mut usize,
) -> Result<Bytes, ProtocolError> {
    if oid.contents().len() > limits.codec.max_oid_bytes {
        return Err(ProtocolError::LimitExceeded {
            resource: "Presentation retained OID",
            limit: limits.codec.max_oid_bytes,
        });
    }
    let mut bytes = bounded_vec(oid.contents().len(), used, limits.max_retained_bytes)?;
    bytes.extend_from_slice(oid.contents());
    Ok(Bytes::from(bytes))
}
fn validate_proposed_data(data: &UserData<'_>, contexts: &[Proposal]) -> Result<(), ProtocolError> {
    let UserData::Fully(pdvs) = data else {
        return Err(unsupported("CP simple/default user data"));
    };
    if pdvs.is_empty() {
        return Err(invalid("empty fully-encoded data"));
    }
    for pdv in pdvs {
        let proposed = contexts
            .iter()
            .find(|item| item.id == pdv.context_id)
            .ok_or(invalid("PDV references an unproposed context"))?;
        if proposed.transfer_syntaxes.len() > 1 && pdv.transfer_syntax.is_none() {
            return Err(invalid(
                "CP PDV requires transfer-syntax-name for a multiple-syntax proposal",
            ));
        }
        if let Some(syntax) = &pdv.transfer_syntax {
            if !proposed
                .transfer_syntaxes
                .iter()
                .any(|offered| offered.as_ref() == syntax.contents())
            {
                return Err(invalid("CP PDV transfer syntax was not proposed"));
            }
        }
    }
    Ok(())
}
fn validate_data(data: &UserData<'_>, contexts: &[NegotiatedContext]) -> Result<(), ProtocolError> {
    match data {
        UserData::Simple(_) if contexts.len() == 1 => Ok(()),
        UserData::Simple(_) => Err(invalid(
            "simple encoding without exactly one kernel context",
        )),
        UserData::Fully(_) if contexts.len() == 1 => {
            Err(invalid("single kernel context requires simple encoding"))
        }
        UserData::Fully(pdvs) => {
            if pdvs.is_empty() {
                return Err(invalid("empty fully-encoded data"));
            }
            for pdv in pdvs {
                let context = contexts
                    .iter()
                    .find(|item| item.id == pdv.context_id)
                    .ok_or(invalid("PDV context is not in the DCS"))?;
                if pdv
                    .transfer_syntax
                    .as_ref()
                    .is_some_and(|syntax| syntax.contents() != context.transfer_syntax.as_ref())
                {
                    return Err(invalid(
                        "PDV transfer syntax differs from negotiated syntax",
                    ));
                }
            }
            Ok(())
        }
    }
}
