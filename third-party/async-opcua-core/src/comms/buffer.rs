//! Admitted native messages and a lazily allocated, cancellation-safe send buffer.

use super::{sequence_number::SequenceNumberHandle, tcp_types::ErrorMessage};
use crate::{
    comms::{
        chunker::{ChunkStorage, EncodedMessage, EncodingRequest},
        secure_channel::{SecureChannel, SecurityWork},
    },
    messages::OutboundMessage,
};
use ng_gateway_runtime::admission::ByteLease;
use opcua_crypto::SecurityPolicy;
use opcua_types::{Error, MessageSecurityMode, SimpleBinaryEncodable, StatusCode};
use std::{alloc::Layout, collections::VecDeque, io::Cursor};
use zeroize::Zeroize;

/// The real channel source used to linearize each nonblocking writer poll.
pub enum SendAuthority<'a> {
    /// An immutable owned channel borrow forbids concurrent mutation for the entire operation.
    Borrowed(&'a SecureChannel),
    /// A shared channel is locked only for one synchronous poll, never across await.
    Shared(&'a crate::sync::RwLock<SecureChannel>),
}
impl<'a> From<&'a SecureChannel> for SendAuthority<'a> {
    fn from(channel: &'a SecureChannel) -> Self {
        Self::Borrowed(channel)
    }
}
impl<'a> From<&'a crate::sync::RwLock<SecureChannel>> for SendAuthority<'a> {
    fn from(channel: &'a crate::sync::RwLock<SecureChannel>) -> Self {
        Self::Shared(channel)
    }
}
impl SendAuthority<'_> {
    fn with_channel<T>(&self, apply: impl FnOnce(&SecureChannel) -> T) -> T {
        match self {
            Self::Borrowed(channel) => apply(channel),
            Self::Shared(channel) => {
                let guard = channel.read();
                apply(&guard)
            }
        }
    }
}

/// A send failure preserves an original authority status or actual owned I/O cause without a new box.
#[derive(Debug)]
pub enum SendError {
    /// The original channel/token/budget authority was revoked or expired before this writer poll.
    Authority(StatusCode),
    /// The actual nonblocking writer returned this concrete original error.
    Io(std::io::Error),
}
impl SendError {
    /// The protocol status used to terminate the real association and complete its pending requests.
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Authority(status) => *status,
            Self::Io(_) => StatusCode::BadCommunicationError,
        }
    }
}
impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Authority(status) => std::fmt::Display::fmt(status, f),
            Self::Io(error) => std::fmt::Display::fmt(error, f),
        }
    }
}
impl std::error::Error for SendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Authority(_) => None,
            Self::Io(error) => Some(error),
        }
    }
}

/// Only fixed metadata survives security staging; no key or variable header backing is cloned.
#[derive(Clone, Copy)]
struct FrameBinding {
    incarnation: ChannelIncarnation,
    policy: SecurityPolicy,
    mode: MessageSecurityMode,
    channel_id: u32,
    expires_at: Option<std::time::Instant>,
    token_generation: Option<u64>,
}
impl FrameBinding {
    fn from_header(header: &crate::comms::security_header::PreparedSecurityHeader) -> Self {
        Self {
            incarnation: header.incarnation,
            policy: header.policy,
            mode: header.mode,
            channel_id: header.channel_id,
            expires_at: header.expires_at,
            token_generation: header.token_generation,
        }
    }
}

#[derive(Copy, Clone, Debug)]
enum SendBufferState {
    Reading(usize),
    /// Borrowed chunk storage remains in the actual front queued owner through I/O.
    ReadingPlaintext(usize),
    Writing,
}

enum PendingPayload {
    Message(EncodedMessage),
    Error {
        message: ErrorMessage,
        _lease: ByteLease,
    },
}

use super::secure_channel::incarnation::ChannelIncarnation;

/// Native plaintext messages, cipher storage and queue slots keep their original quota.
pub struct SendBuffer {
    incarnation: Option<ChannelIncarnation>,
    /// Original fixed authority for the currently exposed actual frame.
    frame_binding: Option<FrameBinding>,
    /// The single writer never emits an older token after any newer-token bytes.
    sent_token_generation: u64,
    buffer: Cursor<Vec<u8>>,
    chunks: VecDeque<PendingPayload>,
    /// One zeroed plaintext storage owner can be reused without retaining old keys.
    idle_storage: Option<ChunkStorage>,
    /// Security scratch stays in the same original transport domain while idle.
    security_work: Option<SecurityWork>,
    sequence_numbers: SequenceNumberHandle,
    /// Maximum complete plaintext message body; zero is unlimited.
    pub max_message_size: usize,
    /// Maximum ordinary chunks in one message; zero is unlimited.
    pub max_chunk_count: usize,
    /// Maximum complete wire chunk; zero is unlimited for offline callers.
    pub send_buffer_size: usize,
    state: SendBufferState,
    buffer_lease: Option<ByteLease>,
    queue_lease: Option<ByteLease>,
}

impl std::fmt::Debug for SendBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SendBuffer")
            .field("pending", &self.chunks.len())
            .finish_non_exhaustive()
    }
}

impl SendBuffer {
    /// Construct inline state; native buffer allocations are admitted only when needed.
    pub fn new(
        buffer_size: usize,
        max_message_size: usize,
        max_chunk_count: usize,
        legacy: bool,
    ) -> Self {
        Self {
            incarnation: None,
            frame_binding: None,
            sent_token_generation: 0,
            buffer: Cursor::new(Vec::new()),
            chunks: VecDeque::new(),
            idle_storage: None,
            security_work: None,
            sequence_numbers: SequenceNumberHandle::new(legacy),
            max_message_size,
            max_chunk_count,
            send_buffer_size: buffer_size,
            state: SendBufferState::Writing,
            buffer_lease: None,
            queue_lease: None,
        }
    }

