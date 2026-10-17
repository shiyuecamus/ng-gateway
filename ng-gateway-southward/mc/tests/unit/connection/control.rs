//! Fault-injected real binary frames preserve original deadlines and write certainty.

use super::*;
use ng_proto_mc::{
    device::{Address, Addressing},
    frame::Format,
    planner::WriteSpec,
};
use std::{
    error::Error,
    io,
    pin::Pin,
    str::FromStr,
    task::{Context, Poll},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadBuf};

fn config(format: Format) -> Arc<ConnectionConfig> {
    Arc::new(ConnectionConfig {
        limits: Limits {
            format,
            addressing: if format == Format::OneE {
                Addressing::Legacy
            } else {
                Addressing::Standard
            },
            frame_bytes: 4096,
            batch_words: 1,
            batch_bits: 1,
            random_read_items: 192,
            random_write_weight: 1920,
            random_bit_items: 188,
            items: 4096,
            retained_bytes: 8 * 1024 * 1024,
            frames: 4096,
        },
        route: Route {
            network: 0,
            pc: 0xff,
            module_io: 0x03ff,
            station: 0,
        },
        monitoring_timer: 16,
        read_timeout: Duration::from_secs(2),
        write_timeout: Duration::from_secs(2),
        queue_items: 2,
        queue_bytes: 8192,
    })
}

fn writes(session: &Connection, heads: &[u32]) -> DriverResult<PreparedWrites> {
    let specs = heads
        .iter()
        .map(|head| {
            Ok(WriteSpec {
                address: Address::from_str(&format!("D{head}")).map_err(configuration)?,
                value: Bytes::from_static(&[1, 0]),
            })
        })
        .collect::<DriverResult<Vec<_>>>()?;
    session.prepare_writes(&specs)
}

async fn request_bytes(peer: &mut tokio::io::DuplexStream, format: Format) -> io::Result<Vec<u8>> {
    let mut bytes = vec![
        0;
        match format {
            Format::OneE => 14,
            Format::ThreeE => 23,
            Format::FourE => 27,
        }
    ];
    peer.read_exact(&mut bytes).await?;
    Ok(bytes)
}

fn ack(format: Format, request: &[u8], status: u16) -> Vec<u8> {
    match format {
        Format::OneE => vec![0x83, status as u8],
        Format::ThreeE => vec![
            0xd0,
            0,
            0,
            0xff,
            0xff,
            3,
            0,
            2,
            0,
            status as u8,
            (status >> 8) as u8,
        ],
        Format::FourE => vec![
            0xd4,
            0,
            request[2],
            request[3],
            0,
            0,
            0,
            0xff,
            0xff,
            3,
            0,
            2,
            0,
            status as u8,
            (status >> 8) as u8,
        ],
    }
}

#[tokio::test]
async fn a_control_expiring_behind_a_pending_response_never_reaches_the_transport(
) -> Result<(), Box<dyn Error>> {
    let (transport, mut peer) = tokio::io::duplex(1024);
    let (session, event_loop) = Connection::with_stream(config(Format::ThreeE), transport)?;
    let runner = event_loop.spawn();
    assert!(session.wait_for_active().await);
    let first = tokio::spawn({
        let session = Arc::clone(&session);
        async move {
            let prepared = writes(&session, &[100])?;
            Ok::<_, DriverError>(
                session
                    .send_prepared_writes(
                        prepared,
                        Instant::now() + Duration::from_secs(2),
                        CancellationToken::new(),
                    )
                    .await,
            )
        }
    });
    let request = request_bytes(&mut peer, Format::ThreeE).await?;
    let expired = session
        .send_prepared_writes(
            writes(&session, &[200])?,
            Instant::now() + Duration::from_millis(50),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(
        expired.frames.as_slice(),
        [WriteFrameResult::NotAttempted]
    ));
    peer.write_all(&ack(Format::ThreeE, &request, 0)).await?;
    assert!(matches!(
        first.await??.frames.as_slice(),
        [WriteFrameResult::Acknowledged]
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), peer.read(&mut [0; 1]))
            .await
            .is_err()
    );
    session.shutdown();
    tokio::time::timeout(Duration::from_secs(1), runner).await??;
    assert_eq!(peer.read(&mut [0; 1]).await?, 0);
    assert_eq!(session.slots.available_permits(), 2);
    assert_eq!(session.bytes.available_permits(), 8192);
    Ok(())
}

