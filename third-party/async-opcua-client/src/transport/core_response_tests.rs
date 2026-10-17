//! Receive ownership regressions through the native chunk encoder and transport.

use super::*;
use crate::transport::admission::{ReplySender, RequestResponse, RequestSend};
use arc_swap::ArcSwap;
use opcua_core::{
    comms::{
        buffer::SendBuffer,
        secure_channel::{Role, SecureChannel},
    },
    sync::RwLock,
};
use opcua_crypto::CertificateStore;
use opcua_types::{
    ChannelSecurityToken, DataValue, DateTime, NodeId, OpenSecureChannelRequest,
    OpenSecureChannelResponse, ReadRequest, ReadResponse, ResponseHeader, Variant,
};
use std::{path::Path, time::Duration};
use tokio::sync::oneshot;

/// The sole observer of a native transport response.
type Response = oneshot::Receiver<RequestResponse>;

/// Construct the real transport state with finite incoming message limits.
fn fixture(max_chunks: usize, max_body_bytes: usize) -> (TransportState, RequestSend) {
    let secure = Arc::new(RwLock::new(SecureChannel::new(
        Arc::new(RwLock::new(CertificateStore::new(Path::new(
            "unused-response-test-pki",
        )))),
        Role::Client,
        Default::default(),
    )));
    let mut options = secure.read().decoding_options();
    options.max_message_size = max_body_bytes;
    secure.write().set_decoding_options(options);
    let channel = Arc::new(SecureChannelState::new(
        false,
        secure,
        Arc::new(ArcSwap::from_pointee(NodeId::null())),
    ));
    let (send, recv) = RequestSend::new(
        RequestSend::DEFAULT_SERVICE_LIMIT,
        crate::services::subscriptions::PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
    )
    .expect("valid native admission test limits");
    (
        TransportState::new(
            channel,
            recv,
            &super::TransportConfiguration {
                send_buffer_size: 8192,
                recv_buffer_size: 8192,
                max_chunk_count: max_chunks,
                max_message_size: max_body_bytes,
                max_pending_service_requests: RequestSend::DEFAULT_SERVICE_LIMIT,
                max_pending_publish_requests:
                    crate::services::subscriptions::PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
            },
        ),
        send,
    )
}

/// Assign a transport RequestId using the same outgoing queue as live services.
async fn enqueue(
    state: &mut TransportState,
    sender: &RequestSend,
    request: impl Into<RequestMessage>,
) -> anyhow::Result<(u32, Response)> {
    let (callback, response) = oneshot::channel();
    let request = request.into();
    let admission = sender.admit(&request)?;
    sender.enqueue(OutgoingMessage {
        request,
        callback: Some(ReplySender::new(callback, Arc::clone(&admission))),
        deadline: Instant::now() + Duration::from_secs(10),
        admission,
    })?;
    let request = state
        .wait_for_outgoing_message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("request was not admitted"))?;
    Ok((request.request_id, response))
}

/// Produce an owned scalar response with a precisely sized string payload.
fn read_response(size: usize) -> ResponseMessage {
    ReadResponse {
        response_header: ResponseHeader::default(),
        results: Some(vec![DataValue::value_only(Variant::String(
            "x".repeat(size).into(),
        ))]),
        diagnostic_infos: None,
    }
    .into()
}

/// Encode native chunks and advance the peer sequence across messages.
fn chunks(
    state: &TransportState,
    sequence: &mut SequenceNumberHandle,
    id: u32,
    response: &ResponseMessage,
) -> anyhow::Result<Vec<MessageChunk>> {
    let channel = state.channel_state.secure_channel().read();
    let chunks = Chunker::encode(sequence.clone(), id, 0, 8192, &channel, response)?;
    sequence.increment(u32::try_from(chunks.len())?);
    Ok(chunks)
}

