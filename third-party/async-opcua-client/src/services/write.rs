//! Write preparation owns native admission before a governed submission.

use opcua_types::session::SessionAuthenticationToken;
use opcua_types::Error;

use opcua_types::admission::Decoded;

use std::time::{Duration, Instant};

use opcua_core::ResponseMessage;
use opcua_types::{IntegerId, StatusCode, WriteRequest, WriteResponse, WriteValue};

use crate::{
    session::{
        process_service_result, process_unexpected_response,
        request_builder::{builder_base, builder_error, RequestHeaderBuilder},
    },
    transport::state::Request,
    AsyncSecureChannel, Session, UARequest,
};

#[derive(Debug, Clone)]
/// Writes values to nodes by sending a [`WriteRequest`] to the server. Note that some servers may reject DataValues
/// containing source or server timestamps.
///
/// See OPC UA Part 4 - Services 5.11.4 for complete description of the service and error responses.
pub struct Write {
    nodes_to_write: Vec<WriteValue>,

    header: RequestHeaderBuilder,
    deadline: Option<Instant>,
}

builder_base!(Write);

impl Write {
    /// Construct a new call to the `Write` service.
    pub fn new(session: &Session) -> Self {
        Self {
            nodes_to_write: Vec::new(),
            deadline: None,
            header: RequestHeaderBuilder::new_from_session(session),
        }
    }

    /// Construct a new call to the `Write` service, setting header parameters manually.
    pub fn new_manual(
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            nodes_to_write: Vec::new(),
            deadline: None,
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
        }
    }

    /// Set a hard absolute deadline. This bounds security renewal, queueing,
    /// encoding, each native write, and the response wait; it takes precedence
    /// over a relative timeout and is never renewed by lower layers.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self.header.header.timeout_hint = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u32::MAX as u128) as u32;
        self
    }

    /// Set nodes to write, overwriting any that were set previously.
    pub fn nodes_to_write(mut self, nodes_to_write: Vec<WriteValue>) -> Self {
        self.nodes_to_write = nodes_to_write;
        self
    }

    /// Add a write value.
    pub fn node(mut self, node: impl Into<WriteValue>) -> Self {
        self.nodes_to_write.push(node.into());
        self
    }

    /// Admit and prepare the exact native association without enqueueing the Write.
    /// Security maintenance may run, but only [`PreparedWrite::send`] submits this
    /// operation. Dropping the returned owner releases unsent work.
    pub async fn prepare(self, channel: &AsyncSecureChannel) -> Result<PreparedWrite, Error> {
        if self.nodes_to_write.is_empty() {
            builder_error!(self, "write() was not supplied with any nodes to write");
            return Err(StatusCode::BadNothingToDo.into());
        }
        let deadline = self
            .deadline
            .or_else(|| Instant::now().checked_add(self.header.timeout))
            .ok_or(StatusCode::BadTimeout)?;
        let session_id = self.header.session_id;
        let request = WriteRequest {
            request_header: self.header.header,
            nodes_to_write: Some(self.nodes_to_write),
        };
        Ok(PreparedWrite {
            request: channel.prepare_until(request, deadline).await?,
            session_id,
        })
    }
}

/// An admitted Write bound to the original association and absolute deadline.
/// This owner cannot submit until the caller consumes it with [`Self::send`].
pub struct PreparedWrite {
    request: Request,
    session_id: u32,
}

impl PreparedWrite {
    /// Submit once and wait for the exact correlated native Write response.
    pub async fn send(self) -> Result<Decoded<WriteResponse>, Error> {
        let response = self.request.send().await?;
        let request_handle = response.as_ref().response_header().request_handle;
        response
            .try_map(|response| {
                if let ResponseMessage::Write(response) = response {
                    tracing::debug!(session_id = self.session_id, "Write completed");
                    process_service_result(&response.response_header)?;
                    Ok(*response)
                } else {
                    Err(process_unexpected_response(&response))
                }
            })
            .map_err(|status| Error::from(status).with_request_handle(request_handle))
    }
}

impl UARequest for Write {
    type Out = WriteResponse;

    async fn send<'a>(self, channel: &'a AsyncSecureChannel) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move { self.prepare(channel).await?.send().await }
            .await
            .map_err(|error: opcua_types::Error| error.with_request_handle(request_handle))
    }
}
