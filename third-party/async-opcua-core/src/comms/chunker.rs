// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Contains code for turning messages into chunks and chunks into messages.

use super::{
    message_chunk::MessageChunkHeader,
    security_header::{PreparedSecurityHeader, SequenceHeader},
};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use opcua_types::admission::{DecodeScope, Decoded};
use opcua_types::SimpleBinaryEncodable;
use std::{
    alloc::Layout,
    io::{Read, Write},
    ops::Deref,
};
use zeroize::Zeroize;

use crate::{
    comms::{
        message_chunk::{MessageChunk, MessageIsFinalType},
        secure_channel::SecureChannel,
        sequence_number::SequenceNumberHandle,
    },
    messages::OutboundMessage,
    Message,
};

use opcua_crypto::SecurityPolicy;
use opcua_types::{
    encoding::BinaryEncodable, node_id::NodeId, status_code::StatusCode, BinaryDecodable,
    EncodingResult, Error, ObjectId,
};
use tracing::{debug, error, trace};

use super::message_chunk::MessageChunkType;

/// Read implementation for a sequence of message chunks.
/// This lets us avoid allocating a buffer for the message.
///
/// All this type does is `Read` to the end of each chunk, then step into the next
/// chunk once the previous chunk is exhausted.
struct ReceiveStream<'a, 'channel, T> {
    buffer: &'a [u8],
    channel: &'channel SecureChannel,
    items: T,
    num_items: usize,
    pos: usize,
    index: usize,
}
impl<'a, 'channel, T: Iterator<Item = &'a MessageChunk>> ReceiveStream<'a, 'channel, T> {
    fn new(
        channel: &'channel SecureChannel,
        mut items: T,
        num_items: usize,
    ) -> Result<Self, Error> {
        let Some(chunk) = items.next() else {
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Stream contained no chunks",
            ));
        };

        let chunk_info = chunk.chunk_info(channel)?;
        let expected_is_final = if num_items == 1 {
            MessageIsFinalType::Final
        } else {
            MessageIsFinalType::Intermediate
        };
        if chunk_info.message_header.is_final != expected_is_final {
            return Err(Error::new(
                StatusCode::BadDecodingError,
                "Last chunk not marked as final",
            ));
        }

        let body_start = chunk_info.body_offset;
        let body_end = body_start + chunk_info.body_length;
        let body_data = &chunk.data[body_start..body_end];
        Ok(Self {
            buffer: body_data,
            channel,
            items,
            pos: 0,
            num_items,
            index: 0,
        })
    }
}

impl<'a, 'channel, T: Iterator<Item = &'a MessageChunk>> Read for ReceiveStream<'a, 'channel, T> {
    fn read(&mut self, mut buf: &mut [u8]) -> std::io::Result<usize> {
        if self.buffer.len() == self.pos {
            let Some(chunk) = self.items.next() else {
                return Ok(0);
            };
            self.index += 1;
            let chunk_info = chunk.chunk_info(self.channel)?;
            let expected_is_final = if self.index == self.num_items - 1 {
                MessageIsFinalType::Final
            } else {
                MessageIsFinalType::Intermediate
            };
            if chunk_info.message_header.is_final != expected_is_final {
                return Err(StatusCode::BadDecodingError.into());
            }

            let body_start = chunk_info.body_offset;
            let body_end = body_start + chunk_info.body_length;
            let body_data = &chunk.data[body_start..body_end];
            self.buffer = body_data;
            self.pos = 0;
        }
        let written = buf.write(&self.buffer[self.pos..])?;
        self.pos += written;
        Ok(written)
    }
}

/// An encoded message keeps every plaintext chunk and vector slot admitted.
/// Borrowed iteration cannot detach its original aggregate charge.
pub struct EncodedMessage {
    storage: ChunkStorage,
    used: usize,
    position: usize,
    header: PreparedSecurityHeader,
}

impl std::fmt::Debug for EncodedMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncodedMessage")
            .field("chunks", &self.used)
            .finish_non_exhaustive()
    }
}

impl Deref for EncodedMessage {
    type Target = [MessageChunk];
    fn deref(&self) -> &[MessageChunk] {
        &self.storage.chunks[..self.used]
    }
}

