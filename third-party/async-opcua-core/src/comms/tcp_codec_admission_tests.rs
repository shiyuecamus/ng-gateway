//! Fixed-header validation, actual receive allocation and cancellation must share one domain.

use super::{AcknowledgeMessage, FrameSizeLimit, Message, TcpCodec};
use crate::{
    comms::{
        chunker::Chunker,
        frame_buffer::FrameBuffer,
        frame_reader::FrameReader,
        received_chunk::ReceivedChunk,
        secure_channel::{Role, SecureChannel},
        sequence_number::SequenceNumberHandle,
    },
    ResponseMessage,
};
use futures_core::Stream;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    constants::MAX_MESSAGE_SIZE, DataValue, DecodingOptions, ReadResponse, SimpleBinaryEncodable,
    StatusCode, Variant,
};
use std::{
    error::Error,
    future::poll_fn,
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWriteExt, ReadBuf};

/// Build a complete fixed header independently of body availability.
fn header(kind: &[u8; 4], size: u32) -> [u8; 8] {
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(kind);
    bytes[4..].copy_from_slice(&size.to_le_bytes());
    bytes
}
/// Bind every owned receiver result to the caller-visible original byte domain.
fn codec(limit: usize, budget: &ByteBudget) -> Result<TcpCodec, Box<dyn Error>> {
    Ok(TcpCodec::new(
        DecodingOptions::default(),
        FrameSizeLimit::try_from(limit)?,
        budget.clone(),
    ))
}
/// Fixed validation consumes no body and never allocates an attacker-sized buffer.
fn rejects_header(bytes: [u8; 8]) {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
            .expect("test budget admission")
    };
    let codec = codec(MAX_MESSAGE_SIZE, &budget).expect("valid native frame fixture");
    assert!(codec.frame_size(&bytes).is_err());
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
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
    rejects_header(header(b"MSGF", u32::try_from(MAX_MESSAGE_SIZE + 1)?));
    Ok(())
}
#[test]
fn undersized_headers_do_not_wait_for_payload() {
    for size in 0..8 {
        rejects_header(header(b"MSGF", size));
    }
}
#[test]
fn invalid_types_are_rejected_before_any_body_arrives() {
    for kind in [b"XYZF", b"ACKC", b"MSGZ"] {
        rejects_header(header(kind, u32::MAX));
    }
}
#[test]
fn finite_frame_admission_is_independent_of_unlimited_message_bodies() -> Result<(), Box<dyn Error>>
{
    let root143 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root143.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let codec = TcpCodec::new(
        DecodingOptions {
            max_message_size: 0,
            ..Default::default()
        },
        FrameSizeLimit::try_from(8192_usize)?,
        budget.clone(),
    );
    assert_eq!(
        codec
            .frame_size(&header(b"MSGF", 8193))
            .expect_err("wire ceiling remains finite")
            .status(),
        StatusCode::BadTcpMessageTooLarge
    );
    Ok(())
}
#[test]
fn negotiation_only_narrows_the_initial_receive_contract() -> Result<(), Box<dyn Error>> {
    let root144 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root144.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    for (initial, negotiated) in [(8192_usize, 16384_usize), (16384, 8192)] {
        let mut codec = codec(initial, &budget)?;
        codec.restrict_frame_size(FrameSizeLimit::try_from(negotiated)?);
        assert!(codec.frame_size(&header(b"MSGF", 8193)).is_err());
    }
    Ok(())
}
/// Build a real admitted None channel in the reference producer's separate domain.
fn source_channel() -> Result<SecureChannel, StatusCode> {
    let mut channel = SecureChannel::new_no_certificate_store(Role::Server);
    channel.install_security_token(
        opcua_types::ChannelSecurityToken {
            channel_id: 1,
            token_id: 1,
            created_at: opcua_types::DateTime::now(),
            revised_lifetime: 600_000,
        },
        &opcua_types::ByteString::null(),
    )?;
    Ok(channel)
}

