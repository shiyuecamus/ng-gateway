//! Native server receive ownership, independent of outbound response constraints.

use super::*;
use crate::ServerBuilder;
use opcua_core::comms::tcp_types::HelloMessage;
use opcua_core::{
    comms::{
        chunker::Chunker, message_chunk::MessageChunk, secure_channel::Role,
        sequence_number::SequenceNumberHandle,
    },
    sync::RwLock,
    RequestMessage,
};
use opcua_crypto::{CertificateStore, SecurityPolicy};
use opcua_types::SimpleBinaryEncodable;
use opcua_types::{DateTime, NodeId, RequestHeader, Variant, WriteRequest, WriteValue};
use std::{error::Error as StdError, path::Path};
use tokio::net::TcpListener;

/// Create a native channel without requiring certificate material for the None profile.
fn channel(role: Role) -> SecureChannel {
    SecureChannel::new(
        Arc::new(RwLock::new(CertificateStore::new(Path::new(
            "unused-server-receive-test-pki",
        )))),
        role,
        Default::default(),
    )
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
    let mut server = channel(Role::Server);
    let mut options = server.decoding_options();
    options.max_message_size = body_limit;
    options.max_chunk_count = receive_chunks;
    server.set_decoding_options(options.clone());
    let transport = TcpTransport {
        read: FramedRead::new(
            read,
            TcpCodec::new(options, FrameSizeLimit::try_from(16384_usize)?),
        ),
        write,
        send_buffer: SendBuffer::new(16384, body_limit, response_chunks, true),
        state: TransportState::Running,
        receiver: RequestReceiver::new(body_limit, receive_chunks),
        client_protocol_version: 0,
    };
    Ok((transport, server, channel(Role::Client), peer))
}

/// Generate a complete native request without invoking a node manager or application action.
fn request(size: usize) -> RequestMessage {
    WriteRequest {
        request_header: RequestHeader::new(&NodeId::null(), &DateTime::null(), 7),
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
    sequence: &mut SequenceNumberHandle,
    request_id: u32,
    size: usize,
    frame_size: usize,
) -> Result<Vec<MessageChunk>, Box<dyn StdError>> {
    let encoded = Chunker::encode(
        sequence.clone(),
        request_id,
        0,
        frame_size,
        client,
        &request(size),
    )?;
    sequence.increment(u32::try_from(encoded.len())?);
    encoded
        .into_iter()
        .map(|chunk| {
            let mut wire = vec![0; chunk.data.len() + 4096];
            let size = client.apply_security(&chunk, &mut wire)?;
            wire.truncate(size);
            Ok(MessageChunk { data: wire })
        })
        .collect()
}

#[tokio::test]
async fn complete_request_body_is_limited_before_service_dispatch() -> Result<(), Box<dyn StdError>>
{
    let (mut transport, mut server, client, _peer) = fixture(8192, 5, 5).await?;
    let mut sequence = SequenceNumberHandle::new(true);
    let mut parts = chunks(&client, &mut sequence, 1, 9000, 16384)?;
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
    let parts = chunks(&client, &mut sequence, 1, 9000, 8192)?;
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
    let mut parts = chunks(&client, &mut sequence, 1, 9000, 8192)?;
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
    assert!(transport
        .receiver
        .receive(Message::Chunk(MessageChunk { data: bytes }), &mut server)?
        .is_none());
    let mut parts = chunks(&client, &mut sequence, 2, 1, 8192)?;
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
        channel.set_security_policy(SecurityPolicy::Basic256Sha256);
        channel.set_security_mode(opcua_types::MessageSecurityMode::Sign);
        channel.set_local_nonce(&local);
        channel.set_remote_nonce(&remote);
        channel.derive_keys();
    }
    let mut sequence = SequenceNumberHandle::new(true);
    let mut parts = chunks(&client, &mut sequence, 1, 9000, 8192)?;
    let mut forged = parts.pop().ok_or("missing signed final chunk")?;
    for chunk in parts {
        assert!(transport
            .receiver
            .receive(Message::Chunk(chunk), &mut server)?
            .is_none());
    }
    forged.data[3] = b'A'; // Change a signed header after the native signer has finished.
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
    let mut builder = ServerBuilder::new_anonymous("Directional receive limits")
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
    let (mut peer, (stream, _)) = tokio::try_join!(TcpStream::connect(address), listener.accept())?;
    let config = TransportConfig {
        send_buffer_size: 65535,
        receive_buffer_size: 65535,
        max_message_size: 65535,
        max_chunk_count: 5,
        hello_timeout: Duration::from_secs(2),
    };
    let mut connector = TcpConnector::new(stream, config, handle.info().decoding_options())?;
    peer.write_all(&HelloMessage::new(&url, 8192, 8192, 16384, 1).encode_to_vec())
        .await?;
    let outgoing = connector
        .connect_inner(Arc::clone(handle.info()))
        .await
        .map_err(|error| std::io::Error::other(error.error.to_string()))?;
    let mut incoming = FramedRead::new(
        peer,
        TcpCodec::new(
            DecodingOptions::default(),
            FrameSizeLimit::try_from(8192_usize)?,
        ),
    );
    let reply = tokio::time::timeout(Duration::from_secs(2), incoming.next())
        .await?
        .ok_or("missing ACK")??;
    let Message::Acknowledge(ack) = reply else {
        return Err("expected ACK".into());
    };
    assert_eq!(ack.max_message_size, 65535);
    assert_eq!(ack.max_chunk_count, 5);
    assert_eq!(outgoing.max_message_size, 16384);
    assert_eq!(outgoing.max_chunk_count, 1);
    drop(incoming);
    drop(connector);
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
        let parts = chunks(&client, &mut sequence, 1, 9000, 8192)?;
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