impl AsRef<[MessageChunk]> for EncodedMessage {
    fn as_ref(&self) -> &[MessageChunk] {
        self
    }
}

impl<'a> IntoIterator for &'a EncodedMessage {
    type Item = &'a MessageChunk;
    type IntoIter = std::slice::Iter<'a, MessageChunk>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl EncodedMessage {
    /// Borrow the security metadata retained by this encoded batch.
    pub fn security_header(&self) -> &PreparedSecurityHeader {
        &self.header
    }

    pub(crate) fn next(&self) -> Option<&MessageChunk> {
        self.get(self.position)
    }

    pub(crate) fn advance(&mut self) -> bool {
        self.position += 1;
        self.position == self.used
    }

    /// Preserve the current I/O frame but abandon its remaining message after a channel error.
    pub(crate) fn abort_after_current(&mut self) -> Result<(), StatusCode> {
        if self.position >= self.used {
            return Err(StatusCode::BadInternalError);
        }
        self.used = self.position + 1;
        Ok(())
    }

    /// Retire keys before returning zeroed, still-admitted backing to the transport.
    pub(crate) fn into_storage(self) -> ChunkStorage {
        let Self {
            mut storage,
            header,
            ..
        } = self;
        drop(header);
        storage.clear_plaintext();
        storage
    }
}

/// Checked transport limits and message identity captured for one encoding attempt.
pub(crate) struct EncodingRequest {
    pub(crate) sequence_number: SequenceNumberHandle,
    pub(crate) request_id: u32,
    pub(crate) max_message_size: usize,
    pub(crate) max_chunk_size: usize,
    pub(crate) max_chunk_count: usize,
}

/// Reusable plaintext backing contains no token, key or channel security header.
/// Field order destroys allocations before returning their original-domain credit.
pub(crate) struct ChunkStorage {
    chunks: Vec<MessageChunk>,
    lease: ByteLease,
}

impl ChunkStorage {
    /// Capture the original domain without allocating any backing.
    pub(crate) fn new(budget: &ByteBudget) -> Self {
        Self {
            chunks: Vec::new(),
            lease: ByteLease::new(budget.clone()),
        }
    }

