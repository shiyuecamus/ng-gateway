//! Bounded loopback EtherNet/IP frame fixtures, independent of the product decoder.
use std::io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub async fn packet(stream: &mut (impl AsyncRead + Unpin)) -> StdResult<Vec<u8>> {
    let mut header = [0u8; 24];
    stream.read_exact(&mut header).await?;
    let length = usize::from(u16::from_le_bytes([header[2], header[3]]));
    let mut result = header.to_vec();
    result.resize(24 + length, 0);
    stream.read_exact(&mut result[24..]).await?;
    Ok(result)
}

pub async fn reply(
    stream: &mut (impl AsyncWrite + Unpin),
    request: &[u8],
    cip: Option<&[u8]>,
) -> StdResult<()> {
    let body = if let Some(cip) = cip {
        let mut body = vec![0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0xB2, 0];
        body.extend_from_slice(&(cip.len() as u16).to_le_bytes());
        body.extend_from_slice(cip);
        body
    } else {
        vec![1, 0, 0, 0]
    };
    let mut response = request[..24].to_vec();
    response[2..4].copy_from_slice(&(body.len() as u16).to_le_bytes());
    response[4..8].copy_from_slice(&1u32.to_le_bytes());
    response.extend_from_slice(&body);
    stream.write_all(&response).await
}

/// Establish the encapsulation session and answer the packet-capability probe.
pub async fn register_and_negotiate(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
) -> StdResult<()> {
    let registration = packet(stream).await?;
    assert_eq!(&registration[..2], &[0x65, 0]);
    reply(stream, &registration, None).await?;
    let negotiation = packet(stream).await?;
    if cip(&negotiation)? != [3, 2, 0x20, 2, 0x24, 1, 1, 0, 4, 0] {
        return Err(IoError::other(
            "registration did not enter native packet negotiation",
        ));
    }
    reply(
        stream,
        &negotiation,
        Some(&[0x83, 0, 0, 0, 1, 0, 4, 0, 0, 0, 0xA0, 0x0F]),
    )
    .await
}

/// Admit the standard local fixture controller after session negotiation.
pub async fn handshake(stream: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> StdResult<()> {
    register_and_negotiate(stream).await?;
    let identity = packet(stream).await?;
    if cip(&identity)? != [1, 2, 0x20, 1, 0x24, 1] {
        return Err(IoError::other(
            "registration did not enter the standard Identity probe",
        ));
    }
    reply(stream, &identity, Some(&identity_reply())).await
}

fn identity_reply() -> Vec<u8> {
    vec![
        0x81, 0, 0, 0, 1, 0, 14, 0, 0x34, 0x12, 32, 2, 0, 0, 0x10, 0x32, 0x54, 0x76, 3, b'L', b'A',
        b'B',
    ]
}

/// Extract the original CIP service from Direct or the fixture's UCMM envelope.
pub fn cip(frame: &[u8]) -> StdResult<&[u8]> {
    let data = frame
        .get(40..)
        .ok_or_else(|| IoError::other("short fixture CPF"))?;
    if data.starts_with(&[0x52, 2, 0x20, 6, 0x24, 1]) {
        let header = data
            .get(..10)
            .ok_or_else(|| IoError::other("short fixture UCMM"))?;
        let length = usize::from(u16::from_le_bytes([header[8], header[9]]));
        data.get(10..10 + length)
            .ok_or_else(|| IoError::other("short fixture UCMM payload"))
    } else {
        Ok(data)
    }
}

fn guard_reply(request: &[u8]) -> StdResult<Option<Vec<u8>>> {
    let data = cip(request)?;
    if data == [1, 2, 0x20, 1, 0x24, 1] {
        return Ok(Some(identity_reply()));
    }
    let expected = [
        0x0A, 2, 0x20, 2, 0x24, 1, 2, 0, 6, 0, 12, 0, 1, 2, 0x20, 1, 0x24, 1, 3, 3, 0x20, 0xAC,
        0x25, 0, 1, 0, 5, 0, 1, 0, 2, 0, 3, 0, 4, 0, 10, 0,
    ];
    if data != expected {
        return Ok(None);
    }
    let identity = identity_reply();
    let mut generation = vec![0x83, 0, 0, 0, 5, 0];
    for (index, id) in [1u16, 2, 3, 4, 10].into_iter().enumerate() {
        generation.extend_from_slice(&id.to_le_bytes());
        generation.extend_from_slice(&[0, 0]);
        if index < 2 {
            generation.extend_from_slice(&1u16.to_le_bytes());
        } else {
            generation.extend_from_slice(&1u32.to_le_bytes());
        }
    }
    let mut response = vec![0x8A, 0, 0, 0, 2, 0, 6, 0];
    response.extend_from_slice(&(6u16 + identity.len() as u16).to_le_bytes());
    response.extend_from_slice(&identity);
    response.extend_from_slice(&generation);
    Ok(Some(response))
}

/// Serve only exact read-only identity/model guards; return actual tag traffic
/// unchanged for each test's original writer, framing and value assertions.
pub async fn data_request(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
) -> StdResult<Vec<u8>> {
    loop {
        let frame = packet(stream).await?;
        if let Some(data) = guard_reply(&frame)? {
            reply(stream, &frame, Some(&data)).await?;
        } else {
            return Ok(frame);
        }
    }
}

/// A matching write reply is followed by a real read-only target guard.
/// EOF remains observable when the caller deliberately revokes the operation.
pub async fn write_reply(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    request: &[u8],
    response: &[u8],
) -> StdResult<()> {
    reply(stream, request, Some(response)).await?;
    let expected = cip(request)?
        .first()
        .copied()
        .ok_or_else(|| IoError::other("missing fixture service"))?
        | 0x80;
    let observed = if request.get(40) == Some(&0x52) && response.starts_with(&[0xD2, 0, 0, 0]) {
        &response[4..]
    } else {
        response
    };
    let Some(&additional_words) = observed.get(3) else {
        return Ok(());
    };
    if observed.first() != Some(&expected)
        || observed.get(1) != Some(&0)
        || observed.len() != 4 + usize::from(additional_words) * 2
    {
        return Ok(());
    }
    match packet(stream).await {
        Ok(frame) => match guard_reply(&frame)? {
            Some(data) => reply(stream, &frame, Some(&data)).await,
            None => Err(IoError::other(
                "write completion did not perform its target guard",
            )),
        },
        Err(error)
            if matches!(
                error.kind(),
                StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Respond to one exact read-only identity/model guard, without consuming tags.
pub async fn controller_guard(stream: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> StdResult<()> {
    let frame = packet(stream).await?;
    let data = guard_reply(&frame)?
        .ok_or_else(|| IoError::other("expected read-only controller guard"))?;
    reply(stream, &frame, Some(&data)).await
}