    fn bind(&mut self, channel: &SecureChannel) -> Result<(), StatusCode> {
        let incarnation = channel.incarnation()?;
        if self
            .incarnation
            .is_some_and(|original| original != incarnation)
        {
            return Err(StatusCode::BadInvalidState);
        }
        let context = channel.context();
        let budget = context.allocation_budget();
        if self
            .buffer_lease
            .as_ref()
            .is_some_and(|lease| !lease.is_admitted_by(budget))
            || self
                .queue_lease
                .as_ref()
                .is_some_and(|lease| !lease.is_admitted_by(budget))
        {
            return Err(StatusCode::BadInvalidState);
        }
        self.incarnation = Some(incarnation);
        if self.security_work.is_none() {
            self.security_work = Some(SecurityWork::new(budget));
        }
        if self.buffer_lease.is_none() {
            self.buffer_lease = Some(ByteLease::new(budget.clone()));
        }
        if self.queue_lease.is_none() {
            self.queue_lease = Some(ByteLease::new(budget.clone()));
        }
        Ok(())
    }

    fn reserve_queue(&mut self, channel: &SecureChannel) -> Result<(), StatusCode> {
        self.bind(channel)?;
        let required = self
            .chunks
            .len()
            .checked_add(1)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        if required <= self.chunks.capacity() {
            return Ok(());
        }
        let capacity = self
            .chunks
            .capacity()
            .max(2)
            .checked_mul(2)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let next_bytes = Layout::array::<PendingPayload>(capacity)
            .map_err(|_| StatusCode::BadEncodingLimitsExceeded)?
            .size();
        let lease = self
            .queue_lease
            .as_mut()
            .ok_or(StatusCode::BadInternalError)?;
        let old = lease.bytes();
        if !lease.grow(next_bytes) {
            return Err(StatusCode::BadEncodingLimitsExceeded);
        }
        if self
            .chunks
            .try_reserve_exact(capacity - self.chunks.len())
            .is_err()
        {
            let _ = lease.shrink_to(old);
            return Err(StatusCode::BadOutOfMemory);
        }
        let actual = Layout::array::<PendingPayload>(self.chunks.capacity())
            .map_err(|_| StatusCode::BadEncodingLimitsExceeded)?
            .size();
        if actual > next_bytes || !lease.shrink_to(actual) {
            return Err(StatusCode::BadInternalError);
        }
        Ok(())
    }

    fn reserve_buffer(&mut self, needed: usize, channel: &SecureChannel) -> Result<(), StatusCode> {
        self.bind(channel)?;
        if self.send_buffer_size > 0 && needed > self.send_buffer_size {
            return Err(StatusCode::BadEncodingLimitsExceeded);
        }
        if needed <= self.buffer.get_ref().capacity() {
            self.buffer.get_mut().resize(needed, 0);
            return Ok(());
        }
        let lease = self
            .buffer_lease
            .as_mut()
            .ok_or(StatusCode::BadInternalError)?;
        let old = lease.bytes();
        if !lease.grow(needed) {
            return Err(StatusCode::BadEncodingLimitsExceeded);
        }
        let additional = needed - self.buffer.get_ref().len();
        if self.buffer.get_mut().try_reserve_exact(additional).is_err() {
            let _ = lease.shrink_to(old);
            return Err(StatusCode::BadOutOfMemory);
        }
        let actual = self.buffer.get_ref().capacity();
        if actual > needed || !lease.shrink_to(actual) {
            return Err(StatusCode::BadInternalError);
        }
        self.buffer.get_mut().resize(needed, 0);
        Ok(())
    }

    /// Encode one next plaintext chunk; its message owner remains live throughout security.
    pub fn encode_next_chunk(&mut self, channel: &SecureChannel) -> Result<(), StatusCode> {
        self.bind(channel)?;
        if self.can_read() {
            return Err(StatusCode::BadInvalidState);
        }
        let Some(next) = self.chunks.front() else {
            return Ok(());
        };
        let frame_binding = match next {
            PendingPayload::Message(message) => {
                Some(FrameBinding::from_header(message.security_header()))
            }
            PendingPayload::Error { .. } => None,
        };
        let needed = match next {
            PendingPayload::Message(message) => channel.encoded_chunk_size(
                message.next().ok_or(StatusCode::BadInternalError)?,
                message.security_header(),
            )?,
            PendingPayload::Error { message, .. } => message.byte_len(),
        };
        // Retain the negotiated bound even when direct I/O needs no cipher allocation.
        if self.send_buffer_size > 0 && needed > self.send_buffer_size {
            return Err(StatusCode::BadEncodingLimitsExceeded);
        }
        if matches!(next, PendingPayload::Message(_))
            && channel.security_policy() == SecurityPolicy::None
            && channel.security_mode() == MessageSecurityMode::None
        {
            // encoded_chunk_size already checked the original policy/header/incarnation.
            self.buffer.set_position(0);
            self.frame_binding = frame_binding;
            self.state = SendBufferState::ReadingPlaintext(needed);
            return Ok(());
        }
        self.reserve_buffer(needed, channel)?;
        let (size, finished) = match self
            .chunks
            .front_mut()
            .ok_or(StatusCode::BadInternalError)?
        {
            PendingPayload::Message(message) => {
                let size = channel.apply_security(
                    message.next().ok_or(StatusCode::BadInternalError)?,
                    message.security_header(),
                    self.security_work
                        .as_mut()
                        .ok_or(StatusCode::BadInternalError)?,
                    self.buffer.get_mut(),
                )?;
                (size, message.advance())
            }
            PendingPayload::Error { message, .. } => {
                let mut output = Cursor::new(self.buffer.get_mut().as_mut_slice());
                message.encode(&mut output)?;
                (output.position() as usize, true)
            }
        };
        if finished {
            self.retire_front_message();
        }
        self.buffer.set_position(0);
        self.frame_binding = frame_binding;
        self.state = SendBufferState::Reading(size);
        Ok(())
    }