#[tokio::test]
async fn final_chunk_counts_toward_the_complete_response_limit() -> anyhow::Result<()> {
    let (mut state, send) = fixture(1, 327675);
    let (id, response) = enqueue(&mut state, &send, ReadRequest::default()).await?;
    let mut sequence = SequenceNumberHandle::new(true);
    let pieces = chunks(&state, &mut sequence, id, &read_response(9000))?;
    assert_eq!(pieces.len(), 2);
    for piece in pieces {
        state.handle_incoming_message(Message::Chunk(piece))?;
    }
    assert!(
        matches!(
            response.await?.result,
            Err(StatusCode::BadEncodingLimitsExceeded)
        ),
        "the final chunk bypassed the negotiated count limit"
    );
    Ok(())
}

#[tokio::test]
async fn aggregate_body_limit_is_not_a_per_chunk_limit() -> anyhow::Result<()> {
    let (mut state, send) = fixture(5, 8192);
    let (id, response) = enqueue(&mut state, &send, ReadRequest::default()).await?;
    let mut sequence = SequenceNumberHandle::new(true);
    let pieces = chunks(&state, &mut sequence, id, &read_response(9000))?;
    assert_eq!(pieces.len(), 2);
    assert!(pieces.iter().all(|piece| piece.data.len() <= 8192));
    for piece in pieces {
        state.handle_incoming_message(Message::Chunk(piece))?;
    }
    assert!(
        matches!(
            response.await?.result,
            Err(StatusCode::BadEncodingLimitsExceeded)
        ),
        "individually legal chunks bypassed the complete-message body limit"
    );
    Ok(())
}

#[tokio::test]
async fn abandoned_service_replies_drop_partial_ownership_before_payload_decode(
) -> anyhow::Result<()> {
    for expire in [false, true] {
        let (mut state, send) = fixture(5, 327675);
        let (id, response) = enqueue(&mut state, &send, ReadRequest::default()).await?;
        let mut sequence = SequenceNumberHandle::new(true);
        let mut pieces = chunks(&state, &mut sequence, id, &read_response(9000))?;
        let mut final_piece = pieces
            .pop()
            .ok_or_else(|| anyhow::anyhow!("missing final chunk"))?;
        for piece in pieces {
            state.handle_incoming_message(Message::Chunk(piece))?;
        }
        let offset = final_piece
            .chunk_info(&state.channel_state.secure_channel().read())?
            .body_offset;
        final_piece.data[offset..].fill(0xff); // Valid None-profile chunk envelope with an invalid UTF-8 body.
        let response = if expire {
            state
                .message_states
                .get_mut(&id)
                .ok_or_else(|| anyhow::anyhow!("partial response was lost"))?
                .deadline = Instant::now() - Duration::from_secs(1);
            Some(response)
        } else {
            drop(response);
            None
        };
        state.handle_incoming_message(Message::Chunk(final_piece))?;
        assert!(!state.message_states.contains_key(&id));
        if let Some(response) = response {
            assert!(matches!(
                response.await?.result,
                Err(StatusCode::BadTimeout)
            ));
        }
        // Discarding a late service body must still consume its authenticated sequence numbers.
        let (next_id, next_response) = enqueue(&mut state, &send, ReadRequest::default()).await?;
        let expected = read_response(3);
        for piece in chunks(&state, &mut sequence, next_id, &expected)? {
            state.handle_incoming_message(Message::Chunk(piece))?;
        }
        assert_eq!(next_response.await?.result?, expected);
    }
    Ok(())
}

#[tokio::test]
async fn cancelled_security_token_owner_still_updates_native_keys() -> anyhow::Result<()> {
    let (mut state, send) = fixture(5, 327675);
    let (id, response) = enqueue(&mut state, &send, OpenSecureChannelRequest::default()).await?;
    drop(response);
    let expected: ResponseMessage = OpenSecureChannelResponse {
        response_header: ResponseHeader::default(),
        server_protocol_version: 0,
        security_token: ChannelSecurityToken {
            channel_id: 7,
            token_id: 23,
            created_at: DateTime::now(),
            revised_lifetime: 60000,
        },
        server_nonce: Default::default(),
    }
    .into();
    let mut sequence = SequenceNumberHandle::new(true);
    for piece in chunks(&state, &mut sequence, id, &expected)? {
        state.handle_incoming_message(Message::Chunk(piece))?;
    }
    let secure = state.channel_state.secure_channel().read();
    assert_eq!(secure.secure_channel_id(), 7);
    assert_eq!(secure.token_id(), 23);
    Ok(())
}

