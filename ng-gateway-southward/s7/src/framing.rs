//! Tokio framing adapter for the native RFC1006 packet boundary.

use bytes::{Bytes, BytesMut};
use ng_proto_s7::transport::{Boundary, Packet};
use std::io::Error as IoError;
use tokio_util::codec::{Decoder, Encoder};

/// Framing retains one declared bounded packet. Application assembly belongs
/// to the single connection owner and never guesses from parse failure.
#[derive(Debug, Clone)]
pub struct Codec {
    maximum_tpdu: usize,
}

impl Default for Codec {
    /// The adapter's explicit initial CR policy offers 1024-octet TPDUs.
    fn default() -> Self {
        Self { maximum_tpdu: 1024 }
    }
}

impl Codec {
    /// Apply the qualified CC limit before application setup or stream splitting.
    pub fn negotiated(&mut self, maximum_tpdu: usize) {
        self.maximum_tpdu = maximum_tpdu;
    }
}

impl Decoder for Codec {
    type Item = Bytes;
    type Error = IoError;
    fn decode(&mut self, input: &mut BytesMut) -> Result<Option<Bytes>, IoError> {
        let bytes = match Boundary::inspect(input, self.maximum_tpdu).map_err(IoError::other)? {
            Boundary::More { .. } => return Ok(None),
            Boundary::Complete { bytes } => bytes,
        };
        Packet::decode(&input[..bytes], self.maximum_tpdu).map_err(IoError::other)?;
        Ok(Some(input.split_to(bytes).freeze()))
    }
}

impl Encoder<Bytes> for Codec {
    type Error = IoError;
    fn encode(&mut self, packet: Bytes, output: &mut BytesMut) -> Result<(), IoError> {
        output.extend_from_slice(&packet);
        Ok(())
    }
}