    /// Retire the complete message/header and recycle only its actual admitted backing.
    fn retire_front_message(&mut self) {
        if let Some(PendingPayload::Message(message)) = self.chunks.pop_front() {
            let storage = message.into_storage();
            if self
                .idle_storage
                .as_ref()
                .is_none_or(|idle| idle.retained_bytes() < storage.retained_bytes())
            {
                self.idle_storage = Some(storage);
            }
        }
    }

    /// Update sequence-number rollover policy after channel negotiation.
    pub fn set_sequence_number_legacy(&mut self, legacy: bool) {
        self.sequence_numbers.set_is_legacy(legacy);
    }

    /// Drop abandoned messages before admitting a bounded protocol error payload.
    pub fn write_error(
        &mut self,
        message: ErrorMessage,
        channel: &SecureChannel,
    ) -> Result<(), StatusCode> {
        self.bind(channel)?;
        if matches!(self.state, SendBufferState::ReadingPlaintext(_)) {
            let Some(PendingPayload::Message(message)) = self.chunks.front_mut() else {
                return Err(StatusCode::BadInternalError);
            };
            // Preserve the exact current partial frame, then emit the channel error.
            message.abort_after_current()?;
            self.chunks.truncate(1);
        } else {
            self.chunks.clear();
        }
        self.reserve_queue(channel)?;
        let bytes = message.reason.value().as_ref().map_or(0, String::capacity);
        let lease = channel
            .context()
            .allocation_budget()
            .reserve(bytes)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        self.chunks.push_back(PendingPayload::Error {
            message,
            _lease: lease,
        });
        Ok(())
    }

    /// Plan/admit every chunk before retaining the message in the actual send queue.
    pub fn write(
        &mut self,
        request_id: u32,
        message: impl OutboundMessage,
        channel: &SecureChannel,
    ) -> Result<u32, Error> {
        self.reserve_queue(channel)
            .map_err(|status| Error::new(status, "send queue allocation refused"))?;
        let context = channel.context();
        let storage = self
            .idle_storage
            .take()
            .unwrap_or_else(|| ChunkStorage::new(context.allocation_budget()));
        let chunks = storage
            .encode(
                EncodingRequest {
                    sequence_number: self.sequence_numbers.clone(),
                    request_id,
                    max_message_size: self.max_message_size,
                    max_chunk_size: self.send_buffer_size,
                    max_chunk_count: self.max_chunk_count,
                },
                channel,
                &message,
            )
            .map_err(|error| {
                error.with_context(Some(request_id), Some(message.request_handle()))
            })?;
        let count = u32::try_from(chunks.len()).map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "chunk count overflow",
            )
        })?;
        self.sequence_numbers.increment(count);
        self.chunks.push_back(PendingPayload::Message(chunks));
        Ok(request_id)
    }

    /// Preserve the original frame authority before each real poll and while the writer is pending.
    pub async fn read_into_async<'a>(
        &mut self,
        write: &mut (impl tokio::io::AsyncWrite + Unpin),
        authority: impl Into<SendAuthority<'a>>,
    ) -> Result<(), SendError> {
        let end = match self.state {
            SendBufferState::Reading(end) | SendBufferState::ReadingPlaintext(end) => end,
            SendBufferState::Writing => return Ok(()),
        };
        let authority = authority.into();
        let position = self.buffer.position() as usize;
        let data = if matches!(self.state, SendBufferState::ReadingPlaintext(_)) {
            let Some(PendingPayload::Message(message)) = self.chunks.front() else {
                return Err(SendError::Authority(StatusCode::BadInternalError));
            };
            &message
                .next()
                .ok_or(SendError::Authority(StatusCode::BadInternalError))?
                .data
        } else {
            self.buffer.get_ref()
        };
        let pending = data
            .get(position..end)
            .ok_or(SendError::Authority(StatusCode::BadInternalError))?;
        let expiry = self.frame_binding.and_then(|binding| binding.expires_at);
        let expiration = async {
            match expiry {
                Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                None => std::future::pending().await,
            }
        };
        let written = tokio::select! {
            biased;
            _ = expiration => return Err(SendError::Authority(StatusCode::BadSecureChannelTokenUnknown)),
            result = std::future::poll_fn(|context| {
                authority.with_channel(|channel| {
                    if let Err(status) = self.validate_io_authority(channel) {
                        return std::task::Poll::Ready(Err(SendError::Authority(status)));
                    }
                    // The shared read guard, if present, drops on returning Pending or Ready.
                    std::pin::Pin::new(&mut *write).poll_write(context, pending).map_err(SendError::Io)
                })
            }) => result?,
        };
        if written == 0 && position < end {
            return Err(SendError::Io(std::io::ErrorKind::WriteZero.into()));
        }
        if let Some(generation) = self
            .frame_binding
            .and_then(|binding| binding.token_generation)
        {
            self.sent_token_generation = self.sent_token_generation.max(generation);
        }
        self.buffer.set_position((position + written) as u64);
        if self.buffer.position() as usize == end {
            if matches!(self.state, SendBufferState::ReadingPlaintext(_)) {
                let Some(PendingPayload::Message(message)) = self.chunks.front_mut() else {
                    return Err(SendError::Authority(StatusCode::BadInternalError));
                };
                if message.advance() {
                    self.retire_front_message();
                }
            } else {
                self.buffer.get_mut().zeroize();
            }
            self.state = SendBufferState::Writing;
            self.buffer.set_position(0);
            self.frame_binding = None;
        }
        Ok(())
    }

    /// Check actual domain and association under the same short borrow/lock as the writer poll.
    fn validate_io_authority(&self, channel: &SecureChannel) -> Result<(), StatusCode> {
        if self.incarnation != Some(channel.incarnation()?) {
            return Err(StatusCode::BadInvalidState);
        }
        let context = channel.context();
        if self
            .buffer_lease
            .as_ref()
            .is_none_or(|lease| !lease.is_admitted_by(context.allocation_budget()))
            || self
                .queue_lease
                .as_ref()
                .is_none_or(|lease| !lease.is_admitted_by(context.allocation_budget()))
        {
            return Err(StatusCode::BadInvalidState);
        }
        if let Some(binding) = self.frame_binding {
            channel.validate_security()?;
            if binding.incarnation != channel.incarnation()?
                || binding.policy != channel.security_policy()
                || binding.mode != channel.security_mode()
                || binding.channel_id != channel.secure_channel_id()
            {
                return Err(StatusCode::BadInvalidState);
            }
            if let Some(generation) = binding.token_generation {
                if generation < self.sent_token_generation {
                    return Err(StatusCode::BadSecureChannelTokenUnknown);
                }
                channel.validate_send_token(generation)?;
            }
            if binding
                .expires_at
                .is_some_and(|deadline| std::time::Instant::now() >= deadline)
            {
                return Err(StatusCode::BadSecureChannelTokenUnknown);
            }
        }
        Ok(())
    }

    /// A pending plaintext message can encode only after the current ciphertext was drained.
    pub fn should_encode_chunks(&self) -> bool {
        !self.chunks.is_empty() && !self.can_read()
    }
    /// Whether ciphertext remains in the actual IO owner.
    pub fn can_read(&self) -> bool {
        matches!(
            self.state,
            SendBufferState::Reading(_) | SendBufferState::ReadingPlaintext(_)
        )
    }

    /// Negotiation tightens limits before allocation; retained capacity stays charged to its owner.
    pub fn revise(
        &mut self,
        send_buffer_size: usize,
        max_message_size: usize,
        max_chunk_count: usize,
    ) {
        if send_buffer_size > 0
            && (self.send_buffer_size == 0 || send_buffer_size < self.send_buffer_size)
        {
            self.send_buffer_size = send_buffer_size;
        }
        if max_message_size > 0
            && (self.max_message_size == 0 || max_message_size < self.max_message_size)
        {
            self.max_message_size = max_message_size;
        }
        if max_chunk_count > 0
            && (self.max_chunk_count == 0 || max_chunk_count < self.max_chunk_count)
        {
            self.max_chunk_count = max_chunk_count;
        }
    }
}

