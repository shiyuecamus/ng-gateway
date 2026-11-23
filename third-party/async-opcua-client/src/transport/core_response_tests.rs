//! Receive ownership regressions through the native chunk encoder and transport.

use super::*;
use crate::transport::admission::{
    reply::{ReplyReceiver, ReplySender},
    ReceiveError, RequestSend,
};
use opcua_core::{
    comms::{
        buffer::SendBuffer,
        secure_channel::{Role, SecureChannel},
    },
    sync::RwLock,
    RequestMessage,
};
use opcua_crypto::CertificateStore;
use opcua_types::{
    ChannelSecurityToken, ContextOwned, DataValue, DateTime, OpenSecureChannelRequest,
    OpenSecureChannelResponse, ReadRequest, ReadResponse, ResponseHeader, Variant,
};
use std::{path::Path, time::Duration};

/// Pending renewal cannot assign the next transport identifier or prepare its wire header.
#[tokio::test]
async fn renewal_response_gates_new_encoding_and_preserves_the_original_request_queue(
) -> anyhow::Result<()> {
    let (mut state, sender) = fixture(5, 65536);
    let (renewal_id, renewal_reply) = enqueue(
        &mut state,
        &sender,
        OpenSecureChannelRequest {
            request_type: opcua_types::SecurityTokenRequestType::Renew,
            ..Default::default()
        },
    )
    .await?;
    let read: RequestMessage = ReadRequest::default().into();
    let admission = sender.admit(&read)?;
    let request =
        opcua_core::messages::body::MessageBody::new(&read, &sender.encoding_context.read())?;
    let (callback, read_reply) = ReplySender::new(admission.clone())?;
    sender.enqueue(OutgoingMessage {
        request,
        callback: Some(callback),
        deadline: Instant::now() + Duration::from_secs(10),
        admission,
    })?;
    let next_id = state.next_request_id;
    {
        let pending = state.wait_for_outgoing_message();
        tokio::pin!(pending);
        assert!(futures::poll!(pending.as_mut()).is_pending());
    }
    assert_eq!(
        state.next_request_id, next_id,
        "pending OPN must not assign a later message identifier"
    );
    let response: ResponseMessage = OpenSecureChannelResponse {
        response_header: ResponseHeader::default(),
        server_protocol_version: 0,
        security_token: ChannelSecurityToken {
            channel_id: 1,
            token_id: 2,
            created_at: DateTime::now(),
            revised_lifetime: 60000,
        },
        server_nonce: Default::default(),
    }
    .into();
    let mut sequence = SequenceNumberHandle::new(true);
    for chunk in chunks(&state, &mut sequence, renewal_id, &response)? {
        state.handle_incoming_message(Message::Chunk(chunk))?;
    }
    assert!(renewal_reply.await?.result.is_ok());
    let AdmittedRequest {
        request,
        request_id,
        admission,
        ..
    } = state
        .wait_for_outgoing_message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("queued original request was lost"))?;
    assert_eq!(request_id, renewal_id + 1);
    let mut encoder = SendBuffer::new(8192, 65536, 5, true);
    let mut wire = Vec::new();
    let channel = Arc::clone(&state.channel_state);
    {
        let secure = channel.secure_channel().read();
        encoder.write(request_id, request, &secure)?;
        encoder.encode_next_chunk(&secure)?;
    }
    encoder
        .read_into_async(&mut wire, channel.secure_channel())
        .await?;
    assert_eq!(
        u32::from_le_bytes(wire[12..16].try_into()?),
        2,
        "the next real encoded request must use the renewed token"
    );
    drop(encoder);
    drop(admission);
    state.close(StatusCode::BadConnectionClosed).await;
    assert!(read_reply.await?.result.is_err());
    Ok(())
}

/// Maintenance gates new work while each unrelated response retains its own deadline.
#[tokio::test]
async fn renewal_gate_keeps_other_original_response_deadlines_progressing() -> anyhow::Result<()> {
    let (mut state, sender) = fixture(5, 65536);
    let (old_id, old_reply) = enqueue(&mut state, &sender, ReadRequest::default()).await?;
    let (renewal_id, renewal_reply) = enqueue(
        &mut state,
        &sender,
        OpenSecureChannelRequest {
            request_type: opcua_types::SecurityTokenRequestType::Renew,
            ..Default::default()
        },
    )
    .await?;
    state
        .message_states
        .get_mut(&old_id)
        .ok_or_else(|| anyhow::anyhow!("missing original response owner"))?
        .deadline = Instant::now() - Duration::from_millis(1);
    {
        let pending = state.wait_for_outgoing_message();
        tokio::pin!(pending);
        assert!(futures::poll!(pending.as_mut()).is_pending());
    }
    assert!(!state.message_states.contains_key(&old_id));
    assert_eq!(
        old_reply.await?.result.err().map(|e| e.status()),
        Some(StatusCode::BadTimeout)
    );
    assert!(state.message_states.contains_key(&renewal_id));
    state
        .message_states
        .get_mut(&renewal_id)
        .ok_or_else(|| anyhow::anyhow!("missing original renewal owner"))?
        .deadline = Instant::now() - Duration::from_millis(1);
    assert_eq!(
        state.wait_for_outgoing_message().await.err(),
        Some(StatusCode::BadTimeout)
    );
    assert!(
        state.message_states.contains_key(&renewal_id),
        "the actual close owner must finish in-flight channel maintenance"
    );
    state.close(StatusCode::BadTimeout).await;
    assert_eq!(
        renewal_reply.await?.result.err().map(|e| e.status()),
        Some(StatusCode::BadTimeout)
    );
    Ok(())
}

