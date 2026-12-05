//! Tokio buffering delegates all original frame and checksum facts to the native core.

use crate::error::Error;
use bytes::{Buf, BytesMut};
use ng_proto_dlt645::{
    control::Version,
    error::Error as ErrorError,
    frame::{Frame, Scan, MAX_FRAME_BYTES},
};
use tokio_util::codec::{Decoder, Encoder};

/// One logical exchange has a cumulative noise budget across every continuation.
pub struct Framing {
    version: Version,
    noise: usize,
    maximum_noise: usize,
}
impl Framing {
    /// Fix the native edition and bounded resynchronization work for this transport.
    pub fn new(version: Version, maximum_noise: usize) -> Self {
        Self {
            version,
            noise: 0,
            maximum_noise,
        }
    }
    /// A new original exchange resets noise accounting after acquiring the exclusive lease.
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
                resource: "logical exchange noise bytes",
                limit: self.maximum_noise,
            })?;
        buffer.advance(discard);
        match bytes {
            Some(bytes) => Frame::decode(buffer.split_to(bytes), self.version)
                .map(Some)
                .map_err(Into::into),
            None => {
                buffer.reserve(MAX_FRAME_BYTES.saturating_sub(buffer.len()));
                Ok(None)
            }
        }
    }
}
impl Encoder<Frame> for Framing {
    type Error = Error;
    fn encode(&mut self, item: Frame, buffer: &mut BytesMut) -> Result<(), Error> {
        buffer.extend_from_slice(&item.encode()?);
        Ok(())
    }
}
