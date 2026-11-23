//! Connection-owned frame limits and optional wire buffer admission.
use crate::{
    error::ConnectionError,
    executor::PayloadAdmission,
    message::{Codec, Frame, FrameLayout, InboundFrame, OutboundFrame},
};
use bytes::BytesMut;
#[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs"))]
mod wire;

/// Numeric limits come from the caller; no application budget or default policy lives here.
pub(crate) struct FrameCodec {
    max_frame_bytes: Option<usize>,
    admission: Option<PayloadAdmission>,
    #[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs"))]
    wire_buffers: Option<wire::WireBuffers>,
}

impl FrameCodec {
    pub(crate) fn new(
        max_frame_bytes: Option<usize>,
        admission: Option<PayloadAdmission>,
    ) -> Result<Self, ConnectionError> {
        if max_frame_bytes.is_some_and(|limit| !(8..=u32::MAX as usize).contains(&limit)) {
            return Err(ConnectionError::Encoding(
                "invalid maximum Pulsar frame bytes".into(),
            ));
        }
        Ok(Self {
            max_frame_bytes,
            admission,
            #[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs"))]
            wire_buffers: None,
        })
    }

    fn check_size(&self, size: usize) -> Result<(), &'static str> {
        if size < 8 {
            return Err("Pulsar frame is smaller than the command header");
        }
        if size - 4 > u32::MAX as usize {
            return Err("Pulsar frame exceeds its protocol length field");
        }
        if self.max_frame_bytes.is_some_and(|limit| size > limit) {
            return Err("Pulsar frame exceeds configured maximum frame bytes");
        }
        Ok(())
    }

    /// Check the declared frame as soon as its four-byte prefix is available.
    fn incoming(&self, source: &[u8]) -> Result<(), ConnectionError> {
        let Some(header) = source.get(..4) else {
            return Ok(());
        };
        let remaining = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let size = remaining
            .checked_add(4)
            .ok_or_else(|| ConnectionError::Decoding("Pulsar frame length overflow".into()))?;
        self.check_size(size)
            .map_err(|reason| ConnectionError::Decoding(reason.into()))
    }

    /// Reject before reserving or changing the receiving buffer.
    pub(crate) fn outgoing(&self, frame: Frame<'_>) -> Result<FrameLayout, ConnectionError> {
        let layout = FrameLayout::new(frame)?;
        self.check_size(layout.len)
            .map_err(|reason| ConnectionError::Encoding(reason.into()))?;
        Ok(layout)
    }

    fn decode_frame(&self, source: &mut BytesMut) -> Result<Option<InboundFrame>, ConnectionError> {
        self.incoming(source)?;
        Codec::decode_frame(source, self.admission.as_ref())
    }

    #[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs"))]
    fn prepare_read(&mut self, source: &mut BytesMut) -> Result<(), ConnectionError> {
        if let (Some(wire), Some(admission)) = (&mut self.wire_buffers, &self.admission) {
            // Framed calls reserve(1) after a decoder returns no frame.
            wire.read.ensure(
                source,
                1,
                self.max_frame_bytes.unwrap_or(usize::MAX),
                admission,
            )?;
        }
        Ok(())
    }
}

#[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs"))]
impl tokio_util::codec::Encoder<OutboundFrame> for FrameCodec {
    type Error = ConnectionError;
    fn encode(&mut self, message: OutboundFrame, target: &mut BytesMut) -> Result<(), Self::Error> {
        let frame = message.frame();
        let layout = self.outgoing(frame)?;
        if let (Some(wire), Some(admission)) = (&mut self.wire_buffers, &self.admission) {
            wire.write.ensure(
                target,
                layout.len,
                self.max_frame_bytes.unwrap_or(usize::MAX),
                admission,
            )?;
        } else {
            target.reserve(layout.len);
        }
        Codec::encode_frame(frame, layout, target)
    }
}

#[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs"))]
impl tokio_util::codec::Decoder for FrameCodec {
    type Item = InboundFrame;
    type Error = ConnectionError;
    fn decode(&mut self, source: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let message = self.decode_frame(source)?;
        if message.is_none() {
            self.prepare_read(source)?;
        }
        Ok(message)
    }

    fn decode_eof(&mut self, source: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let message = self.decode_frame(source)?;
        if message.is_none() {
            if !source.is_empty() {
                return Err(std::io::Error::other("bytes remaining on stream").into());
            }
            self.prepare_read(source)?;
        }
        Ok(message)
    }
}

