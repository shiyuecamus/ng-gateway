//! Independent RFC9113/7541 wire fixtures over actual TCP, without h2 frame builders.
use bytes::Bytes;
use h2::{server, Reason};
use std::{error::Error, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
type ServerTask = JoinHandle<TestResult<Option<Reason>>>;

fn wire_frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
    let size = payload.len() as u32;
    let mut bytes = Vec::with_capacity(9 + payload.len());
    bytes.extend_from_slice(&[
        (size >> 16) as u8,
        (size >> 8) as u8,
        size as u8,
        kind,
        flags,
    ]);
    bytes.extend_from_slice(&stream.to_be_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn request_headers(stream: u32) -> Vec<u8> {
    // Static HPACK indexes: POST=3, http=6, /=4. Literal indexed-name1
    // carries :authority=peer.test with no Huffman representation.
    wire_frame(
        1,
        4,
        stream,
        &[
            0x83, 0x86, 0x84, 0x01, 9, b'p', b'e', b'e', b'r', b'.', b't', b'e', b's', b't',
        ],
    )
}

async fn frame(stream: &mut TcpStream) -> TestResult<(u8, u8, u32, Vec<u8>)> {
    let mut head = [0; 9];
    stream.read_exact(&mut head).await?;
    let len = ((head[0] as usize) << 16) | ((head[1] as usize) << 8) | head[2] as usize;
    if len > 65536 {
        return Err("fixture peer exceeded bounded frame reader".into());
    }
    let id = u32::from_be_bytes([head[5], head[6], head[7], head[8]]) & 0x7fffffff;
    let mut payload = vec![0; len];
    stream.read_exact(&mut payload).await?;
    Ok((head[3], head[4], id, payload))
}

async fn fixture(budget: Option<usize>) -> TestResult<(TcpStream, ServerTask)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await?;
        let mut builder = server::Builder::new();
        builder.max_concurrent_streams(256);
        if let Some(budget) = budget {
            builder.data_frame_budget(budget);
        }
        let mut connection = builder.handshake::<_, Bytes>(socket).await?;
        let mut bodies = Vec::new();
        let outcome = loop {
            match connection.accept().await {
                Some(Ok((request, respond))) => bodies.push((request.into_body(), respond)),
                Some(Err(error)) => break error.reason(),
                None => break None,
            }
        };
        // Exact body/response holders retire before the actual connection/store.
        drop(bodies);
        drop(connection);
        Ok(outcome)
    });
    let mut client = TcpStream::connect(address).await?;
    client
        .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .await?;
    client.write_all(&wire_frame(4, 0, 0, &[])).await?;
    loop {
        let (kind, flags, _, _) =
            tokio::time::timeout(Duration::from_secs(2), frame(&mut client)).await??;
        if kind == 4 && flags & 1 == 0 {
            client.write_all(&wire_frame(4, 1, 0, &[])).await?;
            break;
        }
    }
    Ok((client, server))
}

async fn goaway(client: &mut TcpStream) -> TestResult {
    for _ in 0..32 {
        let (kind, _, _, payload) =
            tokio::time::timeout(Duration::from_secs(2), frame(client)).await??;
        if kind == 7 {
            if payload.len() < 8 {
                return Err("truncated GOAWAY".into());
            }
            assert_eq!(
                u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]),
                11
            );
            assert_eq!(&payload[8..], b"too_many_data_frames");
            return Ok(());
        }
    }
    Err("independent peer did not receive bounded-budget GOAWAY".into())
}

async fn ping_barrier(client: &mut TcpStream) -> TestResult {
    let value = *b"checked!";
    client.write_all(&wire_frame(6, 0, 0, &value)).await?;
    for _ in 0..32 {
        let (kind, flags, _, payload) =
            tokio::time::timeout(Duration::from_secs(2), frame(client)).await??;
        if kind == 7 {
            return Err("valid DATA sequence incorrectly closed the connection".into());
        }
        if kind == 6 && flags & 1 != 0 && payload == value {
            return Ok(());
        }
    }
    Err("independent peer did not reach the PING ordering barrier".into())
}

async fn finish(mut client: TcpStream, server: ServerTask) -> TestResult<Option<Reason>> {
    client.shutdown().await?;
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), server).await??
}

#[tokio::test]
async fn independent_tcp_empty_and_padded_empty_lifetime_limits() -> TestResult {
    for padded in [false, true] {
        let (mut client, server) = fixture(None).await?;
        client.write_all(&request_headers(1)).await?;
        for _ in 0..101 {
            client
                .write_all(&wire_frame(
                    0,
                    if padded { 8 } else { 0 },
                    1,
                    if padded { &[1, 0] } else { &[] },
                ))
                .await?;
        }
        goaway(&mut client).await?;
        assert_eq!(
            finish(client, server).await?,
            Some(Reason::ENHANCE_YOUR_CALM)
        );
    }
    Ok(())
}

#[tokio::test]
async fn independent_tcp_unread_small_data_uses_configured_budget() -> TestResult {
    let (mut client, server) = fixture(Some(1024)).await?;
    client.write_all(&request_headers(1)).await?;
    for _ in 0..6 {
        client.write_all(&wire_frame(0, 0, 1, &[1])).await?;
    }
    goaway(&mut client).await?;
    assert_eq!(
        finish(client, server).await?,
        Some(Reason::ENHANCE_YOUR_CALM)
    );
    Ok(())
}

#[tokio::test]
async fn independent_tcp_large_data_never_renews_empty_lifetime_counter() -> TestResult {
    let (mut client, server) = fixture(None).await?;
    client.write_all(&request_headers(1)).await?;
    for _ in 0..100 {
        client.write_all(&wire_frame(0, 0, 1, &[])).await?;
        client.write_all(&wire_frame(0, 0, 1, &[0; 512])).await?;
    }
    client.write_all(&wire_frame(0, 0, 1, &[])).await?;
    goaway(&mut client).await?;
    assert_eq!(
        finish(client, server).await?,
        Some(Reason::ENHANCE_YOUR_CALM)
    );
    Ok(())
}

#[tokio::test]
async fn independent_tcp_final_data_is_exempt_without_forgiving_nonfinal_data() -> TestResult {
    let (mut client, server) = fixture(Some(0)).await?;
    for i in 0..200 {
        let stream = 1 + i * 2;
        client.write_all(&request_headers(stream)).await?;
        client.write_all(&wire_frame(0, 1, stream, &[1])).await?;
    }
    ping_barrier(&mut client).await?;
    let result = finish(client, server).await?;
    assert_ne!(result, Some(Reason::ENHANCE_YOUR_CALM));
    Ok(())
}

#[tokio::test]
async fn independent_tcp_exact_empty_boundary_then_final_payload_survives() -> TestResult {
    let (mut client, server) = fixture(None).await?;
    client.write_all(&request_headers(1)).await?;
    for _ in 0..100 {
        client.write_all(&wire_frame(0, 0, 1, &[])).await?;
    }
    client.write_all(&wire_frame(0, 1, 1, b"done")).await?;
    ping_barrier(&mut client).await?;
    let result = finish(client, server).await?;
    assert_ne!(result, Some(Reason::ENHANCE_YOUR_CALM));
    Ok(())
}
