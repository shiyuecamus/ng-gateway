//! Sole MC socket owner with exact original framing, deadline and send receipts.
use super::{
    native_io,
    write_guard::{Guarded, WriteBudget},
    ConnectionLifecycle, ConnectionTask, Reply, Request, RequestFailure,
};
use arc_swap::ArcSwapOption;
use bytes::BytesMut;
use chrono::Utc;
use ng_proto_mc::{frame::Boundary, transaction::Association};
use std::{io, sync::Arc, time::Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

impl ConnectionTask {
    /// Spawn the sole actual I/O owner; the supervised attempt retains and joins this handle.
    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(self.run())
    }

    /// Drive serial requests and reject unsolicited input while no transaction owns a reply.
    pub(super) async fn run(mut self) {
        let config = &self.session.config;
        let mut association =
            match Association::new(config.limits.format, config.limits.frame_bytes) {
                Ok(association) => association,
                Err(error) => {
                    tracing::error!(%error, "MC validated association could not initialize");
                    self.lifecycle.send_replace(ConnectionLifecycle::Failed);
                    return;
                }
            };
        let budget = Arc::new(ArcSwapOption::from(None));
        let mut stream = Guarded::new(
            self.stream,
            Arc::clone(&budget),
            self.session.cancel.clone(),
        );
        self.lifecycle.send_replace(ConnectionLifecycle::Active);
        let mut failed = false;
        loop {
            let mut unsolicited = [0u8; 1];
            let request = tokio::select! {
                biased;
                _ = self.session.cancel.cancelled() => break,
                incoming = stream.read(&mut unsolicited) => {
                    tracing::debug!(result = ?incoming, "MC transport ended or received an unowned reply");
                    failed = true;
                    break;
                },
                request = self.receiver.recv() => match request { Some(request) => request, None => break },
            };
            let Request {
                prepared,
                deadline,
                cancel,
                response,
                _slots,
                _bytes,
                _window,
            } = request;
            if cancel.is_cancelled() || response.is_closed() || Instant::now() >= deadline {
                let _ = response.send(Err(RequestFailure::unsent(
                    "original request ended before actual send",
                )));
                continue;
            }
            let bound = match association.begin(prepared, deadline, Instant::now()) {
                Ok(bound) => bound,
                Err(error) => {
                    let _ = response.send(Err(RequestFailure::unsent(error.to_string())));
                    failed = true;
                    break;
                }
            };
            let send_deadline = deadline.min(Instant::now() + config.write_timeout);
            budget.store(Some(Arc::new(WriteBudget {
                deadline: send_deadline,
                cancel: cancel.clone(),
            })));
            let mut written = 0usize;
            let exchange = async {
                let send = async {
                    while written < bound.bytes.len() {
                        let count = stream.write(&bound.bytes[written..]).await?;
                        if count == 0 {
                            return Err(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "MC send made no progress",
                            ));
                        }
                        written += count;
                    }
                    stream.flush().await?;
                    Ok::<_, io::Error>(())
                };
                tokio::time::timeout_at(send_deadline.into(), send)
                    .await
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::TimedOut, "MC original send budget elapsed")
                    })??;
                association.sent(Instant::now()).map_err(native_io)?;
                budget.store(None);
                let receive_deadline = deadline.min(Instant::now() + config.read_timeout);
                let receive = async {
                    let mut input = BytesMut::new();
                    loop {
                        match Boundary::inspect(&input, bound.expected, config.limits.frame_bytes)
                            .map_err(native_io)?
                        {
                            Boundary::More { needed } => {
                                let start = input.len();
                                input.resize(needed, 0);
                                stream.read_exact(&mut input[start..]).await?;
                            }
                            Boundary::Complete { .. } => {
                                let reply = association
                                    .complete(&input, Instant::now())
                                    .map_err(native_io)?;
                                let status = reply.status;
                                let payload_start = input.len() - reply.payload.len();
                                let payload = input.freeze().slice(payload_start..);
                                return Ok::<_, io::Error>(Reply {
                                    status,
                                    payload,
                                    received_at: Utc::now(),
                                });
                            }
                        }
                    }
                };
                tokio::time::timeout_at(receive_deadline.into(), receive)
                    .await
                    .map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::TimedOut,
                            "MC original receive budget elapsed",
                        )
                    })?
            };
            let result = tokio::select! {
                biased;
                _ = self.session.cancel.cancelled() => Err(io::Error::new(io::ErrorKind::Interrupted, "MC association cancelled")),
                _ = cancel.cancelled() => Err(io::Error::new(io::ErrorKind::Interrupted, "MC original request cancelled")),
                result = tokio::time::timeout_at(deadline.into(), exchange) => match result {
                    Ok(result) => result,
                    Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "MC original operation deadline elapsed")),
                },
            };
            budget.store(None);
            match result {
                Ok(reply) => {
                    let _ = response.send(Ok(reply));
                }
                Err(error) => {
                    association.fail();
                    let _ = response.send(Err(RequestFailure {
                        attempted: written != 0,
                        reason: error.to_string(),
                    }));
                    failed = true;
                    break;
                }
            }
            if association.exhausted() {
                break;
            }
        }
        // Dropping a partially written socket must never flush remaining control bytes.
        drop(stream);
        self.session.shutdown();
        while let Ok(request) = self.receiver.try_recv() {
            let _ = request.response.send(Err(RequestFailure::unsent(
                "MC owner stopped before dequeuing this request",
            )));
        }
        self.lifecycle.send_replace(if failed {
            ConnectionLifecycle::Failed
        } else {
            ConnectionLifecycle::Closed
        });
    }
}