    /// Retained idle capacity remains admitted until actual backing destruction.
    pub(crate) fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }

    fn clear_plaintext(&mut self) {
        for chunk in &mut self.chunks {
            // Empty private backing already retired its plaintext, or has never held any.
            if !chunk.data.is_empty() {
                chunk.data.zeroize();
            }
        }
    }

    fn reserve_slots(&mut self, count: usize) -> EncodingResult<()> {
        if count > self.chunks.capacity() {
            let old_slots = Layout::array::<MessageChunk>(self.chunks.capacity())
                .map_err(|_| StatusCode::BadEncodingLimitsExceeded)?
                .size();
            let next_slots = Layout::array::<MessageChunk>(count)
                .map_err(|_| StatusCode::BadEncodingLimitsExceeded)?
                .size();
            let old = self.lease.bytes();
            // Reserve the entire replacement while the old vector is still live.
            if !self.lease.grow(next_slots) {
                return Err(StatusCode::BadEncodingLimitsExceeded.into());
            }
            if self
                .chunks
                .try_reserve_exact(count - self.chunks.len())
                .is_err()
            {
                let _ = self.lease.shrink_to(old);
                return Err(StatusCode::BadOutOfMemory.into());
            }
            let actual = Layout::array::<MessageChunk>(self.chunks.capacity())
                .map_err(|_| StatusCode::BadEncodingLimitsExceeded)?
                .size();
            let retained = old
                .checked_sub(old_slots)
                .and_then(|bytes| bytes.checked_add(actual))
                .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
            if actual > next_slots || !self.lease.shrink_to(retained) {
                return Err(StatusCode::BadInternalError.into());
            }
        }
        if count > self.chunks.len() {
            self.chunks
                .resize_with(count, || MessageChunk { data: Vec::new() });
        }
        Ok(())
    }

    fn reserve_chunk(&mut self, index: usize, size: usize) -> EncodingResult<()> {
        let chunk = self
            .chunks
            .get_mut(index)
            .ok_or(StatusCode::BadInternalError)?;
        if size > chunk.data.capacity() {
            let old_capacity = chunk.data.capacity();
            let old = self.lease.bytes();
            if !self.lease.grow(size) {
                return Err(StatusCode::BadEncodingLimitsExceeded.into());
            }
            // Recycling zeroes initialized and spare capacity before any reallocation.
            if chunk
                .data
                .try_reserve_exact(size - chunk.data.len())
                .is_err()
            {
                let _ = self.lease.shrink_to(old);
                return Err(StatusCode::BadOutOfMemory.into());
            }
            let actual = chunk.data.capacity();
            let retained = old
                .checked_sub(old_capacity)
                .and_then(|bytes| bytes.checked_add(actual))
                .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
            if actual > size || !self.lease.shrink_to(retained) {
                return Err(StatusCode::BadInternalError.into());
            }
        }
        chunk.data.resize(size, 0);
        Ok(())
    }

    /// Encode under this storage owner's original budget and a fresh security header.
    pub(crate) fn encode(
        self,
        request: EncodingRequest,
        secure_channel: &SecureChannel,
        supported_message: &impl OutboundMessage,
    ) -> EncodingResult<EncodedMessage> {
        let EncodingRequest {
            sequence_number,
            request_id,
            max_message_size,
            max_chunk_size,
            max_chunk_count,
        } = request;
        let ctx_r = secure_channel.context();
        if !self.lease.is_admitted_by(ctx_r.allocation_budget()) {
            return Err(StatusCode::BadInvalidState.into());
        }
        secure_channel
            .validate_security()
            .map_err(|status| Error::new(status, "outbound security settings are inconsistent"))?;
        if secure_channel.security_policy() == SecurityPolicy::Unknown {
            return Err(Error::new(
                StatusCode::BadSecurityPolicyRejected,
                "security policy is unknown",
            ));
        }
        let ctx_id = Some(request_id);
        let handle = supported_message.request_handle();
        let ctx_handle = if handle > 0 { Some(handle) } else { None };
        supported_message.validate_for(&ctx_r)?;
        let ctx = ctx_r.context();
        let node_id = supported_message.type_id();
        let message_size = supported_message
            .byte_len(&ctx)
            .checked_add(node_id.byte_len(&ctx))
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "message body length overflow",
                )
            })?;
        if max_message_size > 0 && message_size > max_message_size {
            error!(
                "Max message size is {} and message {} exceeds that",
                max_message_size, message_size
            );
            return Err(Error::new(
                if secure_channel.is_client_role() { StatusCode::BadRequestTooLarge } else { StatusCode::BadResponseTooLarge },
                format!("Max message size is {max_message_size} and message {message_size} exceeds that")
            ).with_context(ctx_id, ctx_handle));
        }
        let mut stream = ChunkingStream::new(
            self,
            supported_message.message_type(),
            secure_channel,
            EncodingParameters {
                max_chunk_size,
                max_chunk_count,
                message_size,
            },
            request_id,
            sequence_number,
        )
        .map_err(|error| error.with_context(ctx_id, ctx_handle))?;
        node_id.encode(&mut stream, &ctx)?;
        supported_message
            .encode(&mut stream, &ctx)
            .map_err(|error| error.with_context(ctx_id, ctx_handle))?;
        stream
            .finish()
            .map_err(|error| error.with_context(ctx_id, ctx_handle))
    }
}

impl Drop for ChunkStorage {
    fn drop(&mut self) {
        self.clear_plaintext();
    }
}

/// Complete size plan checked before the body encoder can write any plaintext.
struct EncodingParameters {
    max_chunk_size: usize,
    max_chunk_count: usize,
    message_size: usize,
}

/// Writes directly to admitted retained chunks without a temporary plaintext copy.
struct ChunkingStream {
    storage: ChunkStorage,
    header: PreparedSecurityHeader,
    used: usize,
    index: usize,
    body_offset: usize,
    position: usize,
    written: usize,
    message_size: usize,
}

