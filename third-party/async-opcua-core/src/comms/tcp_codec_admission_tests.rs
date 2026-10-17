//! Frame admission must precede waiting for any advertised payload bytes.

use super::{AcknowledgeMessage, FrameSizeLimit, Message, TcpCodec};
use crate::{
    comms::{
        chunker::Chunker, secure_channel::SecureChannel, sequence_number::SequenceNumberHandle,
    },
    ResponseMessage,
};
use bytes::BytesMut;
use opcua_types::{
    constants::MAX_MESSAGE_SIZE, DataValue, DecodingOptions, ReadResponse, SimpleBinaryEncodable,
    Variant,
};
use std::error::Error;
use tokio_util::codec::Decoder;

/// Produce exactly the complete fixed header and no advertised payload.
fn header(kind: &[u8; 4], size: u32) -> BytesMut {
    let mut bytes = BytesMut::from(&kind[..]);
    bytes.extend_from_slice(&size.to_le_bytes());
    bytes
}

/// Invalid declarations must fail without consuming or reserving body storage.
fn rejects_header(bytes: BytesMut) {
    let mut codec = TcpCodec::new(
        DecodingOptions::default(),
        FrameSizeLimit::try_from(MAX_MESSAGE_SIZE).expect("valid native frame test limit"),
    );
    let mut bytes = bytes;
    let capacity = bytes.capacity();
    let length = bytes.len();
    let result = codec.decode(&mut bytes);
    assert!(
        result.is_err(),
        "invalid fixed header was accepted as incomplete: {result:?}"
    );
    assert_eq!(bytes.capacity(), capacity);
    assert_eq!(bytes.len(), length);
}

#[test]
fn declared_frame_size_is_checked_from_the_eighth_byte() -> Result<(), Box<dyn Error>> {
    for size in [u32::try_from(MAX_MESSAGE_SIZE + 1)?, u32::MAX] {
        rejects_header(header(b"MSGF", size));
    }
    Ok(())
}

#[test]
fn declared_frame_size_is_checked_before_waiting_for_body() -> Result<(), Box<dyn Error>> {
    let mut bytes = header(b"MSGF", u32::try_from(MAX_MESSAGE_SIZE + 1)?);
    bytes.extend_from_slice(&[0]);
    rejects_header(bytes);
    Ok(())
}

#[test]
fn undersized_headers_do_not_wait_for_payload() {
    for size in 0..8 {
        rejects_header(header(b"MSGF", size));
    }
}

#[test]
fn legal_fragmentation_and_coalesced_frames_keep_their_boundaries() -> Result<(), Box<dyn Error>> {
    let frame = AcknowledgeMessage::new(0, 8192, 8192, 327675, 5).encode_to_vec();
    let mut codec = TcpCodec::new(
        DecodingOptions::default(),
        FrameSizeLimit::try_from(frame.len())?,
    );
    let mut bytes = BytesMut::from(&frame[..8]);
    assert!(codec.decode(&mut bytes)?.is_none());
    bytes.extend_from_slice(&frame[8..]);
    bytes.extend_from_slice(&frame);
    for _ in 0..2 {
        assert!(matches!(
            codec.decode(&mut bytes)?,
            Some(Message::Acknowledge(_))
        ));
    }
    assert!(bytes.is_empty());
    Ok(())
}

#[test]
fn invalid_types_are_rejected_before_any_body_arrives() {
    for kind in [b"XYZF", b"ACKC", b"MSGZ"] {
        let mut bytes = header(kind, u32::MAX);
        bytes.extend_from_slice(&[0]);
        rejects_header(bytes);
    }
}

#[test]
fn finite_frame_admission_is_independent_of_unlimited_message_bodies() -> Result<(), Box<dyn Error>>
{
    let options = DecodingOptions {
        max_message_size: 0,
        ..Default::default()
    };
    let mut codec = TcpCodec::new(options, FrameSizeLimit::try_from(8192_usize)?);
    let mut bytes = header(b"MSGF", 8193);
    assert!(codec.decode(&mut bytes).is_err());
    Ok(())
}

#[test]
fn body_limits_exclude_wire_headers_and_security_envelopes() -> Result<(), Box<dyn Error>> {
    let channel = SecureChannel::new_no_certificate_store();
    let response: ResponseMessage = ReadResponse {
        response_header: Default::default(),
        results: Some(vec![DataValue::value_only(Variant::String(
            "x".repeat(9000).into(),
        ))]),
        diagnostic_infos: None,
    }
    .into();
    let mut chunks = Chunker::encode(
        SequenceNumberHandle::new(true),
        1,
        0,
        16384,
        &channel,
        &response,
    )?;
    assert_eq!(chunks.len(), 1);
    let chunk = chunks.pop().ok_or("missing native scalar frame")?;
    let body_length = chunk.chunk_info(&channel)?.body_length;
    assert!(chunk.data.len() > body_length);
    let options = DecodingOptions {
        max_message_size: body_length,
        ..Default::default()
    };
    let mut codec = TcpCodec::new(options, FrameSizeLimit::try_from(16384_usize)?);
    let mut bytes = BytesMut::from(chunk.data.as_slice());
    assert!(matches!(codec.decode(&mut bytes)?, Some(Message::Chunk(_))));
    assert!(bytes.is_empty());
    Ok(())
}

#[test]
fn negotiation_only_narrows_the_initial_receive_contract() -> Result<(), Box<dyn Error>> {
    for (initial, negotiated) in [(8192_usize, 16384_usize), (16384, 8192)] {
        let mut codec = TcpCodec::new(
            DecodingOptions::default(),
            FrameSizeLimit::try_from(initial)?,
        );
        codec.restrict_frame_size(FrameSizeLimit::try_from(negotiated)?);
        let mut bytes = header(b"MSGF", 8193);
        assert!(codec.decode(&mut bytes).is_err());
    }
    Ok(())
}