#[tokio::test]
async fn legitimate_sequence_wrap_preserves_the_original_chunk_body_order() -> anyhow::Result<()> {
    let (mut state, send) = fixture(5, 327675);
    let (id, response) = enqueue(&mut state, &send, ReadRequest::default()).await?;
    let mut sequence = SequenceNumberHandle::new(true);
    sequence.set(sequence.max_value());
    state.sequence_numbers.set(sequence.max_value());
    let expected = read_response(9000);
    let pieces = chunks(&state, &mut sequence, id, &expected)?;
    assert_eq!(pieces.len(), 2);
    for piece in pieces {
        state.handle_incoming_message(Message::Chunk(piece))?;
    }
    assert_eq!(response.await?.result?, expected);
    Ok(())
}

#[tokio::test]
async fn a_service_request_cannot_own_a_security_token_update() -> anyhow::Result<()> {
    let (mut state, send) = fixture(5, 327675);
    let (id, _response) = enqueue(&mut state, &send, ReadRequest::default()).await?;
    let message: ResponseMessage = OpenSecureChannelResponse {
        response_header: ResponseHeader::default(),
        server_protocol_version: 0,
        security_token: ChannelSecurityToken {
            channel_id: 7,
            token_id: 23,
            created_at: DateTime::now(),
            revised_lifetime: 60000,
        },
        server_nonce: Default::default(),
    }
    .into();
    let mut sequence = SequenceNumberHandle::new(true);
    let mut pieces = chunks(&state, &mut sequence, id, &message)?;
    assert_eq!(pieces.len(), 1);
    let chunk = pieces
        .pop()
        .ok_or_else(|| anyhow::anyhow!("missing token reply"))?;
    assert!(matches!(
        state.handle_incoming_message(Message::Chunk(chunk)),
        Err(StatusCode::BadUnknownResponse)
    ));
    let secure = state.channel_state.secure_channel().read();
    assert_eq!(secure.secure_channel_id(), 0);
    assert_eq!(secure.token_id(), 0);
    Ok(())
}

#[tokio::test]
async fn common_response_handle_is_validated_before_callback_or_token_update() -> anyhow::Result<()>
{
    for security_token in [false, true] {
        let (mut state, send) = fixture(5, 327675);
        let request: RequestMessage = if security_token {
            OpenSecureChannelRequest::default().into()
        } else {
            ReadRequest::default().into()
        };
        let (id, response) = enqueue(&mut state, &send, request).await?;
        let header = ResponseHeader {
            request_handle: 99,
            ..Default::default()
        };
        let message: ResponseMessage = if security_token {
            OpenSecureChannelResponse {
                response_header: header,
                server_protocol_version: 0,
                security_token: ChannelSecurityToken {
                    channel_id: 7,
                    token_id: 23,
                    created_at: DateTime::now(),
                    revised_lifetime: 60000,
                },
                server_nonce: Default::default(),
            }
            .into()
        } else {
            ReadResponse {
                response_header: header,
                results: None,
                diagnostic_infos: None,
            }
            .into()
        };
        let mut sequence = SequenceNumberHandle::new(true);
        let mut pieces = chunks(&state, &mut sequence, id, &message)?;
        assert_eq!(pieces.len(), 1);
        let chunk = pieces
            .pop()
            .ok_or_else(|| anyhow::anyhow!("missing correlated reply"))?;
        assert!(matches!(
            state.handle_incoming_message(Message::Chunk(chunk)),
            Err(StatusCode::BadUnknownResponse)
        ));
        assert!(matches!(
            response.await?.result,
            Err(StatusCode::BadUnknownResponse)
        ));
        let secure = state.channel_state.secure_channel().read();
        assert_eq!(secure.secure_channel_id(), 0);
        assert_eq!(secure.token_id(), 0);
    }
    Ok(())
}