impl ChunkingStream {
    fn new(
        mut storage: ChunkStorage,
        message_type: MessageChunkType,
        secure_channel: &SecureChannel,
        parameters: EncodingParameters,
        request_id: u32,
        mut sequence_number: SequenceNumberHandle,
    ) -> EncodingResult<Self> {
        let EncodingParameters {
            max_chunk_size,
            max_chunk_count,
            message_size,
        } = parameters;
        let header = secure_channel.make_security_header(message_type, storage.lease.budget())?;
        let max_body = if max_chunk_size == 0 {
            message_size
        } else {
            MessageChunk::body_size_with_header(
                message_type,
                secure_channel,
                &header,
                max_chunk_size,
            )?
        };
        if max_body == 0 {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "zero chunk body capacity",
            ));
        }
        let count = message_size.div_ceil(max_body).max(1);
        if (max_chunk_count > 0 && count > max_chunk_count)
            || (message_type != MessageChunkType::Message && count > 1)
        {
            return Err(Error::new(
                if secure_channel.is_client_role() {
                    StatusCode::BadRequestTooLarge
                } else {
                    StatusCode::BadResponseTooLarge
                },
                "message exceeds peer chunk-count or channel-control limit",
            ));
        }
        // SendBuffer advances its original sequence owner only after the whole batch succeeds.
        let _ = u32::try_from(count).map_err(|_| StatusCode::BadEncodingLimitsExceeded)?;
        let body_offset = super::message_chunk::MESSAGE_CHUNK_HEADER_SIZE
            .checked_add(SimpleBinaryEncodable::byte_len(&*header))
            .and_then(|bytes| bytes.checked_add(8))
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        storage.clear_plaintext();
        storage.reserve_slots(count)?;
        let mut remaining = message_size;
        for index in 0..count {
            let body_size = remaining.min(max_body);
            let size = body_offset
                .checked_add(body_size)
                .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
            let message_size =
                u32::try_from(size).map_err(|_| StatusCode::BadEncodingLimitsExceeded)?;
            storage.reserve_chunk(index, size)?;
            let mut output = std::io::Cursor::new(storage.chunks[index].data.as_mut_slice());
            SimpleBinaryEncodable::encode(
                &MessageChunkHeader {
                    message_type,
                    is_final: if index + 1 == count {
                        MessageIsFinalType::Final
                    } else {
                        MessageIsFinalType::Intermediate
                    },
                    message_size,
                    secure_channel_id: secure_channel.secure_channel_id(),
                },
                &mut output,
            )?;
            SimpleBinaryEncodable::encode(&*header, &mut output)?;
            SimpleBinaryEncodable::encode(
                &SequenceHeader {
                    sequence_number: sequence_number.current(),
                    request_id,
                },
                &mut output,
            )?;
            if output.position() as usize != body_offset {
                return Err(StatusCode::BadInternalError.into());
            }
            sequence_number.increment(1);
            remaining -= body_size;
        }
        Ok(Self {
            storage,
            header,
            used: count,
            index: 0,
            body_offset,
            position: body_offset,
            written: 0,
            message_size,
        })
    }

    fn finish(self) -> EncodingResult<EncodedMessage> {
        if self.written != self.message_size || self.index != self.used {
            return Err(Error::encoding(
                "message did not encode to its checked plan",
            ));
        }
        Ok(EncodedMessage {
            storage: self.storage,
            used: self.used,
            position: 0,
            header: self.header,
        })
    }
}

impl Write for ChunkingStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.index == self.used {
            return Ok(0);
        }
        let chunk = &mut self.storage.chunks[self.index];
        let count = buf.len().min(chunk.data.len() - self.position);
        chunk.data[self.position..self.position + count].copy_from_slice(&buf[..count]);
        self.position += count;
        self.written += count;
        if self.position == chunk.data.len() {
            self.index += 1;
            self.position = self.body_offset;
        }
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.written == self.message_size {
            Ok(())
        } else {
            Err(Error::encoding("message encoded fewer bytes than its checked plan").into())
        }
    }
}

/// The Chunker is responsible for turning messages to chunks and chunks into messages.
pub struct Chunker;

