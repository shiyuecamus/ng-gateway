// SPDX-License-Identifier: MPL-2.0

//! Authenticated, direction-specific ownership of incoming request messages.

use opcua_core::{
    comms::{
        chunker::Chunker,
        message_chunk::{MessageChunk, MessageIsFinalType},
        message_chunk_info::ChunkInfo,
        secure_channel::SecureChannel,
        sequence_number::SequenceNumberHandle,
        tcp_codec::Message,
    },
    RequestMessage,
};
use opcua_types::{Error, StatusCode};

/// A complete native request with its original transport correlation.
#[derive(Debug)]
pub(crate) struct Request {
    /// The decoded payload admitted by the exact incoming contract.
    pub message: RequestMessage,
    /// Original envelope metadata required by session and security processing.
    pub chunk_info: ChunkInfo,
    /// Native transport correlation for the resulting response.
    pub request_id: u32,
}

impl Request {
    /// Decode only after the receiver has admitted and validated every chunk.
    fn decode(
        chunks: &[MessageChunk],
        first: ChunkInfo,
        channel: &SecureChannel,
    ) -> Result<Self, Error> {
        let request_id = first.sequence_header.request_id;
        let message = Chunker::decode(chunks, channel, None)
            .map_err(|error| error.with_request_id(request_id))?;
        Ok(Self {
            message,
            chunk_info: first,
            request_id,
        })
    }
}

/// Only a genuinely fragmented message needs a chunk-vector allocation.
struct PartialMessage {
    /// Keep the first envelope once; later chunks retain no metadata mirror.
    first: ChunkInfo,
    /// Authenticated fragments in their original receive order.
    chunks: Vec<MessageChunk>,
    /// Unencrypted body bytes already retained by this exact owner.
    body_bytes: usize,
}

/// Incoming request admission never borrows the peer's response-send limits.
pub(super) struct RequestReceiver {
    /// Local incoming body bound, independent of outbound response policy.
    max_message_size: usize,
    /// Local incoming count bound, including the final ordinary chunk.
    max_chunk_count: usize,
    /// Association-wide sequence state, selected after the initial security policy.
    sequence_numbers: Option<SequenceNumberHandle>,
    /// No partial owner or extra vector is needed for single-frame requests.
    partial: Option<PartialMessage>,
}

impl RequestReceiver {
    /// Bind one association to the exact request limits advertised in ACK.
    pub(super) fn new(max_message_size: usize, max_chunk_count: usize) -> Self {
        Self {
            max_message_size,
            max_chunk_count,
            sequence_numbers: None,
            partial: None,
        }
    }

    /// Verify the envelope and release all partial ownership on a receive failure.
    pub(super) fn receive(
        &mut self,
        message: Message,
        channel: &mut SecureChannel,
    ) -> Result<Option<Request>, Error> {
        let result = match message {
            Message::Chunk(chunk) => self.receive_chunk(chunk, channel),
            _ => Err(Error::new(
                StatusCode::BadTcpMessageTypeInvalid,
                "Unexpected message after HELLO",
            )),
        };
        if result.is_err() {
            self.partial = None;
        }
        result
    }

    /// Admit a complete body fragment before retaining or decoding any request payload.
    fn check_limits(&self, body_bytes: usize, chunks: usize) -> Result<(), Error> {
        if (self.max_message_size > 0 && body_bytes > self.max_message_size)
            || (self.max_chunk_count > 0 && chunks > self.max_chunk_count)
        {
            return Err(Error::new(
                StatusCode::BadTcpMessageTooLarge,
                "Incoming request exceeds its advertised message limits",
            ));
        }
        Ok(())
    }

    /// Authenticate Abort exactly like every other chunk before changing message state.
    fn receive_chunk(
        &mut self,
        chunk: MessageChunk,
        channel: &mut SecureChannel,
    ) -> Result<Option<Request>, Error> {
        let chunk = channel.verify_and_remove_security_server(chunk.data)?;
        let info = chunk.chunk_info(channel)?;
        let sequence = self.sequence_numbers.get_or_insert_with(|| {
            SequenceNumberHandle::new(channel.security_policy().legacy_sequence_numbers())
        });
        sequence.validate_and_increment(info.sequence_header.sequence_number)?;
        if channel.secure_channel_id() != 0
            && info.message_header.secure_channel_id != channel.secure_channel_id()
        {
            return Err(Error::new(
                StatusCode::BadSecureChannelIdInvalid,
                "Incoming chunk has a different secure channel",
            ));
        }
        if let Some(partial) = &self.partial {
            if partial.first.sequence_header.request_id != info.sequence_header.request_id
                || partial.first.message_header.message_type != info.message_header.message_type
            {
                return Err(Error::new(
                    StatusCode::BadSequenceNumberInvalid,
                    "Chunks of one request must remain sequential",
                ));
            }
        }
        if info.message_header.is_final == MessageIsFinalType::FinalError {
            self.partial = None;
            return Ok(None);
        }

        let prior_bytes = self
            .partial
            .as_ref()
            .map_or(0, |partial| partial.body_bytes);
        let prior_chunks = self
            .partial
            .as_ref()
            .map_or(0, |partial| partial.chunks.len());
        let body_bytes = prior_bytes.checked_add(info.body_length).ok_or_else(|| {
            Error::new(
                StatusCode::BadTcpMessageTooLarge,
                "Request body length overflow",
            )
        })?;
        let chunk_count = prior_chunks.checked_add(1).ok_or_else(|| {
            Error::new(
                StatusCode::BadTcpMessageTooLarge,
                "Request chunk count overflow",
            )
        })?;
        self.check_limits(body_bytes, chunk_count)?;

        let is_final = info.message_header.is_final == MessageIsFinalType::Final;
        if let Some(mut partial) = self.partial.take() {
            partial.chunks.push(chunk);
            partial.body_bytes = body_bytes;
            if is_final {
                Request::decode(&partial.chunks, partial.first, channel).map(Some)
            } else {
                self.partial = Some(partial);
                Ok(None)
            }
        } else if is_final {
            // The overwhelmingly common single-frame path needs no extra vector.
            Request::decode(std::slice::from_ref(&chunk), info, channel).map(Some)
        } else {
            let mut chunks = Vec::with_capacity(2);
            chunks.push(chunk);
            self.partial = Some(PartialMessage {
                first: info,
                chunks,
                body_bytes,
            });
            Ok(None)
        }
    }
}