/// Construct the real transport state with finite incoming message limits.
fn fixture(max_chunks: usize, max_body_bytes: usize) -> (TransportState, RequestSend) {
    fixture_with_decode_budget(max_chunks, max_body_bytes, {
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(ContextOwned::DEFAULT_ALLOCATION_BYTES)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    })
}

/// Native message policy is configured before any transport admission or decode.
fn fixture_with_decode_budget(
    max_chunks: usize,
    max_body_bytes: usize,
    budget: ng_gateway_runtime::admission::ByteBudget,
) -> (TransportState, RequestSend) {
    let secure = Arc::new(RwLock::new(SecureChannel::new(
        Arc::new(RwLock::new(CertificateStore::new(
            Path::new("unused-response-test-pki"),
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
            opcua_types::namespaces::NamespaceMap::new(budget),
            Default::default(),
        ))),
    )));
    secure
        .write()
        .install_security_token(
            ChannelSecurityToken {
                channel_id: 1,
                token_id: 1,
                created_at: DateTime::now(),
                revised_lifetime: 600_000,
            },
            &opcua_types::ByteString::null(),
        )
        .expect("Admitted None token for service-response fixture");
    let mut options = secure.read().decoding_options();
    options.max_message_size = max_body_bytes;
    secure.write().set_decoding_options(options);
    let channel = Arc::new(SecureChannelState::new(false, secure));
    let (send, recv) = RequestSend::new(
        RequestSend::DEFAULT_SERVICE_LIMIT,
        crate::services::subscriptions::PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
        channel.secure_channel().read().context_arc(),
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
        )
        .expect("admitted native pending storage"),
        send,
    )
}

/// Assign a transport RequestId using the same outgoing queue as live services.
async fn enqueue(
    state: &mut TransportState,
    sender: &RequestSend,
    request: impl Into<RequestMessage>,
) -> anyhow::Result<(u32, ReplyReceiver)> {
    let request = request.into();
    if matches!(&request, RequestMessage::OpenSecureChannel(open)
        if open.request_type == opcua_types::SecurityTokenRequestType::Issue)
    {
        // Initial issue tests begin before a channel exists; service fixtures start established.
        state
            .channel_state
            .secure_channel()
            .write()
            .clear_security_token();
    }
    let admission = sender.admit(&request)?;
    let request =
        opcua_core::messages::body::MessageBody::new(&request, &sender.encoding_context.read())?;
    let (callback, response) = ReplySender::new(admission.clone())?;
    sender.enqueue(OutgoingMessage {
        request,
        callback: Some(callback),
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
) -> anyhow::Result<Vec<ReceivedChunk>> {
    let mut peer = SecureChannel::new(
        Arc::new(RwLock::new(CertificateStore::new(
            Path::new("unused-response-peer-pki"),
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
        Role::Server,
        Arc::new(RwLock::new(opcua_types::ContextOwned::new_default(
            opcua_types::namespaces::NamespaceMap::try_default()?,
            Default::default(),
        ))),
    );
    {
        let channel = state.channel_state.secure_channel().read();
        let token = match response {
            ResponseMessage::OpenSecureChannel(response) if channel.secure_channel_id() == 0 => {
                response.security_token.clone()
            }
            _ => ChannelSecurityToken {
                channel_id: channel.secure_channel_id(),
                token_id: channel.token_id(),
                created_at: DateTime::now(),
                revised_lifetime: 600_000,
            },
        };
        peer.install_security_token(token, &opcua_types::ByteString::null())?;
    }
    let encoded = Chunker::encode(sequence.clone(), id, 0, 8192, 0, &peer, response)?;
    let budget = state
        .channel_state
        .secure_channel()
        .read()
        .context()
        .allocation_budget()
        .clone();
    let chunks = encoded
        .iter()
        .map(|chunk| ReceivedChunk::from_bytes(chunk.data.clone(), &budget))
        .collect::<Result<Vec<_>, _>>()?;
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
            Err(ref error) if error.status() == StatusCode::BadEncodingLimitsExceeded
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
            Err(ref error) if error.status() == StatusCode::BadEncodingLimitsExceeded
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
        let final_piece = pieces
            .pop()
            .ok_or_else(|| anyhow::anyhow!("missing final chunk"))?;
        for piece in pieces {
            state.handle_incoming_message(Message::Chunk(piece))?;
        }
        let offset = final_piece
            .chunk_info(&state.channel_state.secure_channel().read())?
            .body_offset;
        let mut corrupted = final_piece.data.clone();
        drop(final_piece);
        corrupted[offset..].fill(0xff); // Corrupt only independent reference bytes, never a live admitted owner.
        let final_piece = ReceivedChunk::from_bytes(
            corrupted,
            state
                .channel_state
                .secure_channel()
                .read()
                .context()
                .allocation_budget(),
        )?;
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
                Err(ref error) if error.status() == StatusCode::BadTimeout
            ));
        }
        // Discarding a late service body must still consume its authenticated sequence numbers.
        let (next_id, next_response) = enqueue(&mut state, &send, ReadRequest::default()).await?;
        let expected = read_response(3);
        for piece in chunks(&state, &mut sequence, next_id, &expected)? {
            state.handle_incoming_message(Message::Chunk(piece))?;
        }
        assert_eq!(next_response.await?.result?.as_ref(), &expected);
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
    state.sequence_numbers = Some(sequence.clone());
    let expected = read_response(9000);
    let pieces = chunks(&state, &mut sequence, id, &expected)?;
    assert_eq!(pieces.len(), 2);
    for piece in pieces {
        state.handle_incoming_message(Message::Chunk(piece))?;
    }
    assert_eq!(response.await?.result?.as_ref(), &expected);
    Ok(())
}

#[tokio::test]
async fn a_service_request_cannot_own_a_security_token_update() -> anyhow::Result<()> {
    let (mut state, send) = fixture(5, 327675);
    let (id, _response) = enqueue(&mut state, &send, ReadRequest::default()).await?;
    let before = {
        let channel = state.channel_state.secure_channel().read();
        (channel.secure_channel_id(), channel.token_id())
    };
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
        state
            .handle_incoming_message(Message::Chunk(chunk))
            .map_err(|error| error.status()),
        Err(StatusCode::BadUnknownResponse)
    ));
    let secure = state.channel_state.secure_channel().read();
    assert_eq!(secure.secure_channel_id(), before.0);
    assert_eq!(secure.token_id(), before.1);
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
        let before = {
            let channel = state.channel_state.secure_channel().read();
            (channel.secure_channel_id(), channel.token_id())
        };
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
            state
                .handle_incoming_message(Message::Chunk(chunk))
                .map_err(|error| error.status()),
            Err(StatusCode::BadUnknownResponse)
        ));
        let reply = response.await?;
        let error = reply
            .result
            .as_ref()
            .err()
            .ok_or_else(|| anyhow::anyhow!("wrong response handle succeeded"))?;
        assert_eq!(error.status(), StatusCode::BadUnknownResponse);
        assert_eq!(error.full_context(), Some((id, 0)));
        let secure = state.channel_state.secure_channel().read();
        assert_eq!(secure.secure_channel_id(), before.0);
        assert_eq!(secure.token_id(), before.1);
    }
    Ok(())
}

