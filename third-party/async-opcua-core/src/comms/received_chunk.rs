//! An incoming secure-conversation chunk retains its original wire/crypto allocation credit.

use super::{
    frame_buffer::FrameBuffer,
    message_chunk::{MessageChunk, MessageChunkHeader, MessageChunkType, MessageIsFinalType},
};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use opcua_types::{DecodingOptions, EncodingResult, Error, SimpleBinaryDecodable, StatusCode};
use std::{io::Cursor, ops::Deref};

/// No mutable or owned extraction can detach incoming backing from its aggregate admission.
pub struct ReceivedChunk {
    /// Protocol bytes are retired before their original allocation charge.
    pub(crate) chunk: MessageChunk,
    /// Transferable charge for wire backing and bounded temporary crypto storage.
    pub(crate) lease: ByteLease,
}

impl std::fmt::Debug for ReceivedChunk {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReceivedChunk")
            .field("bytes", &self.chunk.data.len())
            .finish_non_exhaustive()
    }
}
impl Deref for ReceivedChunk {
    type Target = MessageChunk;
    fn deref(&self) -> &MessageChunk {
        &self.chunk
    }
}
impl AsRef<MessageChunk> for ReceivedChunk {
    fn as_ref(&self) -> &MessageChunk {
        &self.chunk
    }
}

impl ReceivedChunk {
    /// Admit caller-owned fixture/transport bytes before retaining them in the native receiver.
    pub fn from_bytes(data: Vec<u8>, budget: &ByteBudget) -> EncodingResult<Self> {
        Self::from_admitted(FrameBuffer::from_bytes(data, budget)?)
    }

    /// Transfer an already admitted transport allocation without copying or returning credit.
    pub(crate) fn from_admitted(frame: FrameBuffer) -> EncodingResult<Self> {
        if frame.data.capacity() > frame.lease.bytes() {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "incoming allocation exceeds its original credit",
            ));
        }
        let header =
            MessageChunkHeader::decode(&mut Cursor::new(&frame.data), &DecodingOptions::default())?;
        if header.message_type != MessageChunkType::Message
            && header.is_final != MessageIsFinalType::Final
        {
            return Err(Error::new(
                StatusCode::BadDecodingError,
                "incoming channel-control chunk must be final",
            ));
        }
        if header.message_size as usize != frame.data.len() {
            return Err(Error::new(
                StatusCode::BadDecodingError,
                "incoming chunk does not match its complete declared length",
            ));
        }
        Ok(Self {
            chunk: MessageChunk { data: frame.data },
            lease: frame.lease,
        })
    }
}

/// A bounded protocol diagnostic retains its own original payload lease inside the admitted Error context.
#[derive(Debug)]
struct AbortDiagnostic {
    reason: opcua_types::UAString,
}
impl std::fmt::Display for AbortDiagnostic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.reason.is_null() {
            formatter.write_str("Peer aborted the message")
        } else {
            std::fmt::Display::fmt(&self.reason, formatter)
        }
    }
}
impl std::error::Error for AbortDiagnostic {}

