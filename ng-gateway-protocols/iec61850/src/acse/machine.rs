//! X.227 (04/1995) kernel sequencing over a Presentation service owner.
//!
//! §7.1 associates during P-CONNECT, §7.2 releases during P-RELEASE, and
//! §7.2.3.5 requires the original association initiator to answer a collision
//! first. RLRE reason is never interpreted as an affirmative/negative result.
//! This subset uses session-v2 duplex without negotiated release: negative
//! release is an explicit unsupported feature. Timers are local bounded-wait
//! policy, not an invented standard ACSE timer or proof of remote failure.

use super::codec::{
    Abort, AbortSource, AssociateRequest, AssociateResponse, AssociateResult, Diagnostic, Release,
};
use crate::{asn1::ObjectIdentifier, error::ProtocolError};
use bytes::Bytes;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Initiator,
    Responder,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    AwaitAssociateConfirmation,
    AwaitAssociateResponse,
    Associated,
    AwaitReleaseConfirmation,
    AwaitReleaseResponse,
    CollisionInitiatorAwaitResponse,
    CollisionInitiatorAwaitConfirmation,
    CollisionResponderAwaitConfirmation,
    CollisionResponderAwaitResponse,
    Closed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectResult {
    Accepted,
    UserRejected,
    ProviderRejected,
}
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub wait_timeout_ms: u64,
    pub max_context_oid_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            wait_timeout_ms: 10_000,
            max_context_oid_bytes: 128,
        }
    }
}
#[derive(Debug)]
pub enum Input<'a, 'wire> {
    Associate(&'a AssociateRequest<'wire>),
    ConnectIndication(&'a AssociateRequest<'wire>),
    AssociateResponse(&'a AssociateResponse<'wire>),
    ConnectConfirmation {
        result: ConnectResult,
        response: Option<&'a AssociateResponse<'wire>>,
    },
    Release(&'a Release<'wire>),
    ReleaseIndication(&'a Release<'wire>),
    AcceptRelease(&'a Release<'wire>),
    ReleaseConfirmation {
        affirmative: bool,
        response: &'a Release<'wire>,
    },
    Abort(&'a Abort<'wire>),
    AbortIndication(&'a Abort<'wire>),
    ProviderAbort,
    Tick,
}
#[derive(Debug)]
pub enum Outgoing<'a, 'wire> {
    Connect(&'a AssociateRequest<'wire>),
    ConnectResponse(&'a AssociateResponse<'wire>),
    /// Send AARE rejected-permanent, diagnostic provider/no-common-acse-version,
    /// on a P-CONNECT response with user-rejection; no user indication is issued.
    RejectNoCommonVersion(&'a ObjectIdentifier<'wire>),
    Release(&'a Release<'wire>),
    AffirmativeReleaseResponse(&'a Release<'wire>),
    UserAbort(&'a Abort<'wire>),
    /// Encode ABRT with source=provider and no information, then P-U-ABORT.
    ProviderAbort,
}
#[derive(Debug)]
pub enum Indication<'a, 'wire> {
    Associate(&'a AssociateRequest<'wire>),
    Accepted(&'a AssociateResponse<'wire>),
    Rejected {
        presentation: ConnectResult,
        response: Option<&'a AssociateResponse<'wire>>,
    },
    Release(&'a Release<'wire>),
    ReleaseConfirmed(&'a Release<'wire>),
    Aborted {
        source: AbortSource,
        abort: Option<&'a Abort<'wire>>,
    },
}
#[derive(Debug)]
pub struct Outcome<'a, 'wire> {
    pub outgoing: Option<Outgoing<'a, 'wire>>,
    pub indication: Option<Indication<'a, 'wire>>,
    pub protocol_error: Option<ProtocolError>,
}
impl Outcome<'_, '_> {
    fn empty() -> Self {
        Self {
            outgoing: None,
            indication: None,
            protocol_error: None,
        }
    }
}
/// One association attempt, with no tasks, IO, retries, or implicit clock reads.
pub struct Association {
    role: Role,
    state: State,
    limits: Limits,
    last_now: u64,
    deadline: Option<u64>,
    context: Bytes,
}
impl Association {
    pub fn new(role: Role, limits: Limits, now_ms: u64) -> Result<Self, ProtocolError> {
        if limits.wait_timeout_ms == 0 || limits.max_context_oid_bytes == 0 {
            return Err(ProtocolError::InvalidConfiguration("zero ACSE state limit"));
        }
        Ok(Self {
            role,
            state: State::Idle,
            limits,
            last_now: now_ms,
            deadline: None,
            context: Bytes::new(),
        })
    }
    pub const fn state(&self) -> State {
        self.state
    }
    pub const fn next_deadline_ms(&self) -> Option<u64> {
        self.deadline
    }
    fn waiting(&mut self, state: State, now: u64) -> Result<(), ProtocolError> {
        let deadline = now
            .checked_add(self.limits.wait_timeout_ms)
            .ok_or(ProtocolError::DeadlineOverflow)?;
        self.state = state;
        self.deadline = Some(deadline);
        Ok(())
    }
    fn finish(&mut self, state: State) {
        self.state = state;
        self.deadline = None;
        if state == State::Closed {
            self.context = Bytes::new();
        }
    }
    fn remember(&mut self, request: &AssociateRequest<'_>) -> Result<(), ProtocolError> {
        let oid = request.application_context.contents();
        if oid.len() > self.limits.max_context_oid_bytes {
            return Err(ProtocolError::LimitExceeded {
                resource: "ACSE retained context OID",
                limit: self.limits.max_context_oid_bytes,
            });
        }
        if !request.version_one {
            return Err(ProtocolError::UnsupportedAssociation {
                layer: "ACSE",
                feature: "peer did not offer version 1",
            });
        }
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(oid.len())
            .map_err(|_| ProtocolError::AllocationFailed)?;
        owned.extend_from_slice(oid);
        self.context = Bytes::from(owned);
        Ok(())
    }
    fn response_valid(&self, response: &AssociateResponse<'_>) -> Result<(), ProtocolError> {
        if response.application_context.contents() != self.context.as_ref() {
            return Err(ProtocolError::InvalidSchema {
                layer: "ACSE",
                reason: "response application context was not proposed",
            });
        }
        if matches!(
            response.diagnostic,
            Diagnostic::User(15..) | Diagnostic::Provider(3..)
        ) {
            return Err(ProtocolError::InvalidSchema {
                layer: "ACSE",
                reason: "invalid response diagnostic",
            });
        }
        Ok(())
    }
    fn abort<'a, 'wire>(&mut self, error: Option<ProtocolError>) -> Outcome<'a, 'wire> {
        let indicated = self.state != State::Idle;
        self.finish(State::Closed);
        Outcome {
            outgoing: Some(Outgoing::ProviderAbort),
            indication: indicated.then_some(Indication::Aborted {
                source: AbortSource::Provider,
                abort: None,
            }),
            protocol_error: error,
        }
    }
    pub fn step<'a, 'wire>(
        &mut self,
        input: Input<'a, 'wire>,
        now_ms: u64,
    ) -> Result<Outcome<'a, 'wire>, ProtocolError> {
        if now_ms < self.last_now {
            return Err(ProtocolError::NonMonotonicTime);
        }
        self.last_now = now_ms;
        if self.deadline.is_some_and(|deadline| now_ms >= deadline) {
            return Ok(self.abort(Some(ProtocolError::InvalidSchema {
                layer: "ACSE",
                reason: "local association wait deadline elapsed",
            })));
        }
        match input {
            Input::ProviderAbort => {
                self.finish(State::Closed);
                return Ok(Outcome {
                    indication: Some(Indication::Aborted {
                        source: AbortSource::Provider,
                        abort: None,
                    }),
                    ..Outcome::empty()
                });
            }
            Input::AbortIndication(abort) if self.state != State::Closed => {
                self.finish(State::Closed);
                return Ok(Outcome {
                    indication: Some(Indication::Aborted {
                        source: abort.source,
                        abort: Some(abort),
                    }),
                    ..Outcome::empty()
                });
            }
            Input::Abort(abort) if !matches!(self.state, State::Idle | State::Closed) => {
                self.finish(State::Closed);
                return Ok(Outcome {
                    outgoing: Some(Outgoing::UserAbort(abort)),
                    ..Outcome::empty()
                });
            }
            Input::Tick => return Ok(Outcome::empty()),
            _ => {}
        }
        let mut outcome = Outcome::empty();
        match (self.state, input) {
            (State::Idle, Input::Associate(request)) if self.role == Role::Initiator => {
                self.remember(request)?;
                self.waiting(State::AwaitAssociateConfirmation, now_ms)?;
                outcome.outgoing = Some(Outgoing::Connect(request));
            }
            (State::Idle, Input::ConnectIndication(request)) if self.role == Role::Responder => {
                if !request.version_one {
                    self.finish(State::Closed);
                    outcome.outgoing = Some(Outgoing::RejectNoCommonVersion(
                        &request.application_context,
                    ));
                    return Ok(outcome);
                }
                self.remember(request)?;
                self.waiting(State::AwaitAssociateResponse, now_ms)?;
                outcome.indication = Some(Indication::Associate(request));
            }
            (State::AwaitAssociateResponse, Input::AssociateResponse(response)) => {
                self.response_valid(response)?;
                self.finish(if response.result == AssociateResult::Accepted {
                    State::Associated
                } else {
                    State::Closed
                });
                outcome.outgoing = Some(Outgoing::ConnectResponse(response));
            }
            (
                State::AwaitAssociateConfirmation,
                Input::ConnectConfirmation { result, response },
            ) => {
                if result == ConnectResult::ProviderRejected {
                    if response.is_some() {
                        return Ok(self.abort(Some(ProtocolError::InvalidSchema {
                            layer: "ACSE",
                            reason: "presentation-provider rejection contained AARE",
                        })));
                    }
                    self.finish(State::Closed);
                    outcome.indication = Some(Indication::Rejected {
                        presentation: result,
                        response: None,
                    });
                } else {
                    let Some(response) = response else {
                        return Ok(self.abort(Some(ProtocolError::InvalidSchema {
                            layer: "ACSE",
                            reason: "missing AARE on presentation confirmation",
                        })));
                    };
                    if let Err(error) = self.response_valid(response) {
                        return Ok(self.abort(Some(error)));
                    }
                    if (result == ConnectResult::Accepted)
                        != (response.result == AssociateResult::Accepted)
                    {
                        return Ok(self.abort(Some(ProtocolError::InvalidSchema {
                            layer: "ACSE",
                            reason: "presentation and ACSE acceptance disagree",
                        })));
                    }
                    self.finish(if result == ConnectResult::Accepted {
                        State::Associated
                    } else {
                        State::Closed
                    });
                    outcome.indication = Some(if result == ConnectResult::Accepted {
                        Indication::Accepted(response)
                    } else {
                        Indication::Rejected {
                            presentation: result,
                            response: Some(response),
                        }
                    });
                }
            }
            (State::Associated, Input::Release(release)) => {
                self.waiting(State::AwaitReleaseConfirmation, now_ms)?;
                outcome.outgoing = Some(Outgoing::Release(release));
            }
            (State::Associated, Input::ReleaseIndication(release)) => {
                self.waiting(State::AwaitReleaseResponse, now_ms)?;
                outcome.indication = Some(Indication::Release(release));
            }
            (State::AwaitReleaseConfirmation, Input::ReleaseIndication(release)) => {
                self.state = if self.role == Role::Initiator {
                    State::CollisionInitiatorAwaitResponse
                } else {
                    State::CollisionResponderAwaitConfirmation
                };
                outcome.indication = Some(Indication::Release(release));
            }
            (
                State::AwaitReleaseResponse | State::CollisionResponderAwaitResponse,
                Input::AcceptRelease(release),
            ) => {
                self.finish(State::Closed);
                outcome.outgoing = Some(Outgoing::AffirmativeReleaseResponse(release));
            }
            (State::CollisionInitiatorAwaitResponse, Input::AcceptRelease(release)) => {
                self.state = State::CollisionInitiatorAwaitConfirmation;
                outcome.outgoing = Some(Outgoing::AffirmativeReleaseResponse(release));
            }
            (
                State::AwaitReleaseConfirmation
                | State::CollisionInitiatorAwaitConfirmation
                | State::CollisionResponderAwaitConfirmation,
                Input::ReleaseConfirmation {
                    affirmative,
                    response,
                },
            ) => {
                if !affirmative {
                    return Ok(self.abort(Some(ProtocolError::UnsupportedAssociation {
                        layer: "ACSE",
                        feature:
                            "negative release without negotiated-release session functional unit",
                    })));
                }
                if self.state == State::CollisionResponderAwaitConfirmation {
                    self.state = State::CollisionResponderAwaitResponse;
                } else {
                    self.finish(State::Closed);
                }
                outcome.indication = Some(Indication::ReleaseConfirmed(response));
            }
            (
                _,
                Input::ConnectIndication(_)
                | Input::ConnectConfirmation { .. }
                | Input::ReleaseIndication(_)
                | Input::ReleaseConfirmation { .. }
                | Input::AbortIndication(_),
            ) => {
                return Ok(self.abort(Some(ProtocolError::InvalidSchema {
                    layer: "ACSE",
                    reason: "unexpected presentation service indication",
                })))
            }
            _ => {
                return Err(ProtocolError::InvalidSchema {
                    layer: "ACSE",
                    reason: "local primitive not legal in this state",
                })
            }
        }
        Ok(outcome)
    }
}
