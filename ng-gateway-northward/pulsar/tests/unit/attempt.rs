//! Native refusal semantics at the actual client-construction boundary.

use super::*;
use ::rustls::{CertificateError, Error as RustlsError};
use prost::Message;
use proto::{
    AuthData, CommandAuthChallenge, CommandConnected, CommandError, CommandPong, ProtocolVersion,
};
use pulsar::{
    error::{AuthenticationError, ConnectionError, ServiceDiscoveryError},
    proto::{self, base_command::Type, BaseCommand, ServerError},
    Error as PulsarError,
};
use std::{
    error::Error as StdError,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    path::Path,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time,
};

type TestResult = Result<(), Box<dyn StdError + Send + Sync>>;

/// Interrupted sockets stay retryable while explicit auth and certificate rejection stay typed.
#[test]
fn native_connect_refusal_keeps_auth_tls_and_transient_failures_distinct() {
    for error in [
        PulsarError::Connection(ConnectionError::PulsarError(
            Some(ServerError::AuthenticationError),
            Some("do-not-echo-credential".into()),
        )),
        PulsarError::Connection(ConnectionError::PulsarError(
            Some(ServerError::AuthorizationError),
            None,
        )),
        PulsarError::Authentication(AuthenticationError::Custom("do-not-echo-credential".into())),
        PulsarError::ServiceDiscovery(ServiceDiscoveryError::Connection(
            ConnectionError::Authentication(AuthenticationError::Custom(
                "do-not-echo-credential".into(),
            )),
        )),
    ] {
        let error = NorthwardError::from(NativeFailure::from(error));
        assert!(matches!(error, NorthwardError::AuthenticationFailed { .. }));
        assert!(!error.to_string().contains("do-not-echo-credential"));
    }
    let tls_error = IoError::new(
        StdErrorKind::InvalidData,
        RustlsError::InvalidCertificate(CertificateError::UnknownIssuer),
    );
    assert!(matches!(
        NorthwardError::from(NativeFailure::from(PulsarError::Connection(
            ConnectionError::Io(tls_error)
        ))),
        NorthwardError::TlsError { .. }
    ));
    for error in [
        ConnectionError::Io(StdErrorKind::ConnectionReset.into()),
        ConnectionError::Authentication(AuthenticationError::Retriable("renew later".into())),
    ] {
        assert!(matches!(
            NorthwardError::from(NativeFailure::from(PulsarError::Connection(error))),
            NorthwardError::RuntimeError { .. }
        ));
    }
}

/// An actual protocol peer's CONNECT rejection reaches the SDK as a terminal auth failure.
#[tokio::test]
async fn native_connect_auth_rejection_is_not_flattened_to_retryable_runtime_error() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let config: PulsarConnectionConfig = serde_json::from_value(serde_json::json!({
        "serviceUrl": format!("pulsar://localhost:{}", listener.local_addr()?.port()), "maxAsyncTasks": 16, "maxBlockingTasks": 2
    }))?;
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let size = stream.read_u32().await? as usize;
        if !(4..=65536).contains(&size) {
            return Err("fixture frame length".into());
        }
        let mut frame = vec![0u8; size];
        stream.read_exact(&mut frame).await?;
        let command_size = u32::from_be_bytes(frame[..4].try_into()?) as usize;
        let command = BaseCommand::decode(
            frame
                .get(4..4 + command_size)
                .ok_or("fixture command length")?,
        )?;
        assert_eq!(command.r#type, Type::Connect as i32);
        let connect = command.connect.as_ref().ok_or("missing CONNECT body")?;
        assert_eq!(connect.protocol_version, Some(ProtocolVersion::V14 as i32));
        assert_eq!(
            connect
                .feature_flags
                .as_ref()
                .and_then(|flags| flags.supports_auth_refresh),
            Some(false)
        );
        let command = BaseCommand {
            r#type: Type::Error as i32,
            error: Some(CommandError {
                request_id: 0,
                error: ServerError::AuthenticationError as i32,
                message: "owned explicit refusal".into(),
            }),
            ..Default::default()
        }
        .encode_to_vec();
        stream.write_u32((command.len() + 4).try_into()?).await?;
        stream.write_u32(command.len().try_into()?).await?;
        stream.write_all(&command).await?;
        if time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_ok()
        {
            return Err("auth refusal was retried on the wire".into());
        }
        TestResult::Ok(())
    });
    let original = ByteBudget::try_new(1024 * 1024)?;
    let idle = original.used_bytes();
    let attempt = PulsarAttempt::new(&original, &config, CancellationToken::new()).await?;
    let result = time::timeout(
        Duration::from_secs(5),
        attempt.connect(
            &config,
            &PulsarProducerConfig::default(),
            Path::new(env!("CARGO_MANIFEST_DIR")),
        ),
    )
    .await?;
    assert!(matches!(
        result,
        Err(NorthwardError::AuthenticationFailed { .. })
    ));
    attempt.shutdown().await?;
    drop(attempt);
    peer.await??;
    assert_eq!(original.used_bytes(), idle);
    Ok(())
}

