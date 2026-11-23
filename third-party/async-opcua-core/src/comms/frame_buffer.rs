//! One exact wire allocation keeps its original quota through encode/decode and error retirement.

use super::tcp_types::MESSAGE_HEADER_LEN;
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use opcua_types::{EncodingResult, Error, SimpleBinaryEncodable, StatusCode};
use std::{alloc::Layout, io::Cursor};

/// Variable backing always retires before the corresponding aggregate credit.
pub struct FrameBuffer {
    /// The native codec/crypto boundary may move this buffer, never public callers.
    pub(crate) data: Vec<u8>,
    /// Last field preserves data-before-credit destruction on every error path.
    pub(crate) lease: ByteLease,
}
impl std::fmt::Debug for FrameBuffer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FrameBuffer")
            .field("bytes", &self.data.len())
            .finish_non_exhaustive()
    }
}
impl AsRef<[u8]> for FrameBuffer {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}
impl FrameBuffer {
    /// Admit complete known wire length before fallible allocation or socket body reads.
    pub fn new(size: usize, budget: &ByteBudget) -> EncodingResult<Self> {
        Layout::array::<u8>(size).map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "wire frame layout overflow",
            )
        })?;
        let lease = budget.reserve(size).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "aggregate frame backing bytes exhausted",
            )
        })?;
        let mut data = Vec::new();
        data.try_reserve_exact(size).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "frame backing allocation failed",
            )
        })?;
        if data.capacity() != size {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "frame capacity differs from admitted layout",
            ));
        }
        data.resize(size, 0);
        Ok(Self { data, lease })
    }
    /// Admit at most one following fixed header together with the current receive backing.
    /// Spare header bytes are optional: their refusal cannot reject an exactly affordable frame.
    pub(crate) fn receive(size: usize, budget: &ByteBudget) -> EncodingResult<Self> {
        let capacity = size.checked_add(MESSAGE_HEADER_LEN).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "receive header lookahead layout overflow",
            )
        })?;
        match Self::new(capacity, budget) {
            Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded => {
                Self::new(size, budget)
            }
            result => result,
        }
    }
    /// Adopt caller-owned reference/transport bytes before retaining them in the native domain.
    pub fn from_bytes(data: Vec<u8>, budget: &ByteBudget) -> EncodingResult<Self> {
        let lease = budget.reserve(data.capacity()).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "incoming reference backing exceeds aggregate admission",
            )
        })?;
        Ok(Self { data, lease })
    }
    /// Bound an outgoing HEL/ACK/ERR/RHE allocation before encoding or awaiting the writer.
    pub fn encode(
        message: &impl SimpleBinaryEncodable,
        budget: &ByteBudget,
    ) -> EncodingResult<Self> {
        let mut frame = Self::new(message.byte_len(), budget)?;
        let mut output = Cursor::new(frame.data.as_mut_slice());
        message.encode(&mut output)?;
        if output.position() as usize != frame.data.len() {
            return Err(Error::new(
                StatusCode::BadEncodingError,
                "wire encoder differs from its complete frame plan",
            ));
        }
        Ok(frame)
    }
}