impl Chunker {
    /// Ensure all of the supplied chunks have a valid secure channel id, and the correct
    /// request ID.
    ///
    /// The function returns
    /// `BadSequenceNumberInvalid` or `BadSecureChannelIdInvalid` for failure.
    pub fn validate_chunks<'a>(
        secure_channel: &SecureChannel,
        chunks: impl Clone + ExactSizeIterator<Item = &'a MessageChunk>,
    ) -> Result<(), Error> {
        let first_sequence_number = {
            let chunk_info = chunks
                .clone()
                .next()
                .ok_or_else(|| Error::decoding("empty incoming chunk sequence"))?
                .chunk_info(secure_channel)?;
            chunk_info.sequence_header.sequence_number
        };
        trace!(
            "Received chunk with sequence number {}",
            first_sequence_number
        );

        let secure_channel_id = secure_channel.secure_channel_id();

        // Validate that all chunks have incrementing sequence numbers and valid chunk types
        let mut expected_request_id: u32 = 0;
        for (i, chunk) in chunks.clone().enumerate() {
            let chunk_info = chunk.chunk_info(secure_channel)?;

            // Check the channel id of each chunk
            if secure_channel_id != 0
                && chunk_info.message_header.secure_channel_id != secure_channel_id
            {
                return Err(Error::new(
                    StatusCode::BadSecureChannelIdInvalid,
                    format!(
                        "Secure channel id {} does not match expected id {}",
                        chunk_info.message_header.secure_channel_id, secure_channel_id
                    ),
                ));
            }
            let sequence_number = chunk_info.sequence_header.sequence_number;

            // Check the request id against the first chunk's request id
            if i == 0 {
                expected_request_id = chunk_info.sequence_header.request_id;
            } else if chunk_info.sequence_header.request_id != expected_request_id {
                return Err(Error::new(StatusCode::BadSequenceNumberInvalid, format!(
                    "Chunk sequence number of {} has a request id {} which is not the expected value of {}, idx {}",
                    sequence_number, chunk_info.sequence_header.request_id, expected_request_id, i
                )));
            }
        }
        Ok(())
    }

    /// Encodes a message using the supplied sequence number and secure channel info and emits the corresponding chunks
    ///
    /// `max_chunk_size` limits the complete encrypted wire frame, including all headers.
    /// `max_message_size` limits the unencrypted message body, including its type identifier.
    /// `max_chunk_count` limits the number of chunks. Zero disables each corresponding limit.
    ///
    pub fn encode(
        sequence_number: SequenceNumberHandle,
        request_id: u32,
        max_message_size: usize,
        max_chunk_size: usize,
        max_chunk_count: usize,
        secure_channel: &SecureChannel,
        supported_message: &impl OutboundMessage,
    ) -> std::result::Result<EncodedMessage, Error> {
        // The one-shot factory owns a fresh original-domain storage admission.
        let context = secure_channel.context();
        ChunkStorage::new(context.allocation_budget()).encode(
            EncodingRequest {
                sequence_number,
                request_id,
                max_message_size,
                max_chunk_size,
                max_chunk_count,
            },
            secure_channel,
            supported_message,
        )
    }

    /// Decodes a series of chunks to create a message. The message must be of a `SupportedMessage`
    /// type otherwise an error will occur.
    pub fn decode<'a, T: Message>(
        chunks: impl Clone + ExactSizeIterator<Item = &'a MessageChunk>,
        secure_channel: &SecureChannel,
        expected_node_id: Option<NodeId>,
    ) -> std::result::Result<Decoded<T>, Error> {
        // Calculate the size of data held in all chunks
        for (i, chunk) in chunks.clone().enumerate() {
            let chunk_info = chunk.chunk_info(secure_channel)?;
            // The last most chunk is expected to be final, the rest intermediate
            let expected_is_final = if i == chunks.len() - 1 {
                MessageIsFinalType::Final
            } else {
                MessageIsFinalType::Intermediate
            };
            if chunk_info.message_header.is_final != expected_is_final {
                return Err(Error::decoding(
                    "Last message in sequence is not marked as final",
                ));
            }
        }

        let mut stream = ReceiveStream::new(secure_channel, chunks.clone(), chunks.len())?;

        // The extension object prefix is just the node id. A point the spec rather unhelpfully doesn't
        // elaborate on. Probably because people enjoy debugging why the stream pos is out by 1 byte
        // for hours.

        let ctx_r = secure_channel.context();
        let scope = DecodeScope::new(ctx_r.allocation_budget());
        let base = ctx_r.context();
        let ctx = base.with_decode_scope(&scope);

        // Read node id from stream
        let node_id = NodeId::decode(&mut stream, &ctx)?;
        let object_id = Self::object_id_from_node_id(node_id, expected_node_id)?;

        // Now decode the payload using the node id.
        match T::decode_by_object_id(&mut stream, object_id, &ctx) {
            Ok(decoded_message) => {
                // debug!("Returning decoded msg {:?}", decoded_message);
                Ok(scope.finish(decoded_message))
            }
            Err(err) => {
                debug!("Cannot decode message {:?}, err = {:?}", object_id, err);
                Err(err)
            }
        }
    }

    fn object_id_from_node_id(
        node_id: NodeId,
        expected_node_id: Option<NodeId>,
    ) -> Result<ObjectId, Error> {
        if let Some(id) = expected_node_id {
            if node_id != id {
                return Err(Error::decoding(format!(
                    "The message ID {node_id} is not the expected value {id}"
                )));
            }
        }
        node_id
            .as_object_id()
            .map_err(|_| Error::decoding(format!("The message id {node_id} is not an object id")))
    }
}