#[cfg(any(
    feature = "async-std-runtime",
    feature = "async-std-rustls-runtime-aws-lc-rs"
))]
impl asynchronous_codec::Encoder for FrameCodec {
    type Item<'a> = OutboundFrame;
    type Error = ConnectionError;
    fn encode(&mut self, message: OutboundFrame, target: &mut BytesMut) -> Result<(), Self::Error> {
        let frame = message.frame();
        let layout = self.outgoing(frame)?;
        target.reserve(layout.len);
        Codec::encode_frame(frame, layout, target)
    }
}

#[cfg(any(
    feature = "async-std-runtime",
    feature = "async-std-rustls-runtime-aws-lc-rs"
))]
impl asynchronous_codec::Decoder for FrameCodec {
    type Item = InboundFrame;
    type Error = ConnectionError;
    fn decode(&mut self, source: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        self.decode_frame(source)
    }
}

#[cfg(all(
    test,
    any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs")
))]
mod tests {
    use super::*;
    use crate::message::{
        proto::{base_command::Type, BaseCommand, CommandSend, MessageMetadata},
        Message, Payload,
    };
    use std::error::Error;
    use tokio_util::codec::{Decoder, Encoder};

    fn message() -> Message {
        Message {
            command: BaseCommand {
                r#type: Type::Send as i32,
                send: Some(CommandSend {
                    producer_id: 1,
                    sequence_id: 2,
                    ..Default::default()
                }),
                ..Default::default()
            },
            payload: Some(Payload {
                metadata: MessageMetadata {
                    producer_name: "producer".into(),
                    sequence_id: 2,
                    publish_time: 3,
                    ..Default::default()
                },
                data: b"bounded-data".to_vec(),
                data_owner: None,
            }),
        }
    }

    #[test]
    fn declared_limits_reject_before_body_wait_or_buffer_growth() -> Result<(), Box<dyn Error>> {
        for remaining in [0u32, 3, 4093, u32::MAX] {
            let mut source = BytesMut::from(remaining.to_be_bytes().as_slice());
            let before = source.clone();
            let capacity = source.capacity();
            assert!(matches!(
                FrameCodec::new(Some(4096), None)?.decode(&mut source),
                Err(ConnectionError::Decoding(_))
            ));
            assert_eq!(source, before);
            assert_eq!(source.capacity(), capacity);
        }
        Ok(())
    }

    #[test]
    fn partial_header_is_preserved_without_growth() -> Result<(), Box<dyn Error>> {
        let header = 100u32.to_be_bytes();
        let mut codec = FrameCodec::new(Some(104), None)?;
        for length in 0..=4 {
            let mut source = BytesMut::from(&header[..length]);
            let capacity = source.capacity();
            assert!(codec.decode(&mut source)?.is_none());
            assert_eq!(source.as_ref(), &header[..length]);
            assert_eq!(source.capacity(), capacity);
        }
        Ok(())
    }

    #[test]
    fn inclusive_boundary_preserves_wire_and_coalesced_frames() -> Result<(), Box<dyn Error>> {
        let mut original = BytesMut::new();
        Codec.encode(message(), &mut original)?;
        let mut bounded = BytesMut::new();
        let mut codec = FrameCodec::new(Some(original.len()), None)?;
        codec.encode(message().into(), &mut bounded)?;
        assert_eq!(bounded, original);
        bounded.extend_from_slice(&original);
        for _ in 0..2 {
            let decoded = codec.decode(&mut bounded)?.ok_or("frame")?;
            assert_eq!(decoded.message.command, message().command);
            assert_eq!(
                decoded.message.payload.ok_or("payload")?.data,
                b"bounded-data"
            );
        }
        assert!(bounded.is_empty());
        assert!(codec.decode_eof(&mut bounded)?.is_none());
        Ok(())
    }

    #[test]
    fn oversized_output_does_not_modify_or_grow_receiver() -> Result<(), Box<dyn Error>> {
        let mut wire = BytesMut::new();
        Codec.encode(message(), &mut wire)?;
        let mut target = BytesMut::from(b"retained".as_slice());
        let capacity = target.capacity();
        assert!(matches!(
            FrameCodec::new(Some(wire.len() - 1), None)?.encode(message().into(), &mut target),
            Err(ConnectionError::Encoding(_))
        ));
        assert_eq!(target.as_ref(), b"retained");
        assert_eq!(target.capacity(), capacity);
        Ok(())
    }