impl Drop for SendBuffer {
    fn drop(&mut self) {
        // Pending partial writes cannot outlive this owner; erase its actual I/O backing.
        if !self.buffer.get_ref().is_empty() {
            self.buffer.get_mut().zeroize();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::{poll_fn, Future},
        io::Cursor,
        sync::Arc,
        task::Poll,
    };

    use ng_gateway_runtime::admission::ByteBudget;
    use parking_lot::RwLock;
    use tokio::io::AsyncReadExt;

    use super::SendBuffer;

    use crate::{
        comms::secure_channel::{Role, SecureChannel},
        RequestMessage,
    };
    use opcua_crypto::CertificateStore;
    use opcua_types::{
        ByteString, ChannelSecurityToken, ContextOwned, DateTime, ReadRequest, ReadValueId,
        RequestHeader, StatusCode, TimestampsToReturn,
    };

    fn get_buffer_and_channel() -> (SendBuffer, SecureChannel) {
        let buffer = SendBuffer::new(8196, 81960, 5, true);
        let mut channel = SecureChannel::new(
            Arc::new(RwLock::new(CertificateStore::new(
                std::path::Path::new("./pki"),
                {
                    let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                        .expect("test root layout");
                    ng_gateway_runtime::admission::ByteBudget::try_new(
                        root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                            .expect("test quota total"),
                    )
                    .expect("test budget admission")
                },
            ))),
            Role::Client,
            Arc::new(RwLock::new(ContextOwned::new_default(
                opcua_types::namespaces::NamespaceMap::try_default()
                    .expect("test namespace root admission"),
                opcua_types::DecodingOptions::default(),
            ))),
        );

        channel
            .install_security_token(
                ChannelSecurityToken {
                    channel_id: 1,
                    token_id: 1,
                    created_at: DateTime::now(),
                    revised_lifetime: 600_000,
                },
                &ByteString::null(),
            )
            .expect("Admitted None token for send fixture");
        (buffer, channel)
    }

    /// Create an actual transport owner in a caller-visible aggregate domain.
    fn admitted_buffer(budget: &ByteBudget) -> (SendBuffer, SecureChannel) {
        let mut channel = SecureChannel::new(
            Arc::new(RwLock::new(CertificateStore::new(
                std::path::Path::new("unused-send-pki"),
                {
                    let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                        .expect("test root layout");
                    ng_gateway_runtime::admission::ByteBudget::try_new(
                        root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                            .expect("test quota total"),
                    )
                    .expect("test budget admission")
                },
            ))),
            Role::Client,
            Arc::new(RwLock::new(ContextOwned::new_default(
                opcua_types::namespaces::NamespaceMap::new(budget.clone()),
                Default::default(),
            ))),
        );
        if budget.limit() > ByteBudget::control_bytes().expect("root layout") {
            channel
                .install_security_token(
                    ChannelSecurityToken {
                        channel_id: 1,
                        token_id: 1,
                        created_at: DateTime::now(),
                        revised_lifetime: 600_000,
                    },
                    &ByteString::null(),
                )
                .expect("Admitted None token for send fixture");
        }
        (SendBuffer::new(8192, 65536, 8, true), channel)
    }

    /// Warm message/chunk/cipher backing remains owned and can service equal work without new byte credit.
    #[tokio::test]
    async fn native_warm_transmit_reuses_actual_plaintext_and_chunk_storage_at_full_quota(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let (mut buffer, channel) = admitted_buffer(&budget);
        let channel_bytes = budget.used_bytes();
        buffer.write(1, admitted_request(), &channel)?;
        let original_slots = match buffer.chunks.front().ok_or("actual queued owner")? {
            super::PendingPayload::Message(message) => (
                message.as_ptr(),
                message[0].data.as_ptr(),
                message[0].data.capacity(),
            ),
            super::PendingPayload::Error { .. } => {
                return Err("expected native queued message".into())
            }
        };
        while buffer.should_encode_chunks() || buffer.can_read() {
            if buffer.should_encode_chunks() {
                buffer.encode_next_chunk(&channel)?;
            }
            buffer
                .read_into_async(&mut tokio::io::sink(), &channel)
                .await?;
        }
        let original_cipher = buffer.buffer.get_ref().as_ptr();
        let retained = budget.used_bytes();
        assert!(retained > ByteBudget::control_bytes().expect("root layout"));
        let pressure = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or("fill only unused original quota")?;
        for id in 2..=5 {
            buffer
                .write(id, admitted_request(), &channel)
                .expect("equal warmed work must reuse actual original backing without allocation");
            let backing = match buffer.chunks.front().ok_or("actual reused queued owner")? {
                super::PendingPayload::Message(message) => (
                    message.as_ptr(),
                    message[0].data.as_ptr(),
                    message[0].data.capacity(),
                ),
                super::PendingPayload::Error { .. } => {
                    return Err("expected reused native queued message".into())
                }
            };
            assert_eq!(
                backing, original_slots,
                "slot and plaintext pointers/capacity must be the actual warmed allocations"
            );
            while buffer.should_encode_chunks() || buffer.can_read() {
                if buffer.should_encode_chunks() {
                    buffer.encode_next_chunk(&channel)?;
                }
                buffer
                    .read_into_async(&mut tokio::io::sink(), &channel)
                    .await?;
            }
            assert_eq!(buffer.buffer.get_ref().as_ptr(), original_cipher);
            assert!(
                buffer.buffer.get_ref().is_empty(),
                "drained I-O bytes must be zeroized and cleared"
            );
            assert_eq!(
                budget.used_bytes(),
                budget.limit(),
                "steady-state encoding created or released retained capacity credit"
            );
        }
        drop(pressure);
        drop(buffer);
        assert_eq!(budget.used_bytes(), channel_bytes);
        drop(channel);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// None security can write original admitted chunks while retaining their full owner through I/O.
    #[tokio::test]
    async fn native_none_transmit_retains_original_plaintext_owner_until_actual_io_without_copy(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let (mut buffer, channel) = admitted_buffer(&budget);
        let channel_bytes = budget.used_bytes();
        buffer.write(1, admitted_request(), &channel)?;
        let expected = match buffer.chunks.front().ok_or("queued original frame")? {
            super::PendingPayload::Message(message) => message[0].data.clone(),
            super::PendingPayload::Error { .. } => {
                return Err("expected actual native frame".into())
            }
        };
        let retained = budget.used_bytes();
        buffer.encode_next_chunk(&channel)?;
        assert_eq!(buffer.buffer.get_ref().capacity(), 0, "None I/O must borrow its original admitted chunk rather than allocate/copy a second frame");
        assert_eq!(budget.used_bytes(), retained);
        let mut output = Cursor::new(Vec::new());
        while buffer.can_read() {
            buffer.read_into_async(&mut output, &channel).await?;
        }
        assert_eq!(output.into_inner(), expected);
        assert!(buffer.chunks.is_empty());
        assert!(buffer.idle_storage.is_some());
        assert_eq!(budget.used_bytes(), retained);
        drop(buffer);
        assert_eq!(budget.used_bytes(), channel_bytes);
        drop(channel);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Negotiation can tighten after queueing; direct I/O must recheck the actual complete frame.
    #[test]
    fn native_none_io_rechecks_revised_frame_limit_before_exposing_plaintext(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let (mut buffer, channel) = admitted_buffer(&budget);
        let channel_bytes = budget.used_bytes();
        buffer.write(1, admitted_request(), &channel)?;
        let retained = budget.used_bytes();
        buffer.revise(32, 65536, 8);
        assert_eq!(
            buffer.encode_next_chunk(&channel),
            Err(StatusCode::BadEncodingLimitsExceeded)
        );
        assert!(!buffer.can_read());
        assert_eq!(buffer.buffer.get_ref().capacity(), 0);
        assert_eq!(buffer.chunks.len(), 1);
        assert_eq!(budget.used_bytes(), retained);
        drop(buffer);
        assert_eq!(budget.used_bytes(), channel_bytes);
        drop(channel);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// A channel error cannot destroy the active borrowed frame or send abandoned later chunks.
    #[tokio::test]
    async fn native_none_partial_io_keeps_original_owner_across_error_and_rejects_foreign_mutation(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let (mut buffer, channel) = admitted_buffer(&budget);
        let channel_bytes = budget.used_bytes();
        let large: RequestMessage = ReadRequest {
            request_header: RequestHeader::new(Default::default(), &DateTime::null(), 101),
            max_age: 0.0,
            timestamps_to_return: TimestampsToReturn::Both,
            nodes_to_read: Some(
                (0..1000)
                    .map(|id| ReadValueId {
                        node_id: (1, id).into(),
                        attribute_id: 13,
                        ..Default::default()
                    })
                    .collect(),
            ),
        }
        .into();
        buffer.write(1, large, &channel)?;
        buffer.write(2, admitted_request(), &channel)?;
        let expected = match buffer.chunks.front().ok_or("original fragmented frame")? {
            super::PendingPayload::Message(message) => {
                assert!(message.len() >= 2);
                message[0].data.clone()
            }
            super::PendingPayload::Error { .. } => {
                return Err("expected fragmented native message".into())
            }
        };
        buffer.encode_next_chunk(&channel)?;
        let (mut writer, mut reader) = tokio::io::duplex(1);
        buffer.read_into_async(&mut writer, &channel).await?;
        assert_eq!(buffer.buffer.position(), 1);
        {
            let pending = buffer.read_into_async(&mut writer, &channel);
            tokio::pin!(pending);
            poll_fn(|cx| {
                assert!(pending.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }
        let before = budget.used_bytes();
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let (_, foreign_channel) = admitted_buffer(&foreign);
        let foreign_channel_bytes = foreign.used_bytes();
        assert_eq!(
            buffer.write_error(
                super::ErrorMessage::new(StatusCode::BadCommunicationError, "foreign"),
                &foreign_channel
            ),
            Err(StatusCode::BadInvalidState)
        );
        assert_eq!(budget.used_bytes(), before);
        assert_eq!(buffer.chunks.len(), 2);
        assert_eq!(buffer.buffer.position(), 1);
        buffer.write_error(
            super::ErrorMessage::new(StatusCode::BadTcpMessageTooLarge, "stop"),
            &channel,
        )?;
        assert_eq!(
            buffer.chunks.len(),
            2,
            "keep current original frame plus actual Error only"
        );
        let mut first = [0];
        reader.read_exact(&mut first).await?;
        let mut actual = vec![first[0]];
        while buffer.can_read() {
            buffer.read_into_async(&mut actual, &channel).await?;
        }
        assert_eq!(
            actual, expected,
            "a queued error must not invalidate the borrowed partial frame"
        );
        assert_eq!(buffer.chunks.len(), 1);
        assert!(matches!(
            buffer.chunks.front(),
            Some(super::PendingPayload::Error { .. })
        ));
        buffer.encode_next_chunk(&channel)?;
        let mut error_wire = Vec::new();
        while buffer.can_read() {
            buffer.read_into_async(&mut error_wire, &channel).await?;
        }
        let error = <super::ErrorMessage as opcua_types::SimpleBinaryDecodable>::decode(
            &mut Cursor::new(error_wire),
            &channel.decoding_options(),
        )?;
        assert_eq!(error.error, StatusCode::BadTcpMessageTooLarge);
        assert_eq!(error.reason.as_ref(), "stop");
        assert!(buffer.chunks.is_empty());
        drop(buffer);
        assert_eq!(budget.used_bytes(), channel_bytes);
        drop(channel);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(foreign.used_bytes(), foreign_channel_bytes);
        drop(foreign_channel);
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Actual queue, checked chunk encoder, security staging and drained I/O; run explicitly after quiescence.
    #[tokio::test]
    #[ignore = "explicit repeated native transmit performance measurement"]
    async fn native_transmit_queue_security_io_benchmark() -> Result<(), Box<dyn std::error::Error>>
    {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4 * 1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let (mut buffer, channel) = admitted_buffer(&budget);
        let channel_bytes = budget.used_bytes();
        for id in 1..=64 {
            buffer.write(id, admitted_request(), &channel)?;
            while buffer.should_encode_chunks() || buffer.can_read() {
                if buffer.should_encode_chunks() {
                    buffer.encode_next_chunk(&channel)?;
                }
                buffer
                    .read_into_async(&mut tokio::io::sink(), &channel)
                    .await?;
            }
        }
        let operations = 10000u32;
        let started = std::time::Instant::now();
        for id in 65..65 + operations {
            buffer.write(id, admitted_request(), &channel)?;
            while buffer.should_encode_chunks() || buffer.can_read() {
                if buffer.should_encode_chunks() {
                    buffer.encode_next_chunk(&channel)?;
                }
                buffer
                    .read_into_async(&mut tokio::io::sink(), &channel)
                    .await?;
            }
        }
        let elapsed = started.elapsed().as_nanos();
        println!(
            "NATIVE_TRANSMIT_BENCH operations={operations} elapsed_ns={elapsed} retained_bytes={}",
            budget.used_bytes()
        );
        drop(buffer);
        assert_eq!(budget.used_bytes(), channel_bytes);
        drop(channel);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// A small service message exercises the real queue and wire encoder.
    fn admitted_request() -> RequestMessage {
        ReadRequest {
            request_header: RequestHeader::new(Default::default(), &DateTime::null(), 101),
            max_age: 0.0,
            timestamps_to_return: TimestampsToReturn::Both,
            nodes_to_read: Some(vec![ReadValueId {
                node_id: (1, 1).into(),
                attribute_id: 13,
                ..Default::default()
            }]),
        }
        .into()
    }

    #[test]
    fn native_send_zero_quota_refuses_before_retaining_queue_or_cipher_storage(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        let (mut buffer, channel) = admitted_buffer(&budget);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let error = buffer
            .write(1, admitted_request(), &channel)
            .expect_err("zero aggregate quota must refuse actual send");
        assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
        assert!(buffer.chunks.is_empty());
        assert_eq!(buffer.chunks.capacity(), 0);
        assert_eq!(buffer.buffer.get_ref().capacity(), 0);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[tokio::test]
    async fn native_send_cancelled_partial_write_keeps_cipher_owner_and_recovers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let (mut buffer, channel) = admitted_buffer(&budget);
        let channel_bytes = budget.used_bytes();
        buffer.write(1, admitted_request(), &channel)?;
        let queued = budget.used_bytes();
        assert!(queued > ByteBudget::control_bytes().expect("root layout"));
        buffer.encode_next_chunk(&channel)?;
        assert!(matches!(
            buffer.chunks.front(),
            Some(super::PendingPayload::Message(_))
        ));
        let active_plaintext = match buffer.chunks.front().ok_or("original pending I/O owner")? {
            super::PendingPayload::Message(message) => {
                std::mem::size_of::<crate::comms::message_chunk::MessageChunk>() * message.len()
                    + message
                        .iter()
                        .map(|chunk| chunk.data.capacity())
                        .sum::<usize>()
            }
            super::PendingPayload::Error { .. } => {
                return Err("expected actual plaintext I/O owner".into())
            }
        };
        let retained = active_plaintext
            + buffer.buffer.get_ref().capacity()
            + std::mem::size_of::<super::PendingPayload>() * buffer.chunks.capacity()
            + buffer
                .security_work
                .as_ref()
                .map_or(0, super::SecurityWork::retained_bytes)
            + buffer
                .idle_storage
                .as_ref()
                .map_or(0, super::ChunkStorage::retained_bytes);
        assert_eq!(budget.used_bytes(), retained + channel_bytes);
        let expected = match buffer.chunks.front().ok_or("original pending I/O bytes")? {
            super::PendingPayload::Message(message) => message[0].data.clone(),
            super::PendingPayload::Error { .. } => {
                return Err("expected actual plaintext I/O bytes".into())
            }
        };
        let (mut writer, mut reader) = tokio::io::duplex(1);
        buffer.read_into_async(&mut writer, &channel).await?;
        assert_eq!(buffer.buffer.position(), 1);
        {
            let pending = buffer.read_into_async(&mut writer, &channel);
            tokio::pin!(pending);
            poll_fn(|cx| {
                assert!(pending.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }
        assert_eq!(buffer.buffer.position(), 1);
        assert_eq!(budget.used_bytes(), retained + channel_bytes);
        let mut actual = Vec::new();
        let mut byte = [0u8];
        reader.read_exact(&mut byte).await?;
        actual.push(byte[0]);
        while buffer.can_read() {
            buffer.read_into_async(&mut writer, &channel).await?;
            reader.read_exact(&mut byte).await?;
            actual.push(byte[0]);
        }
        assert_eq!(actual, expected);
        assert_eq!(
            budget.used_bytes(),
            retained + channel_bytes,
            "reusable storage and the live channel retain their separate credit after IO drains"
        );
        let occupied = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or("fill remaining quota")?;
        let larger: RequestMessage = ReadRequest {
            request_header: RequestHeader::new(Default::default(), &DateTime::null(), 102),
            max_age: 0.0,
            timestamps_to_return: TimestampsToReturn::Both,
            nodes_to_read: Some(
                (0..500)
                    .map(|id| ReadValueId {
                        node_id: (1, id).into(),
                        attribute_id: 13,
                        ..Default::default()
                    })
                    .collect(),
            ),
        }
        .into();
        assert_eq!(
            buffer
                .write(2, larger, &channel)
                .expect_err("full domain must refuse actual additional chunk backing")
                .status(),
            StatusCode::BadEncodingLimitsExceeded
        );
        assert!(buffer.chunks.is_empty());
        drop(occupied);
        buffer.write(3, admitted_request(), &channel)?;
        buffer.encode_next_chunk(&channel)?;
        let mut sink = Cursor::new(Vec::new());
        buffer.read_into_async(&mut sink, &channel).await?;
        assert!(!sink.get_ref().is_empty());
        drop(buffer);
        assert_eq!(budget.used_bytes(), channel_bytes);
        drop(channel);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[tokio::test]
    async fn native_send_write_zero_preserves_cipher_and_reports_transport_failure(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let (mut buffer, channel) = admitted_buffer(&budget);
        let channel_bytes = budget.used_bytes();
        buffer.write(1, admitted_request(), &channel)?;
        buffer.encode_next_chunk(&channel)?;
        let retained = budget.used_bytes();
        let mut empty = [];
        let mut sink = Cursor::new(empty.as_mut_slice());
        let error = buffer
            .read_into_async(&mut sink, &channel)
            .await
            .expect_err("zero I-O progress is a failure");
        assert!(
            matches!(error, super::SendError::Io(error) if error.kind() == std::io::ErrorKind::WriteZero)
        );
        assert_eq!(buffer.buffer.position(), 0);
        assert!(buffer.can_read());
        assert_eq!(budget.used_bytes(), retained);
        drop(buffer);
        assert_eq!(budget.used_bytes(), channel_bytes);
        drop(channel);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn native_send_domain_switch_refuses_without_losing_existing_owner(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let (mut buffer, channel) = admitted_buffer(&budget);
        let channel_bytes = budget.used_bytes();
        buffer.write(1, admitted_request(), &channel)?;
        let retained = budget.used_bytes();
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let (_, foreign_channel) = admitted_buffer(&foreign);
        let foreign_channel_bytes = foreign.used_bytes();
        assert_eq!(
            buffer
                .write(2, admitted_request(), &foreign_channel)
                .expect_err("foreign aggregate domain must refuse")
                .status(),
            StatusCode::BadInvalidState
        );
        assert_eq!(buffer.chunks.len(), 1);
        assert_eq!(budget.used_bytes(), retained);
        assert_eq!(foreign.used_bytes(), foreign_channel_bytes);
        drop(foreign_channel);
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        drop(buffer);
        assert_eq!(budget.used_bytes(), channel_bytes);
        drop(channel);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_buffer_simple() {
        // Write a small message to the buffer
        let message = ReadRequest {
            request_header: RequestHeader::new(Default::default(), &DateTime::null(), 101),
            max_age: 0.0,
            timestamps_to_return: TimestampsToReturn::Both,
            nodes_to_read: Some(vec![ReadValueId {
                node_id: (1, 1).into(),
                attribute_id: 1,
                ..Default::default()
            }]),
        };

        let (mut buffer, channel) = get_buffer_and_channel();

        let m: RequestMessage = message.into();
        let request_id = buffer.write(1, m, &channel).unwrap();
        assert_eq!(request_id, 1);

        assert!(buffer.should_encode_chunks());
        assert_eq!(buffer.chunks.len(), 1);
        buffer.encode_next_chunk(&channel).unwrap();
        assert!(buffer.can_read());

        let mut cursor = Cursor::new(Vec::new());
        buffer.read_into_async(&mut cursor, &channel).await.unwrap();
        assert!(cursor.get_ref().len() > 50);
    }

    #[tokio::test]
    async fn test_buffer_chunking() {
        // Write a large enough message that it is split into chunks.
        let message = ReadRequest {
            request_header: RequestHeader::new(Default::default(), &DateTime::null(), 101),
            max_age: 0.0,
            timestamps_to_return: TimestampsToReturn::Both,
            nodes_to_read: Some(
                (0..1000)
                    .map(|r| ReadValueId {
                        node_id: (1, r).into(),
                        attribute_id: 1,
                        ..Default::default()
                    })
                    .collect(),
            ),
        };

        let (mut buffer, channel) = get_buffer_and_channel();

        let m: RequestMessage = message.into();
        let request_id = buffer.write(1, m, &channel).unwrap();
        assert_eq!(request_id, 1);

        assert_eq!(buffer.chunks.len(), 1);
        let mut cursor = Cursor::new(Vec::new());

        for _ in 0..3 {
            assert!(buffer.should_encode_chunks());
            buffer.encode_next_chunk(&channel).unwrap();
            assert!(!buffer.should_encode_chunks());
            assert!(buffer.can_read());

            buffer.read_into_async(&mut cursor, &channel).await.unwrap();
        }
        assert!(!buffer.should_encode_chunks());
        assert!(!buffer.can_read());
        assert!(cursor.get_ref().len() > 8196 * 2 && cursor.get_ref().len() < 8196 * 3);
    }

    #[test]
    fn test_buffer_too_large_message() {
        // Write a very large message exceeding the max message size.
        let message = ReadRequest {
            request_header: RequestHeader::new(Default::default(), &DateTime::null(), 101),
            max_age: 0.0,
            timestamps_to_return: TimestampsToReturn::Both,
            nodes_to_read: Some(
                (0..10000)
                    .map(|r| ReadValueId {
                        node_id: (1, r).into(),
                        attribute_id: 1,
                        ..Default::default()
                    })
                    .collect(),
            ),
        };

        let (mut buffer, channel) = get_buffer_and_channel();

        let m: RequestMessage = message.into();
        let err = buffer.write(1, m, &channel).unwrap_err();
        assert_eq!(err.status(), StatusCode::BadRequestTooLarge);
    }

    #[test]
    fn test_buffer_too_many_chunks() {
        // Write a large enough message that we exceed the maximum chunk count.
        let message = ReadRequest {
            request_header: RequestHeader::new(Default::default(), &DateTime::null(), 101),
            max_age: 0.0,
            timestamps_to_return: TimestampsToReturn::Both,
            nodes_to_read: Some(
                (0..4000)
                    .map(|r| ReadValueId {
                        node_id: (1, r).into(),
                        attribute_id: 1,
                        ..Default::default()
                    })
                    .collect(),
            ),
        };

        let (mut buffer, channel) = get_buffer_and_channel();

        let m: RequestMessage = message.into();
        let err = buffer.write(1, m, &channel).unwrap_err();
        assert_eq!(err.status(), StatusCode::BadRequestTooLarge);
    }

    #[tokio::test]
    async fn test_buffer_read_partial() {
        // Write a large message to the buffer.
        let message = ReadRequest {
            request_header: RequestHeader::new(Default::default(), &DateTime::null(), 101),
            max_age: 0.0,
            timestamps_to_return: TimestampsToReturn::Both,
            nodes_to_read: Some(
                (0..1000)
                    .map(|r| ReadValueId {
                        node_id: (1, r).into(),
                        attribute_id: 1,
                        ..Default::default()
                    })
                    .collect(),
            ),
        };

        let (mut buffer, channel) = get_buffer_and_channel();

        let m: RequestMessage = message.into();
        let request_id = buffer.write(1, m, &channel).unwrap();
        assert_eq!(request_id, 1);

        assert_eq!(buffer.chunks.len(), 1);
        // Use a fixed size buffer exactly half the chunk size. This simulates a TCP connection
        // writing data in smaller chunks than configured chunk size.
        let mut buf = [0u8; 4098];
        // Cursor<&mut [u8; N]> doesn't support AsyncWrite, but Cursor<&mut [u8]> does.
        let mut cursor = Cursor::new(&mut buf as &mut [u8]);

        for _ in 0..2 {
            println!("Encode chunks");
            assert!(buffer.should_encode_chunks());
            buffer.encode_next_chunk(&channel).unwrap();
            assert!(!buffer.should_encode_chunks());
            assert!(buffer.can_read());

            buffer.read_into_async(&mut cursor, &channel).await.unwrap();
            assert!(buffer.can_read());
            assert_eq!(cursor.position(), 4098);
            cursor.set_position(0);
            buffer.read_into_async(&mut cursor, &channel).await.unwrap();
            assert!(!buffer.can_read());
            assert_eq!(cursor.position(), 4098);
            cursor.set_position(0);
        }
        assert!(buffer.should_encode_chunks());
        buffer.encode_next_chunk(&channel).unwrap();
        assert!(buffer.can_read());
        buffer.read_into_async(&mut cursor, &channel).await.unwrap();
        assert!(cursor.position() < 4098);

        assert!(!buffer.should_encode_chunks());
        assert!(!buffer.can_read());
    }
}