#[tokio::test]
async fn cancelled_inflight_observer_keeps_admission_until_native_state_is_retired(
) -> anyhow::Result<()> {
    let (mut state, _old_sender) = fixture(5, 327675);
    let (sender, receive) =
        RequestSend::new(std::num::NonZeroUsize::MIN, std::num::NonZeroUsize::MIN)?;
    state.outgoing_recv = receive;
    let (id, response) = enqueue(&mut state, &sender, ReadRequest::default()).await?;
    drop(response);
    let another: RequestMessage = ReadRequest::default().into();
    assert!(matches!(
        sender.admit(&another),
        Err(StatusCode::BadTcpNotEnoughResources)
    ));
    state.message_send_failed(id, StatusCode::BadRequestCancelledByClient);
    assert!(sender.admit(&another).is_ok());
    Ok(())
}

#[tokio::test]
async fn published_response_keeps_admission_until_the_observer_accepts_it() -> anyhow::Result<()> {
    let (mut state, _old_sender) = fixture(5, 327675);
    let (sender, receive) =
        RequestSend::new(std::num::NonZeroUsize::MIN, std::num::NonZeroUsize::MIN)?;
    state.outgoing_recv = receive;
    let (id, response) = enqueue(&mut state, &sender, ReadRequest::default()).await?;
    let mut sequence = SequenceNumberHandle::new(true);
    for chunk in chunks(&state, &mut sequence, id, &read_response(1))? {
        state.handle_incoming_message(Message::Chunk(chunk))?;
    }
    assert!(state.message_states.is_empty());
    let another: RequestMessage = ReadRequest::default().into();
    assert!(matches!(
        sender.admit(&another),
        Err(StatusCode::BadTcpNotEnoughResources)
    ));
    let reply = response.await?;
    assert!(matches!(
        sender.admit(&another),
        Err(StatusCode::BadTcpNotEnoughResources)
    ));
    drop(reply);
    assert!(sender.admit(&another).is_ok());
    Ok(())
}

#[test]
fn maintenance_capacity_survives_full_service_and_publish_lanes() -> anyhow::Result<()> {
    let (sender, _receiver) =
        RequestSend::new(std::num::NonZeroUsize::MIN, std::num::NonZeroUsize::MIN)?;
    let service = sender.admit(&ReadRequest::default().into())?;
    let publish = sender.admit(&opcua_types::PublishRequest::default().into())?;
    let renewal = sender.admit(&OpenSecureChannelRequest::default().into())?;
    let close = sender.admit(&opcua_types::CloseSecureChannelRequest::default().into())?;
    assert!(matches!(
        sender.admit(&ReadRequest::default().into()),
        Err(StatusCode::BadTcpNotEnoughResources)
    ));
    assert!(matches!(
        sender.admit(&opcua_types::PublishRequest::default().into()),
        Err(StatusCode::BadTcpNotEnoughResources)
    ));
    assert!(matches!(
        sender.admit(&OpenSecureChannelRequest::default().into()),
        Err(StatusCode::BadTcpNotEnoughResources)
    ));
    drop(renewal);
    assert!(sender
        .admit(&OpenSecureChannelRequest::default().into())
        .is_ok());
    drop((service, publish, close));
    Ok(())
}