/// The real client negotiates refresh and answers repeated broker challenges on its control plane.
#[tokio::test]
async fn authenticated_connect_negotiates_v14_and_answers_broker_auth_challenges() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let config: PulsarConnectionConfig = serde_json::from_value(serde_json::json!({
        "serviceUrl": format!("pulsar://{}", listener.local_addr()?),
        "auth": {"mode": "token", "token": "owned-unit-token"},
        "maxAsyncTasks": 16, "maxBlockingTasks": 2
    }))?;
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let connect = read_command(&mut stream)
            .await?
            .connect
            .ok_or("missing native CONNECT")?;
        assert_eq!(connect.protocol_version, Some(ProtocolVersion::V14 as i32));
        assert_eq!(
            connect
                .feature_flags
                .and_then(|flags| flags.supports_auth_refresh),
            Some(true)
        );
        assert_eq!(connect.auth_method_name.as_deref(), Some("token"));
        assert_eq!(
            connect.auth_data.as_deref(),
            Some(b"owned-unit-token".as_slice())
        );
        write_command(
            &mut stream,
            BaseCommand {
                r#type: Type::Connected as i32,
                connected: Some(CommandConnected {
                    server_version: "owned-peer".into(),
                    protocol_version: Some(ProtocolVersion::V14 as i32),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await?;
        for _ in 0..2 {
            write_command(
                &mut stream,
                BaseCommand {
                    r#type: Type::AuthChallenge as i32,
                    auth_challenge: Some(CommandAuthChallenge {
                        challenge: Some(AuthData {
                            auth_method_name: Some("token".into()),
                            auth_data: Some(Vec::new()),
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await?;
            let command = loop {
                let command = read_command(&mut stream).await?;
                if command.r#type != Type::Ping as i32 {
                    break command;
                }
                write_command(
                    &mut stream,
                    BaseCommand {
                        r#type: Type::Pong as i32,
                        pong: Some(CommandPong {}),
                        ..Default::default()
                    },
                )
                .await?;
            };
            assert_eq!(command.r#type, Type::AuthResponse as i32);
            let response = command
                .auth_response
                .ok_or("missing native AUTH_RESPONSE")?;
            assert_eq!(response.protocol_version, Some(ProtocolVersion::V14 as i32));
            assert!(response.client_version.is_some());
            let data = response
                .response
                .ok_or("missing authentication response data")?;
            assert_eq!(data.auth_method_name.as_deref(), Some("token"));
            assert_eq!(
                data.auth_data.as_deref(),
                Some(b"owned-unit-token".as_slice())
            );
        }
        TestResult::Ok(())
    });
    let original = ByteBudget::try_new(1024 * 1024)?;
    let idle = original.used_bytes();
    let attempt = PulsarAttempt::new(&original, &config, CancellationToken::new()).await?;
    let client = time::timeout(
        Duration::from_secs(3),
        attempt.connect(
            &config,
            &PulsarProducerConfig::default(),
            Path::new(env!("CARGO_MANIFEST_DIR")),
        ),
    )
    .await??;
    time::timeout(Duration::from_secs(3), peer).await???;
    attempt.shutdown().await?;
    drop(client);
    drop(attempt);
    assert_eq!(original.used_bytes(), idle);
    Ok(())
}

/// Read one bounded native command from this test's independently owned socket.
async fn read_command(
    stream: &mut TcpStream,
) -> Result<BaseCommand, Box<dyn StdError + Send + Sync>> {
    let size = stream.read_u32().await? as usize;
    if !(4..=65536).contains(&size) {
        return Err("fixture frame length".into());
    }
    let mut bytes = vec![0u8; size];
    stream.read_exact(&mut bytes).await?;
    let command_size = u32::from_be_bytes(bytes[..4].try_into()?) as usize;
    Ok(BaseCommand::decode(
        bytes
            .get(4..4 + command_size)
            .ok_or("fixture command length")?,
    )?)
}

/// Send one complete command, preserving the independent peer's real frame boundary.
async fn write_command(stream: &mut TcpStream, command: BaseCommand) -> TestResult {
    let bytes = command.encode_to_vec();
    stream.write_u32((bytes.len() + 4).try_into()?).await?;
    stream.write_u32(bytes.len().try_into()?).await?;
    stream.write_all(&bytes).await?;
    Ok(())
}

/// Cancelling an actual unfinished handshake closes its stream and joins the same native scope.
#[tokio::test]
async fn cancelled_native_client_build_does_not_wait_for_an_unbounded_retry_or_handshake(
) -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let config: PulsarConnectionConfig = serde_json::from_value(serde_json::json!({
        "serviceUrl": format!("pulsar://{}", listener.local_addr()?), "maxAsyncTasks": 16, "maxBlockingTasks": 2
    }))?;
    let (accepted, observed) = oneshot::channel();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let size = stream.read_u32().await? as usize;
        if !(4..=65536).contains(&size) {
            return Err("fixture frame length".into());
        }
        let mut frame = vec![0u8; size];
        stream.read_exact(&mut frame).await?;
        accepted
            .send(())
            .map_err(|_| "handshake observer disappeared")?;
        let mut byte = [0u8];
        assert_eq!(
            time::timeout(Duration::from_secs(2), stream.read(&mut byte)).await??,
            0
        );
        TestResult::Ok(())
    });
    let original = ByteBudget::try_new(1024 * 1024)?;
    let idle = original.used_bytes();
    let cancel = CancellationToken::new();
    let attempt = PulsarAttempt::new(&original, &config, cancel.clone()).await?;
    let producer = PulsarProducerConfig::default();
    {
        let connected = attempt.connect(&config, &producer, Path::new(env!("CARGO_MANIFEST_DIR")));
        tokio::pin!(connected);
        tokio::select! {
            _ = &mut connected => return Err("unfinished handshake unexpectedly returned".into()),
            result = observed => result?,
        }
        cancel.cancel();
        assert!(matches!(
            time::timeout(Duration::from_secs(2), &mut connected).await?,
            Err(NorthwardError::NotConnected)
        ));
        attempt.shutdown().await?;
    }
    peer.await??;
    drop(attempt);
    assert_eq!(original.used_bytes(), idle);
    Ok(())
}
