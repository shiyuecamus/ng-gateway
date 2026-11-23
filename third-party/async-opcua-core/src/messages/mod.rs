//! [RequestMessage] and [ResponseMessage], and utilities for working with these.

use std::io::Read;

use opcua_types::{BinaryEncodable, ContextOwned, EncodingResult, NodeId, ObjectId};

pub mod body;

mod request;
/// Typed outbound responses and decoded response discrimination.
pub mod response;

pub use request::RequestMessage;
pub use response::ResponseMessage;

use crate::comms::message_chunk::MessageChunkType;

/// Outbound protocol content, whether typed or already encoded for an async handoff.
pub trait OutboundMessage: BinaryEncodable {
    /// Get the message chunk type.
    fn message_type(&self) -> MessageChunkType;
    /// Get the message request handle.
    fn request_handle(&self) -> u32;

    /// Get the binary encoding type identifier placed before this message payload.
    fn type_id(&self) -> NodeId;

    /// Validate the original allocation domain before retaining or encoding this content.
    fn validate_for(&self, context: &ContextOwned) -> EncodingResult<()>;
}

/// A typed service message decoded from its binary encoding identifier.
pub trait Message: OutboundMessage {
    /// Decode the message by object ID.
    fn decode_by_object_id<S: Read>(
        stream: &mut S,
        object_id: ObjectId,
        ctx: &opcua_types::Context<'_>,
    ) -> EncodingResult<Self>
    where
        Self: Sized;
}