#[tokio::test]
async fn cancelled_partial_control_send_drops_transport_without_flushing_the_remainder(
) -> Result<(), Box<dyn Error>> {
    let (transport, mut peer) = tokio::io::duplex(1);
    let (session, event_loop) = Connection::with_stream(config(Format::ThreeE), transport)?;
    let runner = event_loop.spawn();
    assert!(session.wait_for_active().await);
    let report = session
        .send_prepared_writes(
            writes(&session, &[100])?,
            Instant::now() + Duration::from_millis(50),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(
        report.frames.as_slice(),
        [WriteFrameResult::Indeterminate { .. }]
    ));
    runner.await?;
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).await?;
    assert_eq!(bytes, [0x50]);
    Ok(())
}

#[tokio::test]
async fn accepted_frame_prefix_survives_rejection_or_missing_reply() -> Result<(), Box<dyn Error>> {
    for format in [Format::OneE, Format::ThreeE, Format::FourE] {
        for reject in [true, false] {
            let (transport, mut peer) = tokio::io::duplex(1024);
            let (session, event_loop) = Connection::with_stream(config(format), transport)?;
            let runner = event_loop.spawn();
            assert!(session.wait_for_active().await);
            let operation = tokio::spawn({
                let session = Arc::clone(&session);
                async move {
                    let prepared = writes(&session, &[100, 200, 300])?;
                    Ok::<_, DriverError>(
                        session
                            .send_prepared_writes(
                                prepared,
                                Instant::now() + Duration::from_millis(100),
                                CancellationToken::new(),
                            )
                            .await,
                    )
                }
            });
            let first = request_bytes(&mut peer, format).await?;
            peer.write_all(&ack(format, &first, 0)).await?;
            let second = request_bytes(&mut peer, format).await?;
            if format == Format::FourE {
                assert_ne!(&first[2..4], &second[2..4]);
            }
            if reject {
                peer.write_all(&ack(
                    format,
                    &second,
                    if format == Format::OneE { 0x51 } else { 0xc051 },
                ))
                .await?;
            }
            let outcome = crate::control::outcome(operation.await??)?;
            let evidence =
                match outcome {
                    ng_gateway_sdk::control::ControlOutcome::PartialServiceAcceptance {
                        evidence,
                    } if reject => evidence,
                    ng_gateway_sdk::control::ControlOutcome::Indeterminate {
                        evidence: Some(evidence),
                        ..
                    } if !reject => evidence,
                    _ => return Err("incorrect MC batch certainty".into()),
                };
            assert_eq!(evidence["acceptedRequests"], 1);
            assert_eq!(evidence["notAttemptedRequests"], 1);
            assert_eq!(evidence["indeterminateRequests"], usize::from(!reject));
            if reject {
                assert!(
                    tokio::time::timeout(Duration::from_millis(20), peer.read(&mut [0; 1]))
                        .await
                        .is_err()
                );
            }
            session.shutdown();
            runner.await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn legacy_abnormal_code_completes_without_waiting_for_success_data(
) -> Result<(), Box<dyn Error>> {
    let (transport, mut peer) = tokio::io::duplex(1024);
    let (session, event_loop) = Connection::with_stream(config(Format::OneE), transport)?;
    let runner = event_loop.spawn();
    assert!(session.wait_for_active().await);
    let operation = tokio::spawn({
        let session = Arc::clone(&session);
        async move {
            let specs = [ReadSpec {
                address: Address::from_str("D100").map_err(configuration)?,
                value_bytes: 2,
            }];
            session
                .read(
                    &specs,
                    Instant::now() + Duration::from_secs(2),
                    CancellationToken::new(),
                )
                .await
        }
    });
    let mut request = [0; 12];
    peer.read_exact(&mut request).await?;
    assert_eq!(request[0], 1);
    peer.write_all(&[0x81, 0x5b, 0x51]).await?;
    let result = tokio::time::timeout(Duration::from_millis(200), operation).await???;
    assert_eq!(
        result[0].0.status,
        ng_proto_mc::planner::ReadStatus::Rejected(Status {
            code: 0x5b,
            abnormal: Some(0x51)
        })
    );
    assert!(result[0].0.value.is_none());
    assert!(result[0].1.is_none());
    session.shutdown();
    runner.await?;
    Ok(())
}

#[tokio::test]
async fn foreign_route_serial_or_command_never_accepts_an_original_control(
) -> Result<(), Box<dyn Error>> {
    for format in [Format::OneE, Format::ThreeE, Format::FourE] {
        let (transport, mut peer) = tokio::io::duplex(1024);
        let (session, event_loop) = Connection::with_stream(config(format), transport)?;
        let runner = event_loop.spawn();
        assert!(session.wait_for_active().await);
        let operation = tokio::spawn({
            let session = Arc::clone(&session);
            async move {
                let prepared = writes(&session, &[100, 200])?;
                Ok::<_, DriverError>(
                    session
                        .send_prepared_writes(
                            prepared,
                            Instant::now() + Duration::from_secs(2),
                            CancellationToken::new(),
                        )
                        .await,
                )
            }
        });
        let request = request_bytes(&mut peer, format).await?;
        let mut reply = ack(format, &request, 0);
        match format {
            Format::OneE => reply[0] = 0x82,
            Format::ThreeE => reply[2] = 1,
            Format::FourE => reply[2] ^= 1,
        }
        peer.write_all(&reply).await?;
        let report = operation.await??;
        assert!(matches!(
            report.frames.as_slice(),
            [
                WriteFrameResult::Indeterminate { .. },
                WriteFrameResult::NotAttempted
            ]
        ));
        runner.await?;
        assert_eq!(peer.read(&mut [0; 1]).await?, 0);
    }
    Ok(())
}

#[tokio::test]
async fn aborting_the_awaiting_caller_revokes_a_partially_sent_native_request(
) -> Result<(), Box<dyn Error>> {
    let (transport, mut peer) = tokio::io::duplex(1);
    let (session, event_loop) = Connection::with_stream(config(Format::ThreeE), transport)?;
    let runner = event_loop.spawn();
    assert!(session.wait_for_active().await);
    let operation = tokio::spawn({
        let session = Arc::clone(&session);
        async move {
            let prepared = writes(&session, &[100])?;
            Ok::<_, DriverError>(
                session
                    .send_prepared_writes(
                        prepared,
                        Instant::now() + Duration::from_secs(2),
                        CancellationToken::new(),
                    )
                    .await,
            )
        }
    });
    // The first octet proves the actual owner entered the send boundary.
    tokio::time::timeout(Duration::from_secs(1), async {
        while session.window.available_permits() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    operation.abort();
    assert!(operation.await.is_err());
    runner.await?;
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).await?;
    assert!(bytes.len() <= 1);
    Ok(())
}

/// A deterministic scheduler preemption inside an otherwise-ready write poll.
struct Preempted {
    inner: tokio::io::DuplexStream,
    slept: bool,
}
impl AsyncRead for Preempted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buffer)
    }
}
impl AsyncWrite for Preempted {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, &bytes[..bytes.len().min(1)]);
        if matches!(result, Poll::Ready(Ok(1))) && !self.slept {
            self.slept = true;
            std::thread::sleep(Duration::from_millis(100));
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn original_deadline_fences_every_ready_transport_write_poll() -> Result<(), Box<dyn Error>> {
    let (transport, mut peer) = tokio::io::duplex(1024);
    let (session, event_loop) = Connection::with_stream(
        config(Format::ThreeE),
        Preempted {
            inner: transport,
            slept: false,
        },
    )?;
    let runner = event_loop.spawn();
    assert!(session.wait_for_active().await);
    let report = session
        .send_prepared_writes(
            writes(&session, &[100])?,
            Instant::now() + Duration::from_millis(50),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(
        report.frames.as_slice(),
        [WriteFrameResult::Indeterminate { .. }]
    ));
    runner.await?;
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).await?;
    assert_eq!(bytes, [0x50]);
    Ok(())
}