#[tokio::test]
async fn native_request_ids_belong_to_pending_owner_across_encoder_replacement(
) -> anyhow::Result<()> {
    let (mut state, sender) = fixture(5, 32768);
    let mut replies = Vec::new();
    for size in [3, 5] {
        let request: RequestMessage = ReadRequest::default().into();
        let admission = sender.admit(&request)?;
        let (callback, reply) = oneshot::channel();
        sender.enqueue(OutgoingMessage {
            request,
            callback: Some(ReplySender::new(callback, Arc::clone(&admission))),
            deadline: Instant::now() + Duration::from_secs(10),
            admission,
        })?;
        let AdmittedRequest {
            request,
            request_id,
            admission,
            ..
        } = state
            .wait_for_outgoing_message()
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing admitted request"))?;
        let mut encoder = SendBuffer::new(8192, 32768, 5, true);
        {
            let channel = state.channel_state.secure_channel().read();
            encoder.write(request_id, request, &channel)?;
        }
        while encoder.should_encode_chunks() || encoder.can_read() {
            if encoder.should_encode_chunks() {
                let channel = state.channel_state.secure_channel().read();
                encoder.encode_next_chunk(&channel)?;
            }
            if encoder.can_read() {
                encoder.read_into_async(&mut tokio::io::sink()).await?;
            }
        }
        drop(encoder);
        drop(admission);
        replies.push((request_id, size, reply));
    }
    assert_ne!(
        replies[0].0, replies[1].0,
        "encoder replacement reused an outstanding association RequestId"
    );
    assert_eq!(state.message_states.len(), 2);
    let mut sequence = SequenceNumberHandle::new(true);
    for (id, size, reply) in replies {
        for chunk in chunks(&state, &mut sequence, id, &read_response(size))? {
            state.handle_incoming_message(Message::Chunk(chunk))?;
        }
        let ResponseMessage::Read(response) = reply.await?.result? else {
            anyhow::bail!("wrong native response type");
        };
        assert_eq!(
            response
                .results
                .and_then(|values| values.into_iter().next())
                .and_then(|value| value.value),
            Some(Variant::String("x".repeat(size).into()))
        );
    }
    Ok(())
}

#[tokio::test]
async fn request_id_exhaustion_and_collision_retire_without_displacing_an_inflight_owner(
) -> anyhow::Result<()> {
    for collision in [false, true] {
        let (mut state, sender) = fixture(5, 32768);
        if !collision {
            state.next_request_id = std::num::NonZeroU32::new(u32::MAX);
        }
        let (first_id, mut first_reply) =
            enqueue(&mut state, &sender, ReadRequest::default()).await?;
        if collision {
            state.next_request_id = std::num::NonZeroU32::new(first_id);
        } else {
            assert_eq!(first_id, u32::MAX);
            assert!(state.next_request_id.is_none());
        }
        let request: RequestMessage = ReadRequest::default().into();
        let admission = sender.admit(&request)?;
        let (callback, reply) = oneshot::channel();
        sender.enqueue(OutgoingMessage {
            request,
            callback: Some(ReplySender::new(callback, Arc::clone(&admission))),
            deadline: Instant::now() + Duration::from_secs(10),
            admission,
        })?;
        let expected = if collision {
            StatusCode::BadInvalidState
        } else {
            StatusCode::BadTcpNotEnoughResources
        };
        assert!(
            matches!(state.wait_for_outgoing_message().await, Err(status) if status == expected)
        );
        assert_eq!(state.message_states.len(), 1);
        assert!(state.message_states.contains_key(&first_id));
        assert!(matches!(
            first_reply.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(matches!(reply.await?.result, Err(status) if status == expected));
        assert_eq!(state.close(expected).await, expected);
        assert!(matches!(first_reply.await?.result, Err(status) if status == expected));
    }
    Ok(())
}

#[test]
fn pending_capacity_cannot_exceed_the_association_identifier_space() -> anyhow::Result<()> {
    let limit = std::num::NonZeroUsize::new(u32::MAX as usize)
        .ok_or_else(|| anyhow::anyhow!("nonzero identifier space"))?;
    assert!(matches!(
        RequestSend::new(limit, std::num::NonZeroUsize::MIN),
        Err(StatusCode::BadOutOfRange)
    ));
    Ok(())
}
