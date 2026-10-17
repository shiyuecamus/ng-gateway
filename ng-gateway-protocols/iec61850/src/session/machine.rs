//! X.225 kernel/duplex version-2 service state machine over established transport.
//!
//! States correspond to Annex A.8/A.9/A.15/A.16, with no tokens or transport
//! reuse. `now_ms` is supplied by the owner and never read from a system clock.
//! TIM after RF/DN/AB is required by §§7.5.2, 7.7.2 and 7.9.2. The same configured
//! duration bounds local connect/release waits as a documented local policy;
//! expiration of those waits aborts rather than claiming a clean release.
//!
//! An outgoing SPDU must be sent in transport order before `close_transport` is
//! executed. Any failed send must tear down transport and deliver TransportClosed.
//! No task, queue, socket, payload copy or automatic retry exists in this module.

use super::codec::{
    decode_tsdu, validate_outgoing, Abort, Connection, DecodeBudget, Refusal, Spdu,
};
use crate::error::ProtocolError;

/// Which endpoint initiated the underlying transport connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Sends CN and wins the original-transport-initiator release-collision rule.
    Initiator,
    /// Receives CN and waits for the initiator's DN during a release collision.
    Responder,
}

/// Observable state; collision flags distinguish local response and peer DN.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Established transport with no session (STA01C).
    TransportConnected,
    /// CN sent; waiting for AC or RF (STA02A).
    AwaitAccept,
    /// CN received; waiting for the local user (STA08).
    AwaitConnectResponse,
    /// Duplex session is open (STA713).
    Connected,
    /// FN sent; data can still arrive before peer FN/DN (STA03).
    AwaitDisconnect,
    /// Collision initiator sent DN and now waits for the responder's DN. Incoming
    /// data is forbidden because Vcoll remains true (Table A.9, predicate p10).
    AwaitCollisionDisconnect,
    /// FN received (STA09); collision requires role-specific DN ordering.
    AwaitReleaseResponse {
        /// A local FN was also sent.
        collision: bool,
        /// The peer's DN arrived during a collision.
        peer_disconnect: bool,
    },
    /// RF/DN/AA sent; waiting for transport closure with TIM running (STA16).
    AwaitTransportClose,
    /// AB sent; other SPDUs are discarded while AA/T-DISCONNECT/TIM is awaited.
    Aborting,
    /// Transport is closed or closure has been requested; create a new machine.
    Closed,
}

