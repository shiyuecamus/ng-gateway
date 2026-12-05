//! Tokio stream adapter; original structural boundaries and checksum stay in the native core.

use crate::error::Error;
use bytes::{Buf, BytesMut};
use ng_proto_cjt188::{
    error::Error as ErrorError,
    frame::{Frame, Scan, MAX_FRAME_BYTES},
};
use tokio_util::codec::{Decoder, Encoder};

/// Cumulative discarded-noise work is bounded per original communication.
pub struct Framing {
    noise: usize,
    maximum_noise: usize,
}
impl Framing {
    /// Fix the maximum original resynchronization work before transport handoff.
    pub fn new(maximum_noise: usize) -> Self {
        Self {
            noise: 0,
            maximum_noise,
        }
    }
    /// One original exclusive operation owns a fresh noise budget.
    pub fn begin(&mut self) {
        self.noise = 0;
    }
}
impl Decoder for Framing {
    type Item = Frame;
    type Error = Error;
    fn decode(&mut self, buffer: &mut BytesMut) -> Result<Option<Frame>, Error> {
        let (discard, bytes) = match Scan::inspect(buffer) {
            Scan::More { discard } => (discard, None),
            Scan::Complete { discard, bytes } => (discard, Some(bytes)),
        };
        self.noise = self
            .noise
            .checked_add(discard)
            .filter(|noise| *noise <= self.maximum_noise)
            .ok_or(ErrorError::Capacity {
                resource: "original communication noise bytes",
                limit: self.maximum_noise,
            })?;
        buffer.advance(discard);
        if let Some(bytes) = bytes {
            Frame::decode(buffer.split_to(bytes).freeze())
                .map(Some)
                .map_err(Into::into)
        } else {
            buffer.reserve(MAX_FRAME_BYTES.saturating_sub(buffer.len()));
            Ok(None)
        }
    }
}
impl Encoder<Frame> for Framing {
    type Error = Error;
    fn encode(&mut self, frame: Frame, buffer: &mut BytesMut) -> Result<(), Error> {
        buffer.extend_from_slice(&frame.encode()?);
        Ok(())
    }
}
