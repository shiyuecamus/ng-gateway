//! Pure UACP frame validation and admitted decoding; IO backing belongs to FrameReader.

use super::{
    frame_buffer::FrameBuffer,
    received_chunk::ReceivedChunk,
    tcp_types::{
        AcknowledgeMessage, ErrorMessage, HelloMessage, MessageHeader, MessageType,
        ReverseHelloMessage, MESSAGE_HEADER_LEN,
    },
};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    DecodingOptions, Error, SimpleBinaryDecodable, StatusCode,
};
use std::io::Cursor;

#[cfg(test)]
#[path = "tcp_codec_admission_tests.rs"]
mod admission_tests;

/// A UACP message carries admission with every variable owned result.
#[derive(Debug)]
pub enum Message {
    /// Parsed Hello fields retain their own aggregate allocation credit.
    Hello(Decoded<HelloMessage>),
    /// An acknowledgement contains only inline fixed-width fields.
    Acknowledge(AcknowledgeMessage),
    /// Owned diagnostic reason remains admitted until its final observer retires.
    Error(Decoded<ErrorMessage>),
    /// Wire backing is moved into its actual secure-conversation owner.
    Chunk(ReceivedChunk),
    /// Owned reverse-hello identities retain their original decode credit.
    ReverseHello(Decoded<ReverseHelloMessage>),
}

/// Finite UACP frame contract and the original domain for owned input fields.
pub struct TcpCodec {
    options: DecodingOptions<'static>,
    budget: ByteBudget,
}

/// A finite UACP wire-frame ceiling from the receiver's negotiated buffer contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameSizeLimit(u32);
impl TryFrom<u32> for FrameSizeLimit {
    type Error = StatusCode;
    fn try_from(bytes: u32) -> Result<Self, Self::Error> {
        if bytes < MESSAGE_HEADER_LEN as u32 {
            return Err(StatusCode::BadOutOfRange);
        }
        Ok(Self(bytes))
    }
}
impl TryFrom<usize> for FrameSizeLimit {
    type Error = StatusCode;
    fn try_from(bytes: usize) -> Result<Self, Self::Error> {
        Self::try_from(u32::try_from(bytes).map_err(|_| StatusCode::BadOutOfRange)?)
    }
}
impl From<FrameSizeLimit> for usize {
    fn from(limit: FrameSizeLimit) -> Self {
        limit.0 as usize
    }
}

impl TcpCodec {
    /// Bind a finite initial frame ceiling and its original shared allocation domain.
    pub fn new(
        mut options: DecodingOptions<'static>,
        limit: FrameSizeLimit,
        budget: ByteBudget,
    ) -> Self {
        options.max_message_size = limit.into();
        Self { options, budget }
    }
    /// Borrow the original domain; frame leases never substitute a private per-frame pool.
    pub fn allocation_budget(&self) -> &ByteBudget {
        &self.budget
    }
    /// Negotiation may tighten the initial receive ceiling, including after reverse hello.
    pub fn restrict_frame_size(&mut self, limit: FrameSizeLimit) {
        self.options.max_message_size = self.options.max_message_size.min(limit.into());
    }
    /// Validate only fixed declarations before any body allocation or body read.
    pub fn frame_size(&self, bytes: &[u8; MESSAGE_HEADER_LEN]) -> Result<usize, Error> {
        let header = MessageHeader::decode(&mut Cursor::new(bytes), &self.options)?;
        if header.message_type == MessageType::Invalid {
            return Err(Error::new(
                StatusCode::BadTcpMessageTypeInvalid,
                "unrecognized UACP message type",
            ));
        }
        if (bytes.starts_with(b"OPN") || bytes.starts_with(b"CLO")) && bytes[3] != b'F' {
            return Err(Error::new(
                StatusCode::BadDecodingError,
                "channel-control frames must be final",
            ));
        }
        let size = header.message_size as usize;
        if size < MESSAGE_HEADER_LEN {
            return Err(Error::new(
                StatusCode::BadDecodingError,
                "UACP message is shorter than its fixed header",
            ));
        }
        if size > self.options.max_message_size {
            return Err(Error::new(
                StatusCode::BadTcpMessageTooLarge,
                "UACP wire frame exceeds negotiated receive ceiling",
            ));
        }
        Ok(size)
    }
    /// Consume one admitted complete frame; chunks keep its backing without a wire copy.
    pub fn decode_frame(&self, frame: FrameBuffer) -> Result<Message, Error> {
        if !frame.lease.is_admitted_by(&self.budget) || frame.lease.bytes() < frame.data.capacity()
        {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "incoming frame has another or insufficient allocation owner",
            ));
        }
        let fixed: &[u8; MESSAGE_HEADER_LEN] = frame
            .data
            .get(..MESSAGE_HEADER_LEN)
            .ok_or_else(|| Error::new(StatusCode::BadDecodingError, "missing UACP fixed header"))?
            .try_into()
            .map_err(|_| Error::new(StatusCode::BadDecodingError, "invalid UACP header width"))?;
        let size = self.frame_size(fixed)?;
        if size != frame.data.len() {
            return Err(Error::new(
                StatusCode::BadDecodingError,
                "incomplete UACP frame",
            ));
        }
        let header = MessageHeader::decode(&mut Cursor::new(&frame.data), &self.options)?;
        if header.message_type == MessageType::Chunk {
            return ReceivedChunk::from_admitted(frame).map(Message::Chunk);
        }
        let scope = DecodeScope::new(&self.budget);
        let options = DecodingOptions {
            allocation: Some(&scope),
            ..self.options.clone()
        };
        let mut input = Cursor::new(&frame.data);
        let message = match header.message_type {
            MessageType::Hello => HelloMessage::decode(&mut input, &options)
                .map(|v| scope.finish(v))
                .map(Message::Hello),
            MessageType::Acknowledge => {
                AcknowledgeMessage::decode(&mut input, &options).map(Message::Acknowledge)
            }
            MessageType::Error => ErrorMessage::decode(&mut input, &options)
                .map(|v| scope.finish(v))
                .map(Message::Error),
            MessageType::ReverseHello => ReverseHelloMessage::decode(&mut input, &options)
                .map(|v| scope.finish(v))
                .map(Message::ReverseHello),
            MessageType::Chunk | MessageType::Invalid => Err(Error::new(
                StatusCode::BadTcpMessageTypeInvalid,
                "unsupported UACP frame",
            )),
        };
        drop(frame);
        message
    }
}
