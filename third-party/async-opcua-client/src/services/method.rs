//! Prepare one association-bound Method service before the gateway's durable
//! dispatch grant. The returned owner is deliberately neither Clone nor retryable.

use crate::{
    session::process_unexpected_response, session_identity::SessionIdentity,
    transport::state::Request, AsyncSecureChannel, Session,
};
use opcua_core::ResponseMessage;
use opcua_types::{
    admission::Decoded, CallMethodRequest, CallRequest, CallResponse, Error, IntegerId, StatusCode,
};
use std::time::Instant;

/// An admitted, encoded, still-unsent Call bound to the original server session.
/// Dropping this value never publishes its request to the native transport.
#[must_use]
pub struct PreparedCall<'a> {
    channel: &'a AsyncSecureChannel,
    identity: SessionIdentity,
    request: Request,
    handle: IntegerId,
    expected: usize,
}

impl<'a> PreparedCall<'a> {
    /// Capture the verified identity, reserve the service lane, encode the exact input
    /// and complete security maintenance under the caller's original monotonic deadline.
    pub async fn prepare(
        session: &'a Session,
        identity: &SessionIdentity,
        methods: Vec<CallMethodRequest>,
        deadline: Instant,
    ) -> Result<Self, Error> {
        if methods.is_empty() {
            return Err(StatusCode::BadNothingToDo.into());
        }
        let expected = methods.len();
        let channel = session.channel();
        let header = channel.make_session_header_until(identity, deadline)?;
        let handle = header.request_handle;
        let request = channel
            .prepare_until(
                CallRequest {
                    request_header: header,
                    methods_to_call: Some(methods),
                },
                deadline,
            )
            .await
            .map_err(|error| error.with_request_handle(handle))?;
        Ok(Self {
            channel,
            identity: identity.clone(),
            request,
            handle,
            expected,
        })
    }

    /// Handle of the exact admitted request, available before transport publication.
    pub fn request_handle(&self) -> IntegerId {
        self.handle
    }

    /// Atomically check the original server session at the native enqueue boundary.
    /// Return the complete correlated response, including item-level rejection details.
    pub async fn send(self) -> Result<Decoded<CallResponse>, CallFailure> {
        let handle = self.handle;
        let uncertain = |error: Error| CallFailure::Uncertain(error.with_request_handle(handle));
        let pending = self
            .channel
            .submit_session_request(&self.identity, self.request)
            .map_err(|status| {
                CallFailure::NotSubmitted(Error::from(status).with_request_handle(handle))
            })?;
        let result = pending.await.map_err(uncertain)?;
        let header = result.as_ref().response_header();
        if header.request_handle != handle {
            return Err(uncertain(StatusCode::BadUnknownResponse.into()));
        }
        if header.service_result.is_bad()
            && matches!(
                result.as_ref(),
                ResponseMessage::Call(_) | ResponseMessage::ServiceFault(_)
            )
        {
            return Err(CallFailure::Rejected(
                Error::from(header.service_result).with_request_handle(handle),
            ));
        }
        result
            .try_map(|message| {
                let ResponseMessage::Call(response) = message else {
                    return Err(process_unexpected_response(&message));
                };
                if !response.response_header.service_result.is_good()
                    || response.results.as_ref().map(Vec::len) != Some(self.expected)
                    || response
                        .diagnostic_infos
                        .as_ref()
                        .is_some_and(|v| !v.is_empty() && v.len() != self.expected)
                {
                    return Err(StatusCode::BadUnexpectedError);
                }
                Ok(*response)
            })
            .map_err(|status| uncertain(Error::from(status)))
    }
}

/// Keep pre-queue refusal, correlated service rejection and uncertain effects distinct.
#[derive(Debug)]
pub enum CallFailure {
    /// This owner never enqueued the request.
    NotSubmitted(Error),
    /// The same native response handle carried a negative service result.
    Rejected(Error),
    /// No complete, matching Method result is available after handoff.
    Uncertain(Error),
}

impl From<CallFailure> for Error {
    fn from(value: CallFailure) -> Self {
        match value {
            CallFailure::NotSubmitted(error)
            | CallFailure::Rejected(error)
            | CallFailure::Uncertain(error) => error,
        }
    }
}