    #[test]
    fn invalid_configuration_and_protocol_overflow_are_refused() -> Result<(), Box<dyn Error>> {
        for limit in [0, 1, 7] {
            assert!(matches!(
                FrameCodec::new(Some(limit), None),
                Err(ConnectionError::Encoding(_))
            ));
        }
        if let Some(limit) = (u32::MAX as usize).checked_add(1) {
            assert!(matches!(
                FrameCodec::new(Some(limit), None),
                Err(ConnectionError::Encoding(_))
            ));
        }
        if let Some(size) = (u32::MAX as usize).checked_add(5) {
            assert!(FrameCodec::new(None, None)?.check_size(size).is_err());
        }
        assert!(FrameCodec::new(Some(8), None).is_ok());
        Ok(())
    }

    #[test]
    fn payload_admission_preserves_crc_precedence_and_refused_frame() -> Result<(), Box<dyn Error>>
    {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let mut frame = BytesMut::new();
        Codec.encode(message(), &mut frame)?;
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let admission: PayloadAdmission =
            Arc::new(
                move |capacity| match observed.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        assert!(capacity > b"bounded-data".len());
                        Ok(bytes::Bytes::new())
                    }
                    1 => {
                        assert_eq!(capacity, b"bounded-data".len());
                        Err(std::io::ErrorKind::OutOfMemory.into())
                    }
                    _ => panic!("unexpected frame admission"),
                },
            );
        let mut codec = FrameCodec::new(Some(frame.len()), Some(admission))?;
        let mut corrupt = frame.clone();
        *corrupt.last_mut().ok_or("frame payload")? ^= 1;
        assert!(
            matches!(codec.decode(&mut corrupt), Err(ConnectionError::Decoding(reason)) if reason.contains("Checksum"))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let unchanged = frame.clone();
        assert!(
            matches!(codec.decode(&mut frame), Err(ConnectionError::Io(error)) if error.kind() == std::io::ErrorKind::OutOfMemory)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(frame, unchanged);
        Ok(())
    }
    #[test]
    fn frame_metadata_pressure_refuses_before_payload_copy() -> Result<(), Box<dyn Error>> {
        let mut original = message();
        let payload = original.payload.as_mut().ok_or("missing fixture payload")?;
        payload.metadata.producer_name = "producer".repeat(128);
        let body = payload.data.len();
        let mut source = BytesMut::new();
        Codec.encode(original, &mut source)?;
        let admission: PayloadAdmission = std::sync::Arc::new(move |capacity| {
            if capacity <= body {
                Ok(bytes::Bytes::new())
            } else {
                Err(std::io::ErrorKind::OutOfMemory.into())
            }
        });
        let before = source.clone();
        let result = FrameCodec::new(Some(source.len()), Some(admission))?.decode(&mut source);
        assert!(
            matches!(result, Err(ConnectionError::Io(error)) if error.kind() == std::io::ErrorKind::OutOfMemory),
            "frame metadata must be admitted independently before copying the body"
        );
        assert_eq!(source, before);
        Ok(())
    }
    #[test]
    fn command_metadata_pressure_refuses_before_prost_decode() -> Result<(), Box<dyn Error>> {
        let mut source = BytesMut::new();
        Codec.encode(
            Message {
                command: BaseCommand {
                    r#type: Type::LookupResponse as i32,
                    lookup_topic_response: Some(crate::proto::CommandLookupTopicResponse {
                        request_id: 7,
                        broker_service_url: Some("pulsar://".to_owned() + &"host".repeat(256)),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                payload: None,
            },
            &mut source,
        )?;
        let admission: PayloadAdmission =
            std::sync::Arc::new(|_| Err(std::io::ErrorKind::OutOfMemory.into()));
        let before = source.clone();
        let result = FrameCodec::new(Some(source.len()), Some(admission))?.decode(&mut source);
        assert!(
            matches!(result, Err(ConnectionError::Io(error)) if error.kind() == std::io::ErrorKind::OutOfMemory),
            "command metadata must be admitted before allocating the decoded response"
        );
        assert_eq!(source, before);
        Ok(())
    }
}
