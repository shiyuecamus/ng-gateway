//! A response crosses asynchronous handoff only as admitted, erased binary content.

use opcua_core::{
    comms::secure_channel::SecureChannel,
    messages::{body::MessageBody, response::ServiceResponse},
};
use opcua_types::{
    admission::{DecodeScope, Decoded},
    ContextOwned, ServiceFault, StatusCode,
};

use crate::transport::tcp::TcpTransport;

/// Encoded content or a typed terminal encoding failure; no unguarded DTO can enter this owner.
pub(crate) struct Response {
    body: Result<MessageBody, StatusCode>,
    status: StatusCode,
    name: &'static str,
    pub request_id: u32,
}

impl Response {
    /// Encode while the actual DTO/field owners are still borrowed by the producer.
    /// The envelope itself has no independent heap allocation: MessageBody owns its real backing.
    pub(crate) fn encode(
        message: &impl ServiceResponse,
        request_id: u32,
        context: &ContextOwned,
    ) -> Decoded<Self> {
        let body = MessageBody::new(message, context).map_err(|error| error.status());
        let status = body
            .as_ref()
            .err()
            .copied()
            .unwrap_or_else(|| message.service_result());
        DecodeScope::new(context.allocation_budget()).finish(Self {
            body,
            status,
            name: message.response_name(),
            request_id,
        })
    }

    /// Construct a fixed-size fault and admit its actual binary payload before handoff.
    pub(crate) fn fault(
        handle: u32,
        status: StatusCode,
        request_id: u32,
        context: &ContextOwned,
    ) -> Decoded<Self> {
        Self::encode(&ServiceFault::new(handle, status), request_id, context)
    }

    /// Finish a service result while borrowing its complete real producer value.
    pub(crate) fn from_result<T: ServiceResponse>(
        result: Result<T, StatusCode>,
        handle: u32,
        request_id: u32,
        context: &ContextOwned,
    ) -> Decoded<Self> {
        match result {
            Ok(value) => Self::encode(&value, request_id, context),
            Err(status) => Self::fault(handle, status, request_id, context),
        }
    }

    /// Distinguish preparation failure from an actual service-result status before committing queues.
    pub(crate) fn encoding_error(&self) -> Option<StatusCode> {
        self.body.as_ref().err().copied()
    }

    /// Scalar diagnostics never retain or format the original payload.
    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }
    /// Stable response kind captured from the actual typed producer.
    pub(crate) fn response_name(&self) -> &'static str {
        self.name
    }

    /// The writer assigns security/sequence state to the actual encoded owner.
    pub(crate) fn enqueue(
        self,
        transport: &mut TcpTransport,
        channel: &mut SecureChannel,
    ) -> Result<(), StatusCode> {
        transport.enqueue_message_for_send(channel, self.body?, self.request_id)
    }
}