/// Requests are synchronous and do not take ownership of user data.
#[derive(Clone, Copy, Debug)]
pub enum Input<'a> {
    /// Issue S-CONNECT on an established initiator transport.
    Connect(Connection<'a>),
    /// Accept an indicated S-CONNECT; only duplex v2 is accepted.
    Accept(Connection<'a>),
    /// Reject an indicated S-CONNECT with an RF reason and optional reason-2 data.
    Refuse {
        /// A defined RF reason from X.225 §8.3.5.10.
        reason: u8,
        /// Opaque data, permitted only with reason 2.
        user_data: &'a [u8],
    },
    /// Issue S-DATA while connected or responding to an uncontended peer release.
    Data(&'a [u8]),
    /// Issue S-RELEASE, never requesting transport reuse.
    Release(&'a [u8]),
    /// Positive S-RELEASE response; negative release is not negotiated.
    AcceptRelease(&'a [u8]),
    /// S-U-ABORT; normal transport carries this SPDU.
    Abort(&'a [u8]),
    /// A validated SPDU. Prefer Session::receive for raw network input.
    Received(Spdu<'a>),
    /// Advance explicit timers without inventing network input.
    Tick,
    /// Transport has actually closed, cancelling every timer.
    TransportClosed,
}

/// Session-user notifications do not imply presentation or MMS association success.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Indication<'a> {
    /// Incoming connection proposal; upper layers must check their own selectors/profile.
    ConnectRequested(Connection<'a>),
    /// Peer accepted this session proposal.
    Connected(Connection<'a>),
    /// Peer refused; no session was established.
    Refused(Refusal<'a>),
    /// One complete unsegmented SSDU.
    Data(&'a [u8]),
    /// Peer requests release; a release collision may defer the allowed local response.
    ReleaseRequested(&'a [u8]),
    /// Peer DN confirms the local release request.
    ReleaseConfirmed(&'a [u8]),
    /// Peer explicitly aborted as session user.
    UserAborted(&'a [u8]),
    /// Provider error, malformed wire input, local timeout or transport loss.
    ProviderAborted,
}

/// Immediate effects for the caller to execute in order, with no hidden queue.
#[derive(Debug)]
pub struct Outcome<'a> {
    /// Send before closing transport. Encoding has its own independent budget.
    pub outgoing: Option<Spdu<'a>>,
    /// Session-user event, if any.
    pub indication: Option<Indication<'a>>,
    /// Close transport after flushing outgoing; never means a successful MMS operation.
    pub close_transport: bool,
    /// Wire diagnostic retained when raw input is rejected.
    pub protocol_error: Option<ProtocolError>,
}

impl<'a> Outcome<'a> {
    fn empty() -> Self {
        Self {
            outgoing: None,
            indication: None,
            close_transport: false,
            protocol_error: None,
        }
    }
    fn send(spdu: Spdu<'a>) -> Self {
        Self {
            outgoing: Some(spdu),
            ..Self::empty()
        }
    }
    fn indicate(indication: Indication<'a>) -> Self {
        Self {
            indication: Some(indication),
            ..Self::empty()
        }
    }
}

/// Fixed-size selector retained for AC validation; no incoming frame is pinned.
#[derive(Clone, Copy, Default)]
struct Selector {
    bytes: [u8; 16],
    length: usize,
}
impl Selector {
    fn from_slice(value: Option<&[u8]>) -> Result<Self, ProtocolError> {
        let value = value.unwrap_or(&[]);
        if value.len() > 16 {
            return Err(ProtocolError::InvalidSession(
                "session selector exceeds 16 octets",
            ));
        }
        let mut selector = Self::default();
        selector.bytes[..value.len()].copy_from_slice(value);
        selector.length = value.len();
        Ok(selector)
    }
    fn matches(&self, value: Option<&[u8]>) -> bool {
        value.is_none_or(|value| value == &self.bytes[..self.length])
    }
}

/// Single-transport session. Its only retained network-derived bytes are a selector.
pub struct Session {
    role: Role,
    state: State,
    timeout_ms: u64,
    last_time_ms: u64,
    deadline_ms: Option<u64>,
    calling_selector: Selector,
}

impl Session {
    /// Construct only after transport establishment. Timeout is local policy, not
    /// a hardcoded protocol default or evidence that an application operation failed.
    pub fn new(role: Role, timeout_ms: u64, now_ms: u64) -> Result<Self, ProtocolError> {
        if timeout_ms == 0 {
            return Err(ProtocolError::InvalidConfiguration(
                "session timeout must be positive",
            ));
        }
        Ok(Self {
            role,
            state: State::TransportConnected,
            timeout_ms,
            last_time_ms: now_ms,
            deadline_ms: None,
            calling_selector: Selector::default(),
        })
    }

    /// Current protocol state.
    pub const fn state(&self) -> State {
        self.state
    }
    /// The owner schedules this deadline using its monotonic clock.
    pub const fn next_deadline(&self) -> Option<u64> {
        self.deadline_ms
    }

    /// Whether a positive release response is currently legal. During collision,
    /// the original responder waits for peer DN before sending its own DN.
    /// A.5.4.7 defines Vtca=false for the transport initiator; A.7 defines
    /// p01=!Vtca. Therefore A.15's p69&p01 sends the initiator's DN first.
    pub const fn can_respond_release(&self) -> bool {
        matches!(
            self.state,
            State::AwaitReleaseResponse {
                collision: false,
                ..
            } | State::AwaitReleaseResponse {
                collision: true,
                peer_disconnect: true
            }
        ) || matches!(
            (self.role, self.state),
            (
                Role::Initiator,
                State::AwaitReleaseResponse {
                    collision: true,
                    ..
                }
            )
        )
    }

    /// Decode network input under an explicit cumulative budget. Malformed wire
    /// input produces AB and a diagnostic; unsupported CN features produce RF.
    pub fn receive<'a>(
        &mut self,
        now_ms: u64,
        input: &'a [u8],
        budget: &mut DecodeBudget,
    ) -> Result<Outcome<'a>, ProtocolError> {
        self.check_time(now_ms)?;
        if self.deadline_ms.is_some_and(|deadline| now_ms >= deadline) {
            return self.step(now_ms, Input::Tick);
        }
        match decode_tsdu(input, budget) {
            Ok(spdu) => self.step(now_ms, Input::Received(spdu)),
            Err(error) => {
                let mut outcome = if self.state == State::TransportConnected
                    && self.role == Role::Responder
                    && input.first() == Some(&13)
                    && matches!(error, ProtocolError::UnsupportedSession(_))
                {
                    self.refuse(now_ms, 134, &[])?
                } else if matches!(
                    self.state,
                    State::Closed | State::AwaitTransportClose | State::Aborting
                ) {
                    Outcome::empty()
                } else {
                    self.provider_abort(now_ms)?
                };
                if matches!(
                    error,
                    ProtocolError::LimitExceeded {
                        resource: "session TSDU bytes"
                            | "session input bytes"
                            | "session parameters"
                            | "session decode work"
                            | "session user data",
                        ..
                    } | ProtocolError::UnsupportedSession(_)
                        | ProtocolError::UnsupportedSpdu(_)
                ) {
                    if let Some(Spdu::Abort(abort)) = &mut outcome.outgoing {
                        abort.protocol_error = false;
                        abort.implementation_restriction = true;
                    }
                }
                outcome.protocol_error = Some(error);
                Ok(outcome)
            }
        }
    }

    /// Apply one event. Backward time and deadline overflow reject without a
    /// protocol-state transition. A deadline takes precedence over late input.
    pub fn step<'a>(
        &mut self,
        now_ms: u64,
        input: Input<'a>,
    ) -> Result<Outcome<'a>, ProtocolError> {
        self.check_time(now_ms)?;
        if matches!(input, Input::TransportClosed) {
            let indication = if matches!(
                self.state,
                State::Closed | State::AwaitTransportClose | State::Aborting
            ) {
                None
            } else {
                Some(Indication::ProviderAborted)
            };
            self.close();
            return Ok(Outcome {
                indication,
                ..Outcome::empty()
            });
        }
        if self.deadline_ms.is_some_and(|deadline| now_ms >= deadline) {
            return self.expire(now_ms);
        }
        let local_wire = match input {
            Input::Connect(value) => Some(Spdu::Connect(value)),
            Input::Accept(value) => Some(Spdu::Accept(value)),
            Input::Release(user_data) => Some(Spdu::Finish {
                release_transport: true,
                user_data,
            }),
            Input::AcceptRelease(user_data) => Some(Spdu::Disconnect(user_data)),
            Input::Refuse { reason, user_data } => Some(Spdu::Refuse(Refusal {
                user_reference: None,
                common_reference: None,
                additional_reference: None,
                reason,
                release_transport: true,
                versions: 2,
                requirements: if reason == 2 { Some(2) } else { None },
                user_data,
            })),
            Input::Abort(user_data) => Some(Spdu::Abort(Abort {
                release_transport: true,
                user_abort: true,
                protocol_error: false,
                unspecified: false,
                implementation_restriction: false,
                reflected_parameters: &[],
                user_data,
            })),
            _ => None,
        };
        if let Some(spdu) = local_wire {
            validate_outgoing(spdu)?;
        }
        match input {
            Input::Tick => Ok(Outcome::empty()),
            Input::Connect(connection)
                if self.role == Role::Initiator && self.state == State::TransportConnected =>
            {
                validate_profile(connection)?;
                validate_local_connection(connection)?;
                let selector = Selector::from_slice(connection.calling_selector)?;
                let deadline = self.deadline(now_ms)?;
                self.calling_selector = selector;
                self.state = State::AwaitAccept;
                self.deadline_ms = Some(deadline);
                Ok(Outcome::send(Spdu::Connect(connection)))
            }
            Input::Accept(connection) if self.state == State::AwaitConnectResponse => {
                validate_profile(connection)?;
                validate_local_connection(connection)?;
                if !self.calling_selector.matches(connection.calling_selector) {
                    return Err(ProtocolError::InvalidSession(
                        "AC calling selector differs from CN",
                    ));
                }
                self.state = State::Connected;
                self.deadline_ms = None;
                Ok(Outcome::send(Spdu::Accept(connection)))
            }
            Input::Refuse { reason, user_data } if self.state == State::AwaitConnectResponse => {
                self.refuse(now_ms, reason, user_data)
            }
            Input::Data(data)
                if self.state == State::Connected
                    || matches!(
                        self.state,
                        State::AwaitReleaseResponse {
                            collision: false,
                            ..
                        }
                    ) =>
            {
                if data.is_empty() {
                    return Err(ProtocolError::InvalidSession("S-DATA cannot be empty"));
                }
                Ok(Outcome::send(Spdu::Data(data)))
            }
            Input::Release(data) if self.state == State::Connected => {
                let deadline = self.deadline(now_ms)?;
                self.state = State::AwaitDisconnect;
                self.deadline_ms = Some(deadline);
                Ok(Outcome::send(Spdu::Finish {
                    release_transport: true,
                    user_data: data,
                }))
            }
            Input::Release(data)
                if matches!(
                    self.state,
                    State::AwaitReleaseResponse {
                        collision: false,
                        ..
                    }
                ) =>
            {
                let deadline = self.deadline(now_ms)?;
                self.state = State::AwaitReleaseResponse {
                    collision: true,
                    peer_disconnect: false,
                };
                self.deadline_ms = Some(deadline);
                Ok(Outcome::send(Spdu::Finish {
                    release_transport: true,
                    user_data: data,
                }))
            }
            Input::AcceptRelease(data) if self.can_respond_release() => {
                let deadline = self.deadline(now_ms)?;
                self.state = match self.state {
                    State::AwaitReleaseResponse {
                        collision: true,
                        peer_disconnect: false,
                    } => State::AwaitCollisionDisconnect,
                    _ => State::AwaitTransportClose,
                };
                self.deadline_ms = Some(deadline);
                Ok(Outcome::send(Spdu::Disconnect(data)))
            }
            Input::Abort(data)
                if !matches!(
                    self.state,
                    State::Closed | State::AwaitTransportClose | State::Aborting
                ) =>
            {
                let deadline = self.deadline(now_ms)?;
                self.state = State::Aborting;
                self.deadline_ms = Some(deadline);
                Ok(Outcome::send(Spdu::Abort(Abort {
                    release_transport: true,
                    user_abort: true,
                    protocol_error: false,
                    unspecified: false,
                    implementation_restriction: false,
                    reflected_parameters: &[],
                    user_data: data,
                })))
            }
            Input::Received(spdu) => self.received(now_ms, spdu),
            _ => Err(ProtocolError::InvalidSessionState(
                "service request is not permitted in this state",
            )),
        }
    }

    fn received<'a>(&mut self, now_ms: u64, spdu: Spdu<'a>) -> Result<Outcome<'a>, ProtocolError> {
        if matches!(self.state, State::Closed | State::AwaitTransportClose) {
            return Ok(Outcome::empty());
        }
        if self.state == State::Aborting {
            if spdu == Spdu::AbortAccept {
                self.close();
                return Ok(Outcome {
                    close_transport: true,
                    ..Outcome::empty()
                });
            }
            return Ok(Outcome::empty());
        }
        if let Spdu::Abort(abort) = spdu {
            let indication = Some(if abort.user_abort {
                Indication::UserAborted(abort.user_data)
            } else {
                Indication::ProviderAborted
            });
            // §7.9.3 permits immediate T-DISCONNECT; an AB requesting reuse in
            // response to CN is acknowledged first, then our local no-reuse policy closes.
            let outgoing = if self.state == State::AwaitAccept && !abort.release_transport {
                Some(Spdu::AbortAccept)
            } else {
                None
            };
            self.close();
            return Ok(Outcome {
                outgoing,
                indication,
                close_transport: true,
                protocol_error: None,
            });
        }
        match (self.state, spdu) {
            (State::TransportConnected, Spdu::Connect(connection))
                if self.role == Role::Responder =>
            {
                if connection.versions & 2 == 0 {
                    return self.refuse(now_ms, 132, &[]);
                }
                if validate_profile(connection).is_err() {
                    return self.refuse(now_ms, 134, &[]);
                }
                let selector = Selector::from_slice(connection.calling_selector)?;
                let deadline = self.deadline(now_ms)?;
                self.calling_selector = selector;
                self.state = State::AwaitConnectResponse;
                self.deadline_ms = Some(deadline);
                Ok(Outcome::indicate(Indication::ConnectRequested(connection)))
            }
            (State::AwaitAccept, Spdu::Accept(connection)) => {
                if validate_profile(connection).is_err()
                    || !self.calling_selector.matches(connection.calling_selector)
                {
                    return self.provider_abort(now_ms);
                }
                self.state = State::Connected;
                self.deadline_ms = None;
                Ok(Outcome::indicate(Indication::Connected(connection)))
            }
            (State::AwaitAccept, Spdu::Refuse(refusal)) => {
                self.close();
                Ok(Outcome {
                    indication: Some(Indication::Refused(refusal)),
                    close_transport: true,
                    ..Outcome::empty()
                })
            }
            (State::Connected | State::AwaitDisconnect, Spdu::Data(data)) => {
                Ok(Outcome::indicate(Indication::Data(data)))
            }
            (State::Connected, Spdu::Finish { user_data, .. }) => {
                let deadline = self.deadline(now_ms)?;
                self.state = State::AwaitReleaseResponse {
                    collision: false,
                    peer_disconnect: false,
                };
                self.deadline_ms = Some(deadline);
                Ok(Outcome::indicate(Indication::ReleaseRequested(user_data)))
            }
            (State::AwaitDisconnect, Spdu::Finish { user_data, .. }) => {
                self.state = State::AwaitReleaseResponse {
                    collision: true,
                    peer_disconnect: false,
                };
                Ok(Outcome::indicate(Indication::ReleaseRequested(user_data)))
            }
            (State::AwaitDisconnect | State::AwaitCollisionDisconnect, Spdu::Disconnect(data)) => {
                self.close();
                Ok(Outcome {
                    indication: Some(Indication::ReleaseConfirmed(data)),
                    close_transport: true,
                    ..Outcome::empty()
                })
            }
            (
                State::AwaitReleaseResponse {
                    collision: true,
                    peer_disconnect: false,
                },
                Spdu::Disconnect(data),
            ) if self.role == Role::Responder => {
                self.state = State::AwaitReleaseResponse {
                    collision: true,
                    peer_disconnect: true,
                };
                Ok(Outcome::indicate(Indication::ReleaseConfirmed(data)))
            }
            (_, Spdu::EmptyGiveTokens) => Ok(Outcome::empty()),
            (State::TransportConnected, _) => {
                self.close();
                Ok(Outcome {
                    close_transport: true,
                    ..Outcome::empty()
                })
            }
            _ => self.provider_abort(now_ms),
        }
    }

    fn refuse<'a>(
        &mut self,
        now_ms: u64,
        reason: u8,
        data: &'a [u8],
    ) -> Result<Outcome<'a>, ProtocolError> {
        if !matches!(reason, 0..=2 | 129..=134) || (reason != 2 && !data.is_empty()) {
            return Err(ProtocolError::InvalidSession("invalid local refusal"));
        }
        let deadline = self.deadline(now_ms)?;
        self.state = State::AwaitTransportClose;
        self.deadline_ms = Some(deadline);
        Ok(Outcome::send(Spdu::Refuse(Refusal {
            user_reference: None,
            common_reference: None,
            additional_reference: None,
            reason,
            release_transport: true,
            versions: 2,
            requirements: if reason == 2 { Some(2) } else { None },
            user_data: data,
        })))
    }

    fn provider_abort<'a>(&mut self, now_ms: u64) -> Result<Outcome<'a>, ProtocolError> {
        let deadline = self.deadline(now_ms)?;
        self.state = State::Aborting;
        self.deadline_ms = Some(deadline);
        Ok(Outcome {
            outgoing: Some(Spdu::Abort(Abort {
                release_transport: true,
                user_abort: false,
                protocol_error: true,
                unspecified: false,
                implementation_restriction: false,
                reflected_parameters: &[],
                user_data: &[],
            })),
            indication: Some(Indication::ProviderAborted),
            ..Outcome::empty()
        })
    }
    fn expire<'a>(&mut self, now_ms: u64) -> Result<Outcome<'a>, ProtocolError> {
        if matches!(self.state, State::AwaitTransportClose | State::Aborting) {
            self.close();
            Ok(Outcome {
                close_transport: true,
                ..Outcome::empty()
            })
        } else {
            let mut result = self.provider_abort(now_ms)?;
            if let Some(Spdu::Abort(abort)) = &mut result.outgoing {
                abort.protocol_error = false;
                abort.unspecified = true;
            }
            Ok(result)
        }
    }
    fn check_time(&mut self, now_ms: u64) -> Result<(), ProtocolError> {
        if now_ms < self.last_time_ms {
            return Err(ProtocolError::NonMonotonicTime);
        }
        self.last_time_ms = now_ms;
        Ok(())
    }
    fn deadline(&self, now_ms: u64) -> Result<u64, ProtocolError> {
        now_ms
            .checked_add(self.timeout_ms)
            .ok_or(ProtocolError::DeadlineOverflow)
    }
    fn close(&mut self) {
        self.state = State::Closed;
        self.deadline_ms = None;
    }
}

fn validate_local_connection(connection: Connection<'_>) -> Result<(), ProtocolError> {
    if connection.extended_concatenation {
        return Err(ProtocolError::UnsupportedSession(
            "local endpoint cannot advertise extended-concatenation reception",
        ));
    }
    Ok(())
}

fn validate_profile(connection: Connection<'_>) -> Result<(), ProtocolError> {
    if connection.versions & 2 == 0 {
        return Err(ProtocolError::UnsupportedSession(
            "protocol version 2 is required",
        ));
    }
    if connection.requirements != 2
        || connection.unsupported_parameters
        || connection.max_tsdu != [0, 0]
    {
        return Err(ProtocolError::UnsupportedSession(
            "only unsegmented kernel/duplex without tokens is supported",
        ));
    }
    Selector::from_slice(connection.calling_selector)?;
    Selector::from_slice(connection.called_selector)?;
    Ok(())
}