#[cfg(test)]
mod storage_tests {
    use super::*;

    /// Replacement admission includes both the old and complete new vector allocation.
    #[test]
    fn native_transmit_slot_growth_admits_old_plus_new_peak() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut storage = ChunkStorage::new(&budget);
        storage.reserve_slots(1)?;
        let before = storage.lease.bytes();
        let original = storage.chunks.as_ptr();
        let replacement = Layout::array::<MessageChunk>(2)
            .map_err(|_| StatusCode::BadInternalError)?
            .size();
        let pressure = budget
            .reserve(budget.limit() - budget.used_bytes() - (replacement - 1))
            .ok_or(StatusCode::BadInternalError)?;
        assert_eq!(
            storage
                .reserve_slots(2)
                .expect_err("old-plus-new slot peak must be admitted")
                .status(),
            StatusCode::BadEncodingLimitsExceeded
        );
        assert_eq!(storage.chunks.as_ptr(), original);
        assert_eq!(storage.lease.bytes(), before);
        drop(pressure);
        storage.reserve_slots(2)?;
        assert_eq!(
            storage.lease.bytes(),
            Layout::array::<MessageChunk>(storage.chunks.capacity())
                .map_err(|_| StatusCode::BadInternalError)?
                .size()
        );
        drop(storage);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// A delta-only quota cannot grow actual chunk data; idle bytes are zero before reuse.
    #[test]
    fn native_transmit_data_growth_and_zeroized_idle_capacity_keep_original_charge(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut storage = ChunkStorage::new(&budget);
        storage.reserve_slots(1)?;
        storage.reserve_chunk(0, 128)?;
        storage.chunks[0].data.fill(0x5a);
        let pointer = storage.chunks[0].data.as_ptr();
        storage.clear_plaintext();
        assert!(storage.chunks[0].data.is_empty());
        let before = storage.lease.bytes();
        let pressure = budget
            .reserve(budget.limit() - budget.used_bytes() - 255)
            .ok_or(StatusCode::BadInternalError)?;
        assert_eq!(
            storage
                .reserve_chunk(0, 256)
                .expect_err("full replacement peak, not its delta")
                .status(),
            StatusCode::BadEncodingLimitsExceeded
        );
        assert_eq!(storage.chunks[0].data.as_ptr(), pointer);
        assert_eq!(storage.lease.bytes(), before);
        storage.reserve_chunk(0, 128)?;
        assert!(storage.chunks[0].data.iter().all(|byte| *byte == 0));
        assert_eq!(storage.chunks[0].data.as_ptr(), pointer);
        assert_eq!(storage.lease.bytes(), before);
        drop(pressure);
        storage.clear_plaintext();
        storage.reserve_chunk(0, 256)?;
        drop(storage);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