#[tokio::test]
async fn cancelled_inflight_observer_keeps_admission_until_native_state_is_retired(
) -> anyhow::Result<()> {
    let (mut state, _old_sender) = fixture(5, 327675);
    let (sender, receive) = RequestSend::new(
        std::num::NonZeroUsize::MIN,
        std::num::NonZeroUsize::MIN,
        state.channel_state.secure_channel().read().context_arc(),
    )?;
    state.outgoing_recv = receive;
    state.message_states = state
        .outgoing_recv
        .pending
        .take()
        .ok_or_else(|| anyhow::anyhow!("missing replacement pending storage"))?;
    let (id, response) = enqueue(&mut state, &sender, ReadRequest::default()).await?;
    drop(response);
    let another: RequestMessage = ReadRequest::default().into();
    assert!(matches!(
        sender.admit(&another),
        Err(StatusCode::BadTcpNotEnoughResources)
    ));
    state.message_send_failed(id, StatusCode::BadRequestCancelledByClient.into());
    assert!(sender.admit(&another).is_ok());
    Ok(())
}

#[tokio::test]
async fn published_response_keeps_admission_until_the_observer_accepts_it() -> anyhow::Result<()> {
    let (mut state, _old_sender) = fixture(5, 327675);
    let (sender, receive) = RequestSend::new(
        std::num::NonZeroUsize::MIN,
        std::num::NonZeroUsize::MIN,
        state.channel_state.secure_channel().read().context_arc(),
    )?;
    state.outgoing_recv = receive;
    state.message_states = state
        .outgoing_recv
        .pending
        .take()
        .ok_or_else(|| anyhow::anyhow!("missing replacement pending storage"))?;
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
    let (sender, _receiver) = RequestSend::new(
        std::num::NonZeroUsize::MIN,
        std::num::NonZeroUsize::MIN,
        Arc::new(RwLock::new(opcua_types::ContextOwned::new_default(
            opcua_types::namespaces::NamespaceMap::try_default()?,
            Default::default(),
        ))),
    )?;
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
        let request = opcua_core::messages::body::MessageBody::new(
            &request,
            &sender.encoding_context.read(),
        )?;
        let (callback, reply) = ReplySender::new(admission.clone())?;
        sender.enqueue(OutgoingMessage {
            request,
            callback: Some(callback),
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
                encoder
                    .read_into_async(&mut tokio::io::sink(), state.channel_state.secure_channel())
                    .await?;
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
        let response = reply.await?.result?;
        let ResponseMessage::Read(response) = response.as_ref() else {
            anyhow::bail!("wrong native response type");
        };
        assert_eq!(
            response
                .results
                .as_ref()
                .and_then(|values| values.first())
                .and_then(|value| value.value.as_ref()),
            Some(&Variant::String("x".repeat(size).into()))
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
        let request = opcua_core::messages::body::MessageBody::new(
            &request,
            &sender.encoding_context.read(),
        )?;
        let (callback, reply) = ReplySender::new(admission.clone())?;
        sender.enqueue(OutgoingMessage {
            request,
            callback: Some(callback),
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
        assert!(matches!(first_reply.try_recv(), Err(ReceiveError::Empty)));
        assert!(matches!(reply.await?.result, Err(status) if status.status() == expected));
        assert_eq!(state.close(expected).await, expected);
        assert!(matches!(first_reply.await?.result, Err(status) if status.status() == expected));
    }
    Ok(())
}

#[test]
fn pending_capacity_cannot_exceed_the_association_identifier_space() -> anyhow::Result<()> {
    let limit = std::num::NonZeroUsize::new(u32::MAX as usize)
        .ok_or_else(|| anyhow::anyhow!("nonzero identifier space"))?;
    assert!(matches!(
        RequestSend::new(
            limit,
            std::num::NonZeroUsize::MIN,
            Arc::new(RwLock::new(opcua_types::ContextOwned::new_default(
                opcua_types::namespaces::NamespaceMap::try_default()?,
                Default::default()
            )))
        ),
        Err(StatusCode::BadOutOfRange)
    ));
    Ok(())
}

#[tokio::test]
async fn native_network_zero_decode_budget_rejects_before_owned_response() -> anyhow::Result<()> {
    let budget = {
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(65536).expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let (mut state, send) = fixture_with_decode_budget(4, 65536, budget.clone());
    let baseline = budget.used_bytes();
    let request = ReadRequest::default();
    let request_handle = request.request_header.request_handle;
    let (id, response) = enqueue(&mut state, &send, request).await?;
    let before_frames = budget.used_bytes();
    let mut sequence = SequenceNumberHandle::new(true);
    let pieces = chunks(&state, &mut sequence, id, &read_response(1024))?;
    let received_bytes = budget.used_bytes() - before_frames;
    assert!(received_bytes > 0);
    let fill = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or_else(|| anyhow::anyhow!("fill quota after actual frame owners exist"))?;
    for piece in pieces {
        assert!(matches!(
            state
                .handle_incoming_message(Message::Chunk(piece))
                .map_err(|error| error.status()),
            Err(StatusCode::BadEncodingLimitsExceeded)
        ));
    }
    let reply = response.await?;
    let Err(error) = &reply.result else {
        anyhow::bail!("zero decode budget published an owned response");
    };
    assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
    assert_eq!(error.full_context(), Some((id, request_handle)));
    assert!(!state.message_states.contains_key(&id));
    assert_eq!(budget.used_bytes(), budget.limit() - received_bytes);
    drop(fill);
    assert_eq!(
        budget.used_bytes(),
        baseline,
        "a refused response must return its payload credit before the error observer retires"
    );
    drop(reply);
    assert_eq!(budget.used_bytes(), baseline);
    drop(state);
    drop(send);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[tokio::test]
async fn native_network_reply_keeps_decoded_bytes_until_observer_retires() -> anyhow::Result<()> {
    let budget = {
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(65536).expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let (mut state, send) = fixture_with_decode_budget(4, 65536, budget.clone());
    let baseline = budget.used_bytes();
    let (id, response) = enqueue(&mut state, &send, ReadRequest::default()).await?;
    let mut sequence = SequenceNumberHandle::new(true);
    let pieces = chunks(&state, &mut sequence, id, &read_response(1024))?;
    for piece in pieces {
        state.handle_incoming_message(Message::Chunk(piece))?;
    }
    let reply = response.await?;
    assert!(reply.result.is_ok());
    assert!(
        budget.used_bytes() >= baseline + 1024,
        "actual native decoded payload outlived all aggregate byte ownership"
    );
    drop(reply);
    assert_eq!(budget.used_bytes(), baseline);
    drop(state);
    drop(send);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[tokio::test]
async fn native_network_full_domain_refuses_another_association_then_recovers_after_retirement(
) -> anyhow::Result<()> {
    let budget = {
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(65536).expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let (mut first, send) = fixture_with_decode_budget(4, 65536, budget.clone());
    let (id, response) = enqueue(&mut first, &send, ReadRequest::default()).await?;
    let mut sequence = SequenceNumberHandle::new(true);
    for chunk in chunks(&first, &mut sequence, id, &read_response(1024))? {
        first.handle_incoming_message(Message::Chunk(chunk))?;
    }
    let held = response.await?.result?;
    drop(first);
    drop(send);
    let retained = budget.used_bytes();
    assert!(retained >= 1024);
    let (mut second, send) = fixture_with_decode_budget(4, 65536, budget.clone());
    let second_baseline = budget.used_bytes() - retained;
    let (id, response) = enqueue(&mut second, &send, ReadRequest::default()).await?;
    let before_frames = budget.used_bytes();
    let mut sequence = SequenceNumberHandle::new(true);
    let pieces = chunks(&second, &mut sequence, id, &read_response(1024))?;
    let received_bytes = budget.used_bytes() - before_frames;
    let fill = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or_else(|| anyhow::anyhow!("remaining quota after source frames are admitted"))?;
    for chunk in pieces {
        assert!(matches!(
            second
                .handle_incoming_message(Message::Chunk(chunk))
                .map_err(|error| error.status()),
            Err(StatusCode::BadEncodingLimitsExceeded)
        ));
    }
    let refused = response.await?;
    assert!(matches!(
        refused.result,
        Err(ref error) if error.status() == StatusCode::BadEncodingLimitsExceeded
    ));
    assert_eq!(budget.used_bytes(), budget.limit() - received_bytes);
    let ResponseMessage::Read(body) = held.as_ref() else {
        anyhow::bail!("retained response lost its native type");
    };
    assert_eq!(
        body.results
            .as_ref()
            .and_then(|results| results.first())
            .and_then(|value| value.value.as_ref()),
        Some(&Variant::String("x".repeat(1024).into()))
    );
    drop(refused);
    drop(fill);
    assert_eq!(budget.used_bytes(), retained + second_baseline);
    drop(second);
    drop(send);
    assert_eq!(budget.used_bytes(), retained);
    drop(held);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );

    let (mut recovered, send) = fixture_with_decode_budget(4, 65536, budget.clone());
    let (id, response) = enqueue(&mut recovered, &send, ReadRequest::default()).await?;
    let mut sequence = SequenceNumberHandle::new(true);
    for chunk in chunks(&recovered, &mut sequence, id, &read_response(1024))? {
        recovered.handle_incoming_message(Message::Chunk(chunk))?;
    }
    let result = response.await?.result?;
    drop(recovered);
    drop(send);
    let recovered = result;
    assert!(
        budget.used_bytes()
            >= 1024
                + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(recovered);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Compare the actual native preparation/queue/pending/reply path with fixed producer counts.
async fn metadata_roundtrip_benchmark(producers: usize) -> anyhow::Result<()> {
    let per_producer = 10000_usize;
    let total = producers
        .checked_mul(per_producer)
        .ok_or_else(|| anyhow::anyhow!("benchmark count overflow"))?;
    let (mut state, sender) = fixture(4, 65536);
    let budget = state
        .channel_state
        .secure_channel()
        .read()
        .context()
        .allocation_budget()
        .clone();
    let mut tasks = tokio::task::JoinSet::new();
    let start = Instant::now();
    for _ in 0..producers {
        let sender = sender.clone();
        tasks.spawn(async move {
            for _ in 0..per_producer {
                let result = crate::transport::state::Request::new(
                    ReadRequest::default(),
                    sender.clone(),
                    Duration::from_secs(30),
                )?
                .send()
                .await?;
                drop(result);
            }
            Ok::<_, StatusCode>(())
        });
    }
    for _ in 0..total {
        let outgoing = state
            .wait_for_outgoing_message()
            .await?
            .ok_or_else(|| anyhow::anyhow!("benchmark queue closed"))?;
        let id = outgoing.request_id;
        drop(outgoing);
        let pending = state
            .message_states
            .remove(&id)
            .ok_or_else(|| anyhow::anyhow!("benchmark lost pending request"))?;
        let response: ResponseMessage = ReadResponse::default().into();
        pending.finish(Ok(
            opcua_types::admission::DecodeScope::new(&budget).finish(response)
        ));
    }
    while let Some(result) = tasks.join_next().await {
        result??;
    }
    assert!(state.message_states.is_empty());
    let elapsed = start.elapsed().as_nanos();
    println!("NATIVE_METADATA_BENCH producers={producers} operations={total} elapsed_ns={elapsed}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "explicit repeated native metadata performance measurement"]
async fn native_request_metadata_roundtrip_benchmark() -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(60), metadata_roundtrip_benchmark(1)).await??;
    tokio::time::timeout(Duration::from_secs(60), metadata_roundtrip_benchmark(4)).await??;
    Ok(())
}

#[test]
fn native_request_metadata_fixed_pending_index_matches_independent_map_through_collisions_and_reuse(
) -> anyhow::Result<()> {
    let root105 =
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
    let budget = ng_gateway_runtime::admission::ByteBudget::try_new(
        root105.checked_add(65536).expect("test quota total"),
    )
    .expect("test budget admission");
    let context = Arc::new(RwLock::new(ContextOwned::new_default(
        opcua_types::namespaces::NamespaceMap::new(budget.clone()),
        Default::default(),
    )));
    let limit =
        std::num::NonZeroUsize::new(4).ok_or_else(|| anyhow::anyhow!("nonzero lane limit"))?;
    let (sender, receiver) = RequestSend::new(limit, std::num::NonZeroUsize::MIN, context)?;
    let mut pending = super::PendingRequests::new(4, &budget)?;
    let baseline = budget.used_bytes();
    let mut model = std::collections::HashMap::new();
    let request: RequestMessage = ReadRequest::default().into();
    let mut seed = 0x9e37_79b9_u32;
    for step in 0..10000_u32 {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let key = ((seed % 12) * 8 + 1).max(1);
        if seed & 1 == 0 && model.len() < 4 && !model.contains_key(&key) {
            let admission = sender.admit(&request)?;
            pending.insert_with(key, || MessageState {
                callback: None,
                chunks: ReceivedChunks::new(&budget),
                body_bytes: 0,
                request_handle: step,
                request_id: key,
                security_token_request: false,
                deadline: Instant::now() + Duration::from_secs(5),
                admission,
            })?;
            model.insert(key, step);
        } else {
            assert_eq!(
                pending.remove(&key).map(|state| state.request_handle),
                model.remove(&key)
            );
        }
        assert_eq!(pending.len(), model.len());
        for key in (0..12).map(|index| index * 8 + 1) {
            assert_eq!(
                pending.get(&key).map(|state| state.request_handle),
                model.get(&key).copied()
            );
            assert_eq!(pending.contains_key(&key), model.contains_key(&key));
        }
        assert_eq!(pending.iter().count(), model.len());
    }
    for (_, state) in pending.drain() {
        drop(state);
    }
    assert!(pending.is_empty());
    assert_eq!(budget.used_bytes(), baseline);
    drop(pending);
    drop(sender);
    drop(receiver);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[tokio::test]
async fn native_request_metadata_pending_capacity_expiry_and_u32_extremes_preserve_existing_owners(
) -> anyhow::Result<()> {
    let budget = {
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(65536).expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let context = Arc::new(RwLock::new(ContextOwned::new_default(
        opcua_types::namespaces::NamespaceMap::new(budget.clone()),
        Default::default(),
    )));
    let limit =
        std::num::NonZeroUsize::new(3).ok_or_else(|| anyhow::anyhow!("nonzero lane limit"))?;
    let (sender, receiver) = RequestSend::new(limit, std::num::NonZeroUsize::MIN, context)?;
    let mut pending = super::PendingRequests::new(3, &budget)?;
    let baseline = budget.used_bytes();
    let request: RequestMessage = ReadRequest::default().into();
    let now = Instant::now();
    let mut replies = Vec::new();
    for (id, deadline) in [
        (u32::MAX, now - Duration::from_secs(1)),
        (7, now + Duration::from_secs(10)),
        (15, now + Duration::from_secs(20)),
    ] {
        let admission = sender.admit(&request)?;
        let (callback, reply) = ReplySender::new(admission.clone())?;
        pending.insert_with(id, || MessageState {
            callback: Some(callback),
            chunks: ReceivedChunks::new(&budget),
            body_bytes: 0,
            request_handle: id,
            request_id: id,
            security_token_request: false,
            deadline,
            admission,
        })?;
        replies.push(reply);
    }
    assert_eq!(
        pending.insert_with(0, || panic!(
            "zero identifier must reject before creating state"
        )),
        Err(StatusCode::BadInvalidState)
    );
    assert_eq!(
        pending.insert_with(u32::MAX, || panic!(
            "duplicate must reject before creating state"
        )),
        Err(StatusCode::BadInvalidState)
    );
    assert_eq!(
        pending.insert_with(23, || panic!(
            "full table must reject before creating state"
        )),
        Err(StatusCode::BadTcpNotEnoughResources)
    );
    assert_eq!(
        pending.retire_expired(now),
        Some(now + Duration::from_secs(10))
    );
    assert!(!pending.contains_key(&u32::MAX));
    let expired = replies.remove(0).await?;
    assert!(matches!(expired.result, Err(ref error) if error.status() == StatusCode::BadTimeout));
    drop(expired);
    assert_eq!(
        pending.retire_expired(now + Duration::from_secs(15)),
        Some(now + Duration::from_secs(20))
    );
    let expired = replies.remove(0).await?;
    assert!(matches!(expired.result, Err(ref error) if error.status() == StatusCode::BadTimeout));
    drop(expired);
    assert_eq!(pending.get(&15).map(|state| state.request_handle), Some(15));
    for (_, state) in pending.drain() {
        state.finish(Err(StatusCode::BadConnectionClosed.into()));
    }
    let retired = replies.remove(0).await?;
    assert!(matches!(
        retired.result,
        Err(ref error) if error.status() == StatusCode::BadConnectionClosed
    ));
    drop(retired);
    assert!(pending.is_empty());
    assert_eq!(budget.used_bytes(), baseline);
    drop(pending);
    drop(sender);
    drop(receiver);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// The real native receive pipeline reports the peer's authenticated Abort status/context and stays usable.
#[tokio::test]
async fn actual_native_abort_preserves_peer_status_reason_and_original_request_context(
) -> anyhow::Result<()> {
    let (mut state, send) = fixture(5, 327675);
    let mut request = ReadRequest::default();
    request.request_header.request_handle = 31337;
    let (id, reply) = enqueue(&mut state, &send, request).await?;
    let reason = "peer exhausted response capacity";
    let status = StatusCode::BadTcpMessageTooLarge;
    let mut body = status.bits().to_le_bytes().to_vec();
    body.extend_from_slice(&i32::try_from(reason.len())?.to_le_bytes());
    body.extend_from_slice(reason.as_bytes());
    let mut sequence = SequenceNumberHandle::new(true);
    let (channel_id, token_id, budget) = {
        let channel = state.channel_state.secure_channel().read();
        let budget = channel.context().allocation_budget().clone();
        (channel.secure_channel_id(), channel.token_id(), budget)
    };
    let header = opcua_core::comms::security_header::SecurityHeader::Symmetric(
        opcua_core::comms::security_header::SymmetricSecurityHeader { token_id },
    );
    let chunk = opcua_core::comms::message_chunk::MessageChunk::new(
        sequence.current(),
        id,
        opcua_core::comms::message_chunk::MessageChunkType::Message,
        MessageIsFinalType::FinalError,
        &header,
        channel_id,
        &body,
    )?;
    sequence.increment(1);
    state.handle_incoming_message(Message::Chunk(ReceivedChunk::from_bytes(
        chunk.data, &budget,
    )?))?;
    let failure = reply
        .await?
        .result
        .expect_err("an Abort cannot publish a successful service response");
    assert_eq!(
        failure.status(),
        status,
        "the native transport flattened the actual Abort status"
    );
    assert_eq!(failure.full_context(), Some((id, 31337)));
    assert!(
        failure.to_string().contains(reason),
        "the native transport discarded bounded peer diagnostics"
    );
    drop(failure);
    let mut request = ReadRequest::default();
    request.request_header.request_handle = 31338;
    let (next, next_reply) = enqueue(&mut state, &send, request).await?;
    let response: ResponseMessage = ReadResponse {
        response_header: ResponseHeader {
            request_handle: 31338,
            ..Default::default()
        },
        results: Some(vec![DataValue::value_only(Variant::UInt32(7))]),
        diagnostic_infos: None,
    }
    .into();
    for chunk in chunks(&state, &mut sequence, next, &response)? {
        state.handle_incoming_message(Message::Chunk(chunk))?;
    }
    assert!(
        next_reply.await?.result.is_ok(),
        "a valid request after Abort could not use the same SecureChannel"
    );
    drop(state);
    drop(send);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Create a distinct native reference peer with real symmetric keys and actual client token state.
fn signed_abort_peer(
    state: &mut TransportState,
    mode: opcua_types::MessageSecurityMode,
) -> anyhow::Result<(SecureChannel, ng_gateway_runtime::admission::ByteBudget)> {
    let root106 =
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
    let peer_budget = ng_gateway_runtime::admission::ByteBudget::try_new(
        root106
            .checked_add(16 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let mut peer = SecureChannel::new(
        Arc::new(RwLock::new(CertificateStore::new(
            Path::new("unused-abort-peer-pki"),
            peer_budget.clone(),
        ))),
        Role::Server,
        Arc::new(RwLock::new(ContextOwned::new_default(
            opcua_types::namespaces::NamespaceMap::new(peer_budget.clone()),
            Default::default(),
        ))),
    );
    let token = ChannelSecurityToken {
        channel_id: 1,
        token_id: 1,
        created_at: DateTime::now(),
        revised_lifetime: 60000,
    };
    let client_nonce = [0x11u8; 32];
    let peer_nonce = [0x22u8; 32];
    {
        let mut client = state.channel_state.secure_channel().write();
        client.clear_security_token();
        client.set_security_mode(mode);
        client.set_security_policy(opcua_crypto::SecurityPolicy::Basic256Sha256);
        client.set_local_nonce(&client_nonce)?;
        client.install_security_token(
            token.clone(),
            &opcua_types::ByteString::from(peer_nonce.as_slice()),
        )?;
    }
    peer.set_security_mode(mode);
    peer.set_security_policy(opcua_crypto::SecurityPolicy::Basic256Sha256);
    peer.set_local_nonce(&peer_nonce)?;
    peer.install_security_token(
        token,
        &opcua_types::ByteString::from(client_nonce.as_slice()),
    )?;
    Ok((peer, peer_budget))
}

/// Encode the actual reference peer signature/ciphertext; the receiver later owns its own admitted wire copy.
fn secured_peer_chunk(
    peer: &SecureChannel,
    plain: &opcua_core::comms::message_chunk::MessageChunk,
    budget: &ng_gateway_runtime::admission::ByteBudget,
) -> anyhow::Result<Vec<u8>> {
    let header = peer.make_security_header(
        opcua_core::comms::message_chunk::MessageChunkType::Message,
        budget,
    )?;
    let size = peer.encoded_chunk_size(plain, &header)?;
    let mut wire = vec![0; size];
    let actual = peer.apply_security(
        plain,
        &header,
        &mut opcua_core::comms::secure_channel::SecurityWork::new(
            peer.context().allocation_budget(),
        ),
        &mut wire,
    )?;
    assert_eq!(actual, size);
    Ok(wire)
}

/// Real Sign and SignAndEncrypt Abort envelopes report only authenticated peer status and remain usable.
#[tokio::test]
async fn actual_signed_abort_preserves_status_reason_correlation_and_same_channel_recovery(
) -> anyhow::Result<()> {
    for mode in [
        opcua_types::MessageSecurityMode::Sign,
        opcua_types::MessageSecurityMode::SignAndEncrypt,
    ] {
        let (mut state, send) = fixture(5, 327675);
        let (peer, peer_budget) = signed_abort_peer(&mut state, mode)?;
        let mut request = ReadRequest::default();
        request.request_header.request_handle = 31337;
        let (id, reply) = enqueue(&mut state, &send, request).await?;
        let reason = "authenticated reference Abort";
        let mut body = StatusCode::BadTcpMessageTooLarge
            .bits()
            .to_le_bytes()
            .to_vec();
        body.extend_from_slice(&i32::try_from(reason.len())?.to_le_bytes());
        body.extend_from_slice(reason.as_bytes());
        let header = opcua_core::comms::security_header::SecurityHeader::Symmetric(
            opcua_core::comms::security_header::SymmetricSecurityHeader { token_id: 1 },
        );
        let mut sequence = SequenceNumberHandle::new(true);
        let plain = opcua_core::comms::message_chunk::MessageChunk::new(
            sequence.current(),
            id,
            opcua_core::comms::message_chunk::MessageChunkType::Message,
            MessageIsFinalType::FinalError,
            &header,
            1,
            &body,
        )?;
        sequence.increment(1);
        let wire = secured_peer_chunk(&peer, &plain, &peer_budget)?;
        let budget = {
            let channel = state.channel_state.secure_channel().read();
            let context = channel.context();
            context.allocation_budget().clone()
        };
        state.handle_incoming_message(Message::Chunk(ReceivedChunk::from_bytes(wire, &budget)?))?;
        let error = reply
            .await?
            .result
            .expect_err("signed Abort cannot complete successfully");
        assert_eq!(error.status(), StatusCode::BadTcpMessageTooLarge);
        assert_eq!(error.full_context(), Some((id, 31337)));
        assert!(error.to_string().contains(reason));
        drop(error);
        let mut request = ReadRequest::default();
        request.request_header.request_handle = 31338;
        let (next, next_reply) = enqueue(&mut state, &send, request).await?;
        let response: ResponseMessage = ReadResponse {
            response_header: ResponseHeader {
                request_handle: 31338,
                ..Default::default()
            },
            results: Some(vec![DataValue::value_only(Variant::UInt32(7))]),
            diagnostic_infos: None,
        }
        .into();
        let plain = Chunker::encode(sequence.clone(), next, 0, 8192, 0, &peer, &response)?;
        for chunk in plain.iter() {
            let wire = secured_peer_chunk(&peer, chunk, &peer_budget)?;
            state.handle_incoming_message(Message::Chunk(ReceivedChunk::from_bytes(
                wire, &budget,
            )?))?;
        }
        assert!(next_reply.await?.result.is_ok());
        drop(plain);
        drop(peer);
        drop(state);
        drop(send);
        assert_eq!(
            peer_budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

/// Tampered signed/encrypted Abort never supplies a peer status or diagnostic to an admitted request.
#[tokio::test]
async fn actual_tampered_signed_abort_is_rejected_before_peer_status_publication(
) -> anyhow::Result<()> {
    for mode in [
        opcua_types::MessageSecurityMode::Sign,
        opcua_types::MessageSecurityMode::SignAndEncrypt,
    ] {
        let (mut state, send) = fixture(5, 327675);
        let (peer, peer_budget) = signed_abort_peer(&mut state, mode)?;
        let (id, reply) = enqueue(&mut state, &send, ReadRequest::default()).await?;
        let mut body = StatusCode::BadTcpMessageTooLarge
            .bits()
            .to_le_bytes()
            .to_vec();
        body.extend_from_slice(&(-1i32).to_le_bytes());
        let header = opcua_core::comms::security_header::SecurityHeader::Symmetric(
            opcua_core::comms::security_header::SymmetricSecurityHeader { token_id: 1 },
        );
        let plain = opcua_core::comms::message_chunk::MessageChunk::new(
            1,
            id,
            opcua_core::comms::message_chunk::MessageChunkType::Message,
            MessageIsFinalType::FinalError,
            &header,
            1,
            &body,
        )?;
        let mut wire = secured_peer_chunk(&peer, &plain, &peer_budget)?;
        let last = wire
            .last_mut()
            .ok_or_else(|| anyhow::anyhow!("empty protected Abort"))?;
        *last ^= 1;
        let budget = {
            let channel = state.channel_state.secure_channel().read();
            let context = channel.context();
            context.allocation_budget().clone()
        };
        let error = state
            .handle_incoming_message(Message::Chunk(ReceivedChunk::from_bytes(wire, &budget)?))
            .expect_err("tampered Abort cannot pass authentication");
        assert_eq!(error.status(), StatusCode::BadSecurityChecksFailed);
        drop(error);
        assert!(
            state.message_states.get_mut(&id).is_some(),
            "unauthenticated peer status retired the original request"
        );
        drop(reply);
        drop(peer);
        drop(state);
        drop(send);
        assert_eq!(
            peer_budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}