/// Produce actual native wire bytes in an independent reference-encoder domain.
fn native_wire_fixture() -> Result<Vec<u8>, Box<dyn Error>> {
    let channel = source_channel()?;
    let response: ResponseMessage = ReadResponse::default().into();
    let chunks = Chunker::encode(
        SequenceNumberHandle::new(true),
        1,
        0,
        8192,
        1,
        &channel,
        &response,
    )?;
    Ok(chunks
        .first()
        .ok_or("missing encoded reference frame")?
        .data
        .clone())
}
#[test]
fn native_receive_wire_zero_quota_refuses_owned_chunk_allocation() -> Result<(), Box<dyn Error>> {
    let bytes = native_wire_fixture()?;
    let root145 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root145.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let result = ReceivedChunk::from_bytes(bytes, &budget);
    assert!(
        matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(budget.used_bytes(), root145);
    Ok(())
}
#[test]
fn native_receive_wire_chunk_keeps_original_credit_after_decode_scope_retires(
) -> Result<(), Box<dyn Error>> {
    let bytes = native_wire_fixture()?;
    let root146 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root146.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let chunk = ReceivedChunk::from_bytes(bytes.clone(), &budget)?;
    assert_eq!(chunk.data, bytes);
    assert!(budget.used_bytes() >= bytes.len() + root146);
    drop(chunk);
    assert_eq!(budget.used_bytes(), root146);
    Ok(())
}
/// Count actual source bytes, including when the consumer rejects a declaration before body IO.
struct CountingRead {
    calls: usize,
    data: Vec<u8>,
    position: usize,
    read: Arc<AtomicUsize>,
}
impl AsyncRead for CountingRead {
    fn poll_read(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        this.calls += 1;
        let count = output.remaining().min(this.data.len() - this.position);
        output.put_slice(&this.data[this.position..this.position + count]);
        this.position += count;
        this.read.fetch_add(count, Ordering::AcqRel);
        Poll::Ready(Ok(()))
    }
}
#[tokio::test]
async fn native_receive_zero_remaining_quota_reads_only_fixed_header_and_rejects_before_body(
) -> Result<(), Box<dyn Error>> {
    let bytes = native_wire_fixture()?;
    let read = Arc::new(AtomicUsize::new(0));
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
            .expect("test budget admission")
    };
    let mut reader = FrameReader::new(
        CountingRead {
            calls: 0,
            data: bytes,
            position: 0,
            read: Arc::clone(&read),
        },
        codec(8192, &budget)?,
    );
    let result = poll_fn(|context| Pin::new(&mut reader).poll_next(context))
        .await
        .ok_or("missing admission result")?;
    assert!(
        matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(read.load(Ordering::Acquire), 8);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert!(poll_fn(|context| Pin::new(&mut reader).poll_next(context))
        .await
        .is_none());
    Ok(())
}
#[tokio::test]
async fn native_receive_partial_poll_cancellation_keeps_progress_and_quota_then_recovers(
) -> Result<(), Box<dyn Error>> {
    let bytes = native_wire_fixture()?;
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let (mut writer, socket) = tokio::io::duplex(8192);
    writer.write_all(&bytes[..20]).await?;
    let mut reader = FrameReader::new(socket, codec(8192, &budget)?);
    poll_fn(|context| {
        assert!(Pin::new(&mut reader).poll_next(context).is_pending());
        Poll::Ready(())
    })
    .await;
    assert_eq!(
        budget.used_bytes(),
        bytes.len() + 8 + ByteBudget::control_bytes().expect("root layout")
    );
    writer.write_all(&bytes[20..]).await?;
    let result = poll_fn(|context| Pin::new(&mut reader).poll_next(context))
        .await
        .ok_or("missing complete frame")??;
    let Message::Chunk(chunk) = result else {
        return Err("fixture changed frame kind".into());
    };
    assert_eq!(chunk.data, bytes);
    drop(reader);
    assert_eq!(
        budget.used_bytes(),
        bytes.len() + 8 + ByteBudget::control_bytes().expect("root layout")
    );
    drop(chunk);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
#[tokio::test]
async fn legal_fragmentation_and_coalesced_frames_keep_their_boundaries(
) -> Result<(), Box<dyn Error>> {
    let frame = AcknowledgeMessage::new(0, 8192, 8192, 327675, 5).encode_to_vec();
    let mut bytes = frame.clone();
    bytes.extend_from_slice(&frame);
    let read = Arc::new(AtomicUsize::new(0));
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let mut reader = FrameReader::new(
        CountingRead {
            calls: 0,
            data: bytes,
            position: 0,
            read,
        },
        codec(frame.len(), &budget)?,
    );
    for _ in 0..2 {
        assert!(matches!(
            poll_fn(|context| Pin::new(&mut reader).poll_next(context)).await,
            Some(Ok(Message::Acknowledge(_)))
        ));
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    assert!(poll_fn(|context| Pin::new(&mut reader).poll_next(context))
        .await
        .is_none());
    Ok(())
}
#[test]
fn body_limits_exclude_wire_headers_and_security_envelopes() -> Result<(), Box<dyn Error>> {
    let channel = source_channel()?;
    let response: ResponseMessage = ReadResponse {
        response_header: Default::default(),
        results: Some(vec![DataValue::value_only(Variant::String(
            "x".repeat(9000).into(),
        ))]),
        diagnostic_infos: None,
    }
    .into();
    let chunks = Chunker::encode(
        SequenceNumberHandle::new(true),
        1,
        0,
        16384,
        1,
        &channel,
        &response,
    )?;
    let chunk = chunks.first().ok_or("missing reference scalar frame")?;
    let body_length = chunk.chunk_info(&channel)?.body_length;
    assert!(chunk.data.len() > body_length);
    let root147 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root147.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let codec = TcpCodec::new(
        DecodingOptions {
            max_message_size: body_length,
            ..Default::default()
        },
        FrameSizeLimit::try_from(16384_usize)?,
        budget.clone(),
    );
    let message = codec.decode_frame(FrameBuffer::from_bytes(chunk.data.clone(), &budget)?)?;
    assert!(matches!(message, Message::Chunk(_)));
    drop(message);
    assert_eq!(budget.used_bytes(), root147);
    Ok(())
}

#[test]
fn native_receive_control_frames_cannot_advertise_intermediate_or_abort_flags(
) -> Result<(), Box<dyn Error>> {
    let root148 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root148.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let codec = codec(8192, &budget)?;
    for kind in [b"OPNC", b"OPNA", b"CLOC", b"CLOA"] {
        assert_eq!(
            codec
                .frame_size(&header(kind, 8192))
                .expect_err("control frame must be final")
                .status(),
            StatusCode::BadDecodingError
        );
    }
    assert_eq!(budget.used_bytes(), root148);
    Ok(())
}

#[tokio::test]
async fn native_receive_truncated_body_and_reader_retirement_return_actual_credit(
) -> Result<(), Box<dyn Error>> {
    let mut bytes = native_wire_fixture()?;
    bytes.truncate(20);
    let read = Arc::new(AtomicUsize::new(0));
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let mut reader = FrameReader::new(
        CountingRead {
            calls: 0,
            data: bytes,
            position: 0,
            read,
        },
        codec(8192, &budget)?,
    );
    let result = poll_fn(|context| Pin::new(&mut reader).poll_next(context))
        .await
        .ok_or("missing truncated frame status")?;
    assert!(matches!(result, Err(error) if error.status() == StatusCode::BadConnectionClosed));
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert!(poll_fn(|context| Pin::new(&mut reader).poll_next(context))
        .await
        .is_none());
    Ok(())
}

#[tokio::test]
async fn native_receive_tightened_contract_rejects_partial_frame_before_reading_more_body(
) -> Result<(), Box<dyn Error>> {
    let bytes = native_wire_fixture()?;
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let (mut writer, socket) = tokio::io::duplex(8192);
    writer.write_all(&bytes[..20]).await?;
    let mut reader = FrameReader::new(socket, codec(8192, &budget)?);
    poll_fn(|context| {
        assert!(Pin::new(&mut reader).poll_next(context).is_pending());
        Poll::Ready(())
    })
    .await;
    assert_eq!(
        budget.used_bytes(),
        bytes.len() + 8 + ByteBudget::control_bytes().expect("root layout")
    );
    reader
        .codec_mut()
        .restrict_frame_size(FrameSizeLimit::try_from(8_usize)?);
    let result = poll_fn(|context| Pin::new(&mut reader).poll_next(context))
        .await
        .ok_or("missing narrowed contract result")?;
    assert!(matches!(result, Err(error) if error.status() == StatusCode::BadTcpMessageTooLarge));
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn native_receive_fragment_and_typed_result_owners_retire_independently(
) -> Result<(), Box<dyn Error>> {
    let source = source_channel()?;
    let root149 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root149.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let target = source_channel()?;
    *target.context_arc().write() = opcua_types::ContextOwned::new_default(
        opcua_types::namespaces::NamespaceMap::new(budget.clone()),
        Default::default(),
    );
    let response: ResponseMessage = ReadResponse {
        response_header: Default::default(),
        results: Some(vec![DataValue::value_only(Variant::String(
            "x".repeat(10000).into(),
        ))]),
        diagnostic_infos: None,
    }
    .into();
    let encoded = Chunker::encode(
        SequenceNumberHandle::new(true),
        1,
        0,
        8192,
        3,
        &source,
        &response,
    )?;
    assert_eq!(encoded.len(), 2);
    let mut received = crate::comms::received_chunks::ReceivedChunks::new(&budget);
    for chunk in &encoded {
        received.push(ReceivedChunk::from_bytes(chunk.data.clone(), &budget)?)?;
    }
    assert!(budget.used_bytes() > 10000 + root149);
    let decoded = Chunker::decode::<ResponseMessage>(received.iter(), &target, None)?;
    assert_eq!(decoded.as_ref(), &response);
    let combined = budget.used_bytes();
    drop(received);
    assert!(budget.used_bytes() < combined);
    assert!(
        budget.used_bytes() >= 10000 + root149,
        "typed result lost credit when its raw fragments retired"
    );
    drop(decoded);
    assert_eq!(budget.used_bytes(), root149);
    Ok(())
}

#[test]
fn native_receive_fragment_slot_refusal_drops_unretained_frame_and_recovers(
) -> Result<(), Box<dyn Error>> {
    let bytes = native_wire_fixture()?;
    let root150 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root150.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let chunk = ReceivedChunk::from_bytes(bytes.clone(), &budget)?;
    let frame_bytes = budget.used_bytes();
    let full = budget
        .reserve(budget.limit() - frame_bytes)
        .ok_or("fill receive quota")?;
    let mut received = crate::comms::received_chunks::ReceivedChunks::new(&budget);
    assert_eq!(
        received
            .push(chunk)
            .expect_err("full quota must refuse fragment slots")
            .status(),
        StatusCode::BadEncodingLimitsExceeded
    );
    assert!(received.is_empty());
    assert_eq!(budget.used_bytes(), budget.limit() - frame_bytes + root150);
    drop(full);
    assert_eq!(budget.used_bytes(), root150);
    received.push(ReceivedChunk::from_bytes(bytes, &budget)?)?;
    assert_eq!(received.len(), 1);
    drop(received);
    assert_eq!(budget.used_bytes(), root150);
    Ok(())
}

/// Continuous complete frames reuse only the next fixed header, with no payload read-ahead.
#[tokio::test]
async fn native_receive_lookahead_continuous_frames_need_one_body_read_each(
) -> Result<(), Box<dyn Error>> {
    let frame = native_wire_fixture()?;
    let wire = frame.repeat(3);
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let mut reader = FrameReader::new(
        CountingRead {
            calls: 0,
            data: wire,
            position: 0,
            read: Arc::new(AtomicUsize::new(0)),
        },
        codec(8192, &budget)?,
    );
    for index in 0..3 {
        let message = poll_fn(|cx| Pin::new(&mut reader).poll_next(cx))
            .await
            .ok_or("missing coalesced frame")??;
        let Message::Chunk(chunk) = message else {
            return Err("wrong frame kind".into());
        };
        assert_eq!(chunk.data, frame);
        assert_eq!(
            budget.used_bytes(),
            chunk.data.capacity() + ByteBudget::control_bytes().expect("root layout")
        );
        assert!(reader.get_ref().position <= (index + 1) * frame.len() + 8);
        drop(chunk);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    assert_eq!(
        reader.get_ref().calls,
        4,
        "one initial header and three complete body reads"
    );
    Ok(())
}

/// Optional fixed-header space cannot reject a legal frame that exactly fits the remaining quota.
#[tokio::test]
async fn native_receive_lookahead_exact_frame_quota_remains_usable() -> Result<(), Box<dyn Error>> {
    let frame = native_wire_fixture()?;
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(frame.len()).expect("test quota total"))
            .expect("test budget admission")
    };
    let mut reader = FrameReader::new(
        CountingRead {
            calls: 0,
            data: frame.clone(),
            position: 0,
            read: Arc::new(AtomicUsize::new(0)),
        },
        codec(8192, &budget)?,
    );
    let message = poll_fn(|cx| Pin::new(&mut reader).poll_next(cx))
        .await
        .ok_or("missing exactly admitted frame")??;
    let Message::Chunk(chunk) = message else {
        return Err("wrong frame kind".into());
    };
    assert_eq!(chunk.data, frame);
    assert_eq!(chunk.data.capacity(), frame.len());
    assert_eq!(
        budget.used_bytes(),
        frame.len() + ByteBudget::control_bytes().expect("root layout")
    );
    drop(reader);
    assert_eq!(
        budget.used_bytes(),
        frame.len() + ByteBudget::control_bytes().expect("root layout")
    );
    drop(chunk);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// A prefetched partial next header survives the previous frame and reports truncated EOF.
#[tokio::test]
async fn native_receive_lookahead_partial_next_header_keeps_eof_boundary(
) -> Result<(), Box<dyn Error>> {
    let frame = native_wire_fixture()?;
    let mut wire = frame.clone();
    wire.extend_from_slice(&frame[..3]);
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let mut reader = FrameReader::new(
        CountingRead {
            calls: 0,
            data: wire,
            position: 0,
            read: Arc::new(AtomicUsize::new(0)),
        },
        codec(8192, &budget)?,
    );
    let message = poll_fn(|cx| Pin::new(&mut reader).poll_next(cx))
        .await
        .ok_or("missing first frame")??;
    let Message::Chunk(chunk) = message else {
        return Err("wrong frame kind".into());
    };
    assert_eq!(chunk.data, frame);
    assert_eq!(reader.get_ref().position, frame.len() + 3);
    let error = poll_fn(|cx| Pin::new(&mut reader).poll_next(cx))
        .await
        .ok_or("missing truncated-header result")?
        .expect_err("partial next header must not disappear");
    assert_eq!(error.status(), StatusCode::BadConnectionClosed);
    assert_eq!(
        budget.used_bytes(),
        chunk.data.capacity() + ByteBudget::control_bytes().expect("root layout")
    );
    drop(reader);
    drop(chunk);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// A prefetched next header never authorizes its body while an earlier frame consumes the domain.
#[tokio::test]
async fn native_receive_lookahead_next_body_requires_its_own_admission(
) -> Result<(), Box<dyn Error>> {
    let frame = native_wire_fixture()?;
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(frame.len() + 8).expect("test quota total"))
            .expect("test budget admission")
    };
    let mut reader = FrameReader::new(
        CountingRead {
            calls: 0,
            data: frame.repeat(2),
            position: 0,
            read: Arc::new(AtomicUsize::new(0)),
        },
        codec(8192, &budget)?,
    );
    let message = poll_fn(|cx| Pin::new(&mut reader).poll_next(cx))
        .await
        .ok_or("missing first frame")??;
    let Message::Chunk(chunk) = message else {
        return Err("wrong frame kind".into());
    };
    let error = poll_fn(|cx| Pin::new(&mut reader).poll_next(cx))
        .await
        .ok_or("missing admission refusal")?
        .expect_err("second body has no quota");
    assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
    assert_eq!(reader.get_ref().position, frame.len() + 8);
    assert_eq!(
        budget.used_bytes(),
        chunk.data.capacity() + ByteBudget::control_bytes().expect("root layout")
    );
    drop(reader);
    drop(chunk);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// A complete frame is delivered immediately even when its peer keeps the connection idle.
#[tokio::test]
async fn native_receive_lookahead_does_not_wait_for_a_following_frame() -> Result<(), Box<dyn Error>>
{
    let frame = native_wire_fixture()?;
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let (mut writer, socket) = tokio::io::duplex(8192);
    writer.write_all(&frame).await?;
    let mut reader = FrameReader::new(socket, codec(8192, &budget)?);
    let message = poll_fn(|cx| {
        let result = Pin::new(&mut reader).poll_next(cx);
        assert!(
            result.is_ready(),
            "an idle next header must not delay this frame"
        );
        result
    })
    .await
    .ok_or("missing complete idle-peer frame")??;
    let Message::Chunk(chunk) = message else {
        return Err("wrong frame kind".into());
    };
    assert_eq!(chunk.data, frame);
    drop(reader);
    drop(chunk);
    drop(writer);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Negotiation still validates a complete prefetched header before any corresponding body read.
#[tokio::test]
async fn native_receive_lookahead_tightening_rejects_next_body_before_io(
) -> Result<(), Box<dyn Error>> {
    let frame = native_wire_fixture()?;
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let mut reader = FrameReader::new(
        CountingRead {
            calls: 0,
            data: frame.repeat(2),
            position: 0,
            read: Arc::new(AtomicUsize::new(0)),
        },
        codec(8192, &budget)?,
    );
    let message = poll_fn(|cx| Pin::new(&mut reader).poll_next(cx))
        .await
        .ok_or("missing first frame")??;
    drop(message);
    reader
        .codec_mut()
        .restrict_frame_size(FrameSizeLimit::try_from(8_usize)?);
    let error = poll_fn(|cx| Pin::new(&mut reader).poll_next(cx))
        .await
        .ok_or("missing narrowed contract result")?
        .expect_err("next frame exceeds tightened ceiling");
    assert_eq!(error.status(), StatusCode::BadTcpMessageTooLarge);
    assert_eq!(reader.get_ref().position, frame.len() + 8);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