impl ReceivedChunk {
    /// Decode an authenticated Abort in this received owner's exact original domain.
    /// Security, channel and sequence checks precede this operation at every production caller.
    pub fn abort_error(
        &self,
        info: &super::message_chunk_info::ChunkInfo,
        options: &DecodingOptions,
    ) -> EncodingResult<Error> {
        if info.message_header.is_final != MessageIsFinalType::FinalError {
            return Err(Error::from(StatusCode::BadInvalidArgument));
        }
        let end = info
            .body_offset
            .checked_add(info.body_length)
            .ok_or(StatusCode::BadDecodingError)?;
        let body = self
            .data
            .get(info.body_offset..end)
            .ok_or(StatusCode::BadDecodingError)?;
        if body.len() < 8 {
            return Err(Error::from(StatusCode::BadDecodingError));
        }
        let status = StatusCode::decode(&mut Cursor::new(&body[..4]), options)?;
        if !status.is_bad() {
            return Err(Error::from(StatusCode::BadDecodingError));
        }
        let length = i32::from_le_bytes(
            body[4..8]
                .try_into()
                .map_err(|_| StatusCode::BadDecodingError)?,
        );
        let reason = if length == -1 {
            if body.len() != 8 {
                return Err(Error::from(StatusCode::BadDecodingError));
            }
            None
        } else {
            let length = usize::try_from(length).map_err(|_| StatusCode::BadDecodingError)?;
            if length.checked_add(8) != Some(body.len()) {
                return Err(Error::from(StatusCode::BadDecodingError));
            }
            if length > 4096 {
                // Part6 6.7.3 requires ignoring oversized diagnostics, not closing the valid channel.
                None
            } else {
                Some(std::str::from_utf8(&body[8..]).map_err(|_| StatusCode::BadDecodingError)?)
            }
        };
        let scope = opcua_types::admission::DecodeScope::new(self.lease.budget());
        let error = Error::admitted(status, scope, |scope| {
            Ok(AbortDiagnostic {
                reason: match reason {
                    Some(value) => opcua_types::UAString::copy_from(value, scope)?,
                    None => opcua_types::UAString::null(),
                },
            })
        });
        match error {
            Ok(error) => Ok(error),
            // The peer's actual status remains reportable even when optional diagnostics cannot be retained.
            Err(error)
                if matches!(
                    error.status(),
                    StatusCode::BadEncodingLimitsExceeded | StatusCode::BadOutOfMemory
                ) =>
            {
                Ok(Error::from(status))
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod abort_owner_tests {
    use super::super::{
        message_chunk::{MessageChunkType, MessageIsFinalType},
        secure_channel::SecureChannel,
        security_header::{SecurityHeader, SymmetricSecurityHeader},
    };
    use super::*;

    fn abort(budget: &ByteBudget, reason: &[u8]) -> EncodingResult<ReceivedChunk> {
        let mut body = StatusCode::BadTcpMessageTooLarge
            .bits()
            .to_le_bytes()
            .to_vec();
        body.extend_from_slice(
            &(i32::try_from(reason.len()).map_err(|_| StatusCode::BadEncodingLimitsExceeded)?)
                .to_le_bytes(),
        );
        body.extend_from_slice(reason);
        let header = SecurityHeader::Symmetric(SymmetricSecurityHeader { token_id: 0 });
        let chunk = MessageChunk::new(
            1,
            99,
            MessageChunkType::Message,
            MessageIsFinalType::FinalError,
            &header,
            0,
            &body,
        )?;
        ReceivedChunk::from_bytes(chunk.data, budget)
    }

    #[test]
    fn bounded_abort_diagnostic_survives_received_frame_retirement_and_releases_all_credit(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(16384).expect("test quota total"))
                .expect("test budget admission")
        };
        let chunk = abort(&budget, b"bounded native peer diagnostic")?;
        let channel =
            SecureChannel::new_no_certificate_store(crate::comms::secure_channel::Role::Server);
        let info = chunk.chunk_info(&channel)?;
        let error = chunk.abort_error(&info, &DecodingOptions::default())?;
        drop(chunk);
        assert_eq!(error.status(), StatusCode::BadTcpMessageTooLarge);
        assert!(error.to_string().contains("bounded native peer diagnostic"));
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        drop(error);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn oversized_abort_reason_is_ignored_and_quota_refusal_keeps_actual_peer_status(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(16384).expect("test quota total"))
                .expect("test budget admission")
        };
        let reason = vec![b'x'; 4097];
        let chunk = abort(&budget, &reason)?;
        let channel =
            SecureChannel::new_no_certificate_store(crate::comms::secure_channel::Role::Server);
        let info = chunk.chunk_info(&channel)?;
        let error = chunk.abort_error(&info, &DecodingOptions::default())?;
        assert_eq!(error.status(), StatusCode::BadTcpMessageTooLarge);
        assert!(!error.to_string().contains("xxxxxxxx"));
        drop(error);
        let mut pressure = ng_gateway_runtime::admission::ByteLease::new(budget.clone());
        assert!(pressure.grow(budget.limit() - budget.used_bytes()));
        let error = chunk.abort_error(&info, &DecodingOptions::default())?;
        assert_eq!(error.status(), StatusCode::BadTcpMessageTooLarge);
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(error);
        drop(pressure);
        drop(chunk);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
