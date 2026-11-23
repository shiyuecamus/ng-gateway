//! Native server receive ownership, independent of outbound response constraints.

use super::*;
use crate::ServerBuilder;
use opcua_core::comms::received_chunk::ReceivedChunk;
use opcua_core::comms::tcp_types::HelloMessage;
use opcua_core::{
    comms::{chunker::Chunker, secure_channel::Role, sequence_number::SequenceNumberHandle},
    sync::RwLock,
    RequestMessage,
};
use opcua_crypto::{CertificateStore, SecurityPolicy};
use opcua_types::DecodingOptions;
use opcua_types::SimpleBinaryEncodable;
use opcua_types::{DateTime, NodeId, RequestHeader, Variant, WriteRequest, WriteValue};
use std::{error::Error as StdError, path::Path};
use tokio::net::TcpListener;

/// Create a native channel without requiring certificate material for the None profile.
fn channel(role: Role) -> Result<SecureChannel, StatusCode> {
    let mut channel = SecureChannel::new(
        Arc::new(RwLock::new(CertificateStore::new(
            Path::new("unused-server-receive-test-pki"),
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
        role,
        Arc::new(RwLock::new(opcua_types::ContextOwned::new_default(
            opcua_types::namespaces::NamespaceMap::try_default()
                .expect("test namespace root admission"),
            DecodingOptions::default(),
        ))),
    );
    channel.install_security_token(
        opcua_types::ChannelSecurityToken {
            channel_id: 1,
            token_id: 1,
            created_at: DateTime::now(),
            revised_lifetime: 600_000,
        },
        &opcua_types::ByteString::null(),
    )?;
    Ok(channel)
}

/// Keep real owned socket halves while invoking the native receive entry directly.
async fn fixture(
    body_limit: usize,
    receive_chunks: usize,
    response_chunks: usize,
) -> Result<(TcpTransport, SecureChannel, SecureChannel, TcpStream), Box<dyn StdError>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let (peer, (stream, _)) = tokio::try_join!(
        TcpStream::connect(listener.local_addr()?),
        listener.accept()
    )?;
    let (read, write) = tokio::io::split(stream);
    let mut server = channel(Role::Server)?;
    let mut options = server.decoding_options();
    options.max_message_size = body_limit;
    options.max_chunk_count = receive_chunks;
    server.set_decoding_options(options.clone());
    let encoding_context = server.context_arc();
    let frame_budget = encoding_context.read().allocation_budget().clone();
    let transport = TcpTransport {
        encoding_context,
        read: FrameReader::new(
            read,
            TcpCodec::new(
                options,
                FrameSizeLimit::try_from(16384_usize)?,
                frame_budget.clone(),
            ),
        ),
        write,
        send_buffer: SendBuffer::new(16384, body_limit, response_chunks, true),
        state: TransportState::Running,
        receiver: RequestReceiver::new(body_limit, receive_chunks),
        client_protocol_version: 0,
    };
    Ok((transport, server, channel(Role::Client)?, peer))
}

/// Generate a complete native request without invoking a node manager or application action.
fn request(size: usize) -> RequestMessage {
    WriteRequest {
        request_header: RequestHeader::new(Default::default(), &DateTime::null(), 7),
        nodes_to_write: Some(vec![WriteValue::value_attr(
            NodeId::new(1, "receiver"),
            Variant::String("x".repeat(size).into()),
        )]),
    }
    .into()
}

/// Apply the actual native security implementation to every encoded chunk.
fn chunks(
    client: &SecureChannel,
    receiver: &SecureChannel,
    sequence: &mut SequenceNumberHandle,
    request_id: u32,
    size: usize,
    frame_size: usize,
) -> Result<Vec<ReceivedChunk>, Box<dyn StdError>> {
    let encoded = Chunker::encode(
        sequence.clone(),
        request_id,
        0,
        frame_size,
        0,
        client,
        &request(size),
    )?;
    sequence.increment(u32::try_from(encoded.len())?);
    encoded
        .iter()
        .map(|chunk| {
            let mut wire = vec![0; client.encoded_chunk_size(chunk, encoded.security_header())?];
            let size = client.apply_security(
                chunk,
                encoded.security_header(),
                &mut opcua_core::comms::secure_channel::SecurityWork::new(
                    client.context().allocation_budget(),
                ),
                &mut wire,
            )?;
            wire.truncate(size);
            ReceivedChunk::from_bytes(wire, receiver.context().allocation_budget())
                .map_err(Box::<dyn StdError>::from)
        })
        .collect()
}

/// Compact delivery keeps both original charges and retires each part at its actual handoff.
#[tokio::test]
async fn compact_request_delivery_splits_exact_envelope_credit_at_full_quota(
) -> Result<(), Box<dyn StdError>> {
    for open in [false, true] {
        let (mut transport, mut server, client, _peer) = fixture(65535, 5, 5).await?;
        let budget = server.context().allocation_budget().clone();
        let baseline = budget.used_bytes();
        let request = if open {
            opcua_types::OpenSecureChannelRequest {
                request_header: RequestHeader::new(Default::default(), &DateTime::now(), 7),
                client_nonce: opcua_types::ByteString::from(vec![19_u8; 64]),
                ..Default::default()
            }
            .into()
        } else {
            request(128)
        };
        let encoded = Chunker::encode(
            SequenceNumberHandle::new(true),
            41,
            0,
            8192,
            0,
            &client,
            &request,
        )?;
        assert_eq!(encoded.len(), 1);
        let mut received = None;
        for chunk in encoded.iter() {
            let mut wire = vec![0; client.encoded_chunk_size(chunk, encoded.security_header())?];
            let size = client.apply_security(
                chunk,
                encoded.security_header(),
                &mut opcua_core::comms::secure_channel::SecurityWork::new(
                    client.context().allocation_budget(),
                ),
                &mut wire,
            )?;
            wire.truncate(size);
            received = transport.receiver.receive(
                Message::Chunk(ReceivedChunk::from_bytes(wire, &budget)?),
                &mut server,
            )?;
        }
        let received = received.ok_or("complete native request was not delivered")?;
        assert_eq!(received.request_id, 41);
        let envelope_bytes = received.envelope_bytes;
        let retained = received.retained_bytes();
        assert_eq!(envelope_bytes > 0, open);
        assert!(retained > envelope_bytes);
        assert_eq!(budget.used_bytes(), baseline + retained);
        let pressure = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or("remaining request quota did not fill")?;
        let (envelope, message) = received.partition(envelope_bytes, |request| {
            (request.chunk_info, request.message)
        })?;
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(envelope);
        assert_eq!(budget.used_bytes(), budget.limit() - envelope_bytes);
        drop(message);
        assert_eq!(budget.used_bytes(), baseline + pressure.bytes());
        drop(pressure);
        assert_eq!(budget.used_bytes(), baseline);
    }
    Ok(())
}

#[tokio::test]
async fn complete_request_body_is_limited_before_service_dispatch() -> Result<(), Box<dyn StdError>>
{
    let (mut transport, mut server, client, _peer) = fixture(8192, 5, 5).await?;
    let mut sequence = SequenceNumberHandle::new(true);
    let mut parts = chunks(&client, &server, &mut sequence, 1, 9000, 16384)?;
    assert_eq!(parts.len(), 1);
    let chunk = parts.pop().ok_or("missing oversized request")?;
    let result = transport
        .receiver
        .receive(Message::Chunk(chunk), &mut server);
    assert!(
        matches!(result, Err(ref error) if error.status() == StatusCode::BadTcpMessageTooLarge),
        "oversized request reached typed dispatch"
    );
    Ok(())
}

#[tokio::test]
async fn inbound_chunks_do_not_inherit_the_peers_response_chunk_limit(
) -> Result<(), Box<dyn StdError>> {
    let (mut transport, mut server, client, _peer) = fixture(65535, 5, 1).await?;
    let mut sequence = SequenceNumberHandle::new(true);
    let parts = chunks(&client, &server, &mut sequence, 1, 9000, 8192)?;
    assert_eq!(parts.len(), 2);
    let mut observed = None;
    for chunk in parts {
        observed = transport
            .receiver
            .receive(Message::Chunk(chunk), &mut server)?;
    }
    assert!(
        observed.is_some(),
        "a valid two-chunk request was limited by the unrelated response direction"
    );
    Ok(())
}

#[tokio::test]
async fn valid_abort_consumes_its_sequence_and_allows_the_next_request(
) -> Result<(), Box<dyn StdError>> {
    let (mut transport, mut server, client, _peer) = fixture(65535, 5, 5).await?;
    let mut sequence = SequenceNumberHandle::new(true);
    let mut parts = chunks(&client, &server, &mut sequence, 1, 9000, 8192)?;
    let final_chunk = parts.pop().ok_or("missing final chunk")?;
    for chunk in parts {
        assert!(transport
            .receiver
            .receive(Message::Chunk(chunk), &mut server)?
            .is_none());
    }
    let info = final_chunk.chunk_info(&server)?;
    let mut bytes = final_chunk.data[..info.body_offset].to_vec();
    bytes[3] = b'A';
    bytes.extend_from_slice(&StatusCode::BadRequestTooLarge.bits().to_le_bytes());
    bytes.extend_from_slice(&(-1_i32).to_le_bytes());
    let size = u32::try_from(bytes.len())?;
    bytes[4..8].copy_from_slice(&size.to_le_bytes());
    let abort = ReceivedChunk::from_bytes(bytes, server.context().allocation_budget())?;
    assert!(transport
        .receiver
        .receive(Message::Chunk(abort), &mut server)?
        .is_none());
    let mut parts = chunks(&client, &server, &mut sequence, 2, 1, 8192)?;
    let next = parts.pop().ok_or("missing next request")?;
    assert!(transport
        .receiver
        .receive(Message::Chunk(next), &mut server)?
        .is_some());
    Ok(())
}

#[tokio::test]
async fn an_abort_marker_cannot_bypass_the_native_signature_check() -> Result<(), Box<dyn StdError>>
{
    let (mut transport, mut server, mut client, _peer) = fixture(65535, 5, 5).await?;
    for (channel, local, remote) in [
        (&mut client, [1_u8; 32], [2_u8; 32]),
        (&mut server, [2_u8; 32], [1_u8; 32]),
    ] {
        channel.clear_security_token();
        channel.set_security_policy(SecurityPolicy::Basic256Sha256);
        channel.set_security_mode(opcua_types::MessageSecurityMode::Sign);
        channel.set_local_nonce(&local)?;
        channel.install_security_token(
            opcua_types::ChannelSecurityToken {
                channel_id: channel.secure_channel_id().max(1),
                token_id: channel.token_id().max(1),
                created_at: opcua_types::DateTime::now(),
                revised_lifetime: 10000,
            },
            &opcua_types::ByteString::from(remote.as_slice()),
        )?;
    }
    let mut sequence = SequenceNumberHandle::new(true);
    let mut parts = chunks(&client, &server, &mut sequence, 1, 9000, 8192)?;
    let forged = parts.pop().ok_or("missing signed final chunk")?;
    for chunk in parts {
        assert!(transport
            .receiver
            .receive(Message::Chunk(chunk), &mut server)?
            .is_none());
    }
    let mut forged_bytes = forged.data.clone();
    drop(forged);
    forged_bytes[3] = b'A'; // Alter independent wire bytes after signing.
    let forged = ReceivedChunk::from_bytes(forged_bytes, server.context().allocation_budget())?;
    let result = transport
        .receiver
        .receive(Message::Chunk(forged), &mut server);
    assert!(
        matches!(result, Err(ref error) if error.status() == StatusCode::BadSecurityChecksFailed),
        "forged Abort was treated as an authenticated cancellation: {result:?}"
    );
    Ok(())
}

#[tokio::test]
async fn hello_ack_advertises_request_limits_independently_from_response_limits(
) -> Result<(), Box<dyn StdError>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let url = format!("opc.tcp://127.0.0.1:{}/", address.port());
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let pki = std::env::temp_dir().join(format!(
        "ng-server-directional-{}-{unique}",
        std::process::id()
    ));
    let mut builder = ServerBuilder::new_anonymous(
        "Directional receive limits",
        ng_gateway_runtime::admission::ByteBudget::try_new(
            ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout")
                .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                .expect("test quota total"),
        )
        .expect("server fixture root admission"),
    )
    .application_uri("urn:ng:server-receive-limits")
    .product_uri("urn:ng:server-receive-limits")
    .pki_dir(&pki)
    .create_sample_keypair(false)
    .host("127.0.0.1")
    .port(address.port())
    .discovery_urls(vec![url.clone()]);
    builder.limits_mut().max_message_size = 65535;
    builder.limits_mut().max_chunk_count = 5;
    let (_server, handle) = builder.build()?;
    for offered_version in [0, 1] {
        let (mut peer, (stream, _)) =
            tokio::try_join!(TcpStream::connect(address), listener.accept())?;
        let config = TransportConfig {
            send_buffer_size: 65535,
            receive_buffer_size: 65535,
            max_message_size: 65535,
            max_chunk_count: 5,
            hello_timeout: Duration::from_secs(2),
        };
        let connector = TcpConnector::new(
            stream,
            config,
            Arc::new(RwLock::new(handle.info().initial_encoding_context())),
        )?;
        let mut hello = HelloMessage::new(&url, 8192, 8192, 16384, 1);
        hello.protocol_version = offered_version;
        peer.write_all(&hello.encode_to_vec()).await?;
        let transport = connector
            .connect(Arc::clone(handle.info()), CancellationToken::new())
            .await?;
        let frame_budget = handle.info().allocation_budget.clone();
        let mut incoming = FrameReader::new(
            peer,
            TcpCodec::new(
                DecodingOptions::default(),
                FrameSizeLimit::try_from(8192_usize)?,
                frame_budget.clone(),
            ),
        );
        let reply = tokio::time::timeout(Duration::from_secs(2), incoming.next())
            .await?
            .ok_or("missing ACK")??;
        let Message::Acknowledge(ack) = reply else {
            return Err("expected ACK".into());
        };
        assert_eq!(ack.protocol_version, 0);
        assert_eq!(transport.client_protocol_version, offered_version);
        assert_eq!(ack.max_message_size, 65535);
        assert_eq!(ack.max_chunk_count, 5);
        assert_eq!(transport.send_buffer.max_message_size, 16384);
        assert_eq!(transport.send_buffer.max_chunk_count, 1);
        drop(incoming);
    }
    drop(handle);
    drop(_server);
    if pki.exists() {
        std::fs::remove_dir_all(pki)?;
    }
    Ok(())
}

#[tokio::test]
async fn incoming_body_and_count_boundaries_include_the_final_fragment(
) -> Result<(), Box<dyn StdError>> {
    for (short_body, count) in [(false, 2_usize), (true, 2), (false, 1)] {
        let (mut transport, mut server, client, _peer) = fixture(65535, count, 5).await?;
        let mut sequence = SequenceNumberHandle::new(true);
        let parts = chunks(&client, &server, &mut sequence, 1, 9000, 8192)?;
        assert_eq!(parts.len(), 2);
        let mut body_bytes = 0_usize;
        for part in &parts {
            body_bytes += part.chunk_info(&server)?.body_length;
        }
        transport.receiver = RequestReceiver::new(body_bytes - usize::from(short_body), count);
        let mut result = Ok(None);
        for part in parts {
            result = transport
                .receiver
                .receive(Message::Chunk(part), &mut server);
            if result.is_err() {
                break;
            }
        }
        if short_body || count == 1 {
            assert!(
                matches!(result, Err(ref error) if error.status() == StatusCode::BadTcpMessageTooLarge)
            );
        } else {
            assert!(matches!(result, Ok(Some(_))));
        }
    }
    Ok(())
}
