use super::ModbusHandle;
#[cfg(unix)]
use super::NorthwardReadResult;
use crate::types::{ModbusChannel, ModbusDevice};
use crate::{
    connection::Connection,
    write::{Data, Write},
};
#[cfg(unix)]
use ng_gateway_sdk::southward::transport::{
    noop::NoopSouthwardTransportMeter, stream::MeteredStream,
};
use ng_gateway_sdk::{
    collection::{CollectionContext, CollectionIdentity},
    control::{ControlOutcome, ControlSendPhase},
    control_binding::ControlBinding,
    error::DriverError,
    ingress::IngressGeneration,
    southward::{
        model::ConnectionPolicy,
        types::{CollectionType, ReportType, Status},
    },
};
use std::{
    error::Error,
    io,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
    time::Duration,
};
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_modbus::slave::Slave;
#[cfg(unix)]
use tokio_serial::{ClearBuffer, SerialPort, SerialPortBuilderExt, SerialStream};

#[path = "../../../../../ng-gateway-sdk/tests/support/control_context.rs"]
mod control_context;

#[derive(Debug, Default)]
struct Probe {
    bytes: Mutex<Vec<u8>>,
    resume: AtomicBool,
    dropped: AtomicBool,
    waker: futures::task::AtomicWaker,
}

#[derive(Debug)]
struct StalledTransport(Arc<Probe>);

impl Drop for StalledTransport {
    fn drop(&mut self) {
        self.0.dropped.store(true, Ordering::Release);
    }
}
impl AsyncRead for StalledTransport {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}
impl AsyncWrite for StalledTransport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut sent = self.0.bytes.lock().expect("test transport lock");
        if sent.is_empty() && !bytes.is_empty() {
            sent.push(bytes[0]);
            return Poll::Ready(Ok(1));
        }
        if self.0.resume.load(Ordering::Acquire) {
            sent.extend_from_slice(bytes);
            return Poll::Ready(Ok(bytes.len()));
        }
        self.0.waker.register(cx.waker());
        Poll::Pending
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fn fixture() -> Result<(ModbusHandle, ModbusDevice, Arc<Probe>), Box<dyn Error>> {
    let channel = ModbusChannel {
        id: 1,
        name: "test".into(),
        driver_id: 1,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Always,
        period: Some(1000),
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        config: serde_json::from_value(
            serde_json::json!({"connection":{"kind":"tcp","host":"127.0.0.1","port":1},"byteOrder":0,"wordOrder":0}),
        )?,
    };
    let handle = ModbusHandle::new(Arc::new(channel));
    let probe = Arc::new(Probe::default());
    handle.attach(Arc::new(Connection::tcp(
        StalledTransport(Arc::clone(&probe)),
        tokio_util::sync::CancellationToken::new(),
        32,
        32 * 1024 * 1024,
        None,
    )));
    let device = ModbusDevice {
        id: 1,
        channel_id: 1,
        device_name: "test".into(),
        device_type: "test".into(),
        status: Status::Enabled,
        slave_id: 1,
    };
    Ok((handle, device, probe))
}

fn write_plan() -> Write {
    Write {
        address: 0,
        data: Data::Register(123),
    }
}

fn binding() -> Result<ControlBinding, Box<dyn Error>> {
    Ok(ControlBinding {
        authority_id: control_context::authority_id(),
        footprints: crate::control::footprints(1, &[write_plan()])?,
        requires_termination: false,
        requires_release: false,
    })
}

#[cfg(unix)]
async fn read_rtu_word(handle: &ModbusHandle, attempt: u64) -> Result<u16, Box<dyn Error>> {
    let budget = ng_gateway_runtime::admission::ByteBudget::try_new(64 * 1024)?;
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            },
            attempt,
        },
        ng_gateway_sdk::collection::plan::CollectionPlan::new(std::iter::empty(), budget)?,
        std::time::Instant::now() + Duration::from_secs(2),
        tokio_util::sync::CancellationToken::new(),
    )?;
    let owner = handle.connection()?;
    let mut lease = owner
        .acquire(context.deadline(), context.cancellation(), 260)
        .await?;
    let reply = handle
        .read(
            &mut lease,
            &owner,
            crate::planner::Input {
                function: crate::planner::Function::HoldingRegisters,
                address: 0,
                quantity: 1,
            },
            Slave(1),
            &context,
        )
        .await?;
    let NorthwardReadResult::Registers(words) = reply else {
        return Err("RTU register response absent".into());
    };
    let [word] = words.as_slice() else {
        return Err("wrong RTU register count".into());
    };
    lease.complete();
    Ok(*word)
}

/// The production RTU owner exchanges real CRC-bearing frames on an already-open PTY.
#[cfg(unix)]
#[tokio::test]
#[ignore = "requires the digest-qualified libmodbus peer and an owned PTY pair"]
async fn independent_pty_rtu_read_write_readback_gap_and_owner_close() -> Result<(), Box<dyn Error>>
{
    let executable = std::env::var("NG_MODBUS_REFERENCE_PEER")?;
    let mut peer = tokio::process::Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/rtu_bridge.py"
        ))
        .arg(executable)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let mut lines = BufReader::new(peer.stdout.take().ok_or("missing native peer output")?).lines();
    let ready = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await??
        .ok_or("native RTU peer did not open the PTY")?;
    let ready: serde_json::Value = serde_json::from_str(&ready)?;
    assert_eq!(ready["mode"], "rtu");
    assert_eq!(ready["library"], "3.2.0");
    let path = ready["serial"]
        .as_str()
        .ok_or("owned slave PTY has no path")?;
    // Darwin PTYs have no baud-rate ioctl. The production connector still requires a real rate.
    let baud = if cfg!(target_os = "macos") { 0 } else { 9600 };
    let transport = tokio_serial::new(path, baud)
        .stop_bits(tokio_serial::StopBits::Two)
        .open_native_async()?;
    transport.clear(ClearBuffer::All)?;
    if cfg!(target_os = "macos") {
        peer.stdin
            .take()
            .ok_or("missing native peer startup signal")?
            .write_all(b"\n")
            .await?;
    }

    let (handle, device, _) = fixture()?;
    let gap = Duration::from_micros(4011);
    let owner = Arc::new(Connection::rtu(
        MeteredStream::new(transport, Arc::new(NoopSouthwardTransportMeter)),
        tokio_util::sync::CancellationToken::new(),
        32,
        32 * 1024 * 1024,
        None,
        gap,
    ));
    handle.attach(Arc::clone(&owner));
    assert_eq!(read_rtu_word(&handle, 1).await?, 0);
    let grant =
        control_context::Input::new()?.context(&device, binding()?, Duration::from_secs(2), None);
    let (written, readback) = tokio::join!(
        biased;
        handle.dispatch_writes(Slave(1), vec![write_plan()], grant, ControlSendPhase::Action),
        read_rtu_word(&handle, 2),
    );
    let written = written?;
    assert!(matches!(written,
        ControlOutcome::ServiceAccepted { response: Some(evidence) }
            if evidence["acceptedRequests"] == 1 && evidence["notAttemptedRequests"] == 0
    ));
    assert_eq!(readback?, 123);
    assert!(handle.detach().is_some());
    owner.close().await;
    assert!(!owner.available().await);

    let (requests, retired) = tokio::time::timeout(Duration::from_secs(5), async {
        let mut requests = Vec::new();
        while let Some(line) = lines.next_line().await? {
            let value: serde_json::Value = serde_json::from_str(&line)?;
            if value["active"] == 0 {
                return Ok::<_, Box<dyn Error>>((requests, value));
            }
            if value.get("function").is_some() {
                requests.push(value);
            }
        }
        Err("native peer closed without a retirement report".into())
    })
    .await??;
    let [before, write, after] = requests.as_slice() else {
        return Err("wrong RTU wire count".into());
    };
    assert_eq!(
        (
            before["function"].as_u64(),
            write["function"].as_u64(),
            after["function"].as_u64()
        ),
        (Some(3), Some(6), Some(3))
    );
    assert!(requests.iter().all(|request| request["address"] == 0));
    assert_eq!(write["quantityOrValue"], 123);
    assert_eq!(retired["reads"], 2);
    assert_eq!(retired["writes"], 1);
    for pair in requests.windows(2) {
        let first = pair[0]["atNs"]
            .as_u64()
            .ok_or("missing first native timestamp")?;
        let next = pair[1]["atNs"]
            .as_u64()
            .ok_or("missing next native timestamp")?;
        assert!(next
            .checked_sub(first)
            .is_some_and(|observed| Duration::from_nanos(observed) >= gap));
    }
    assert!(tokio::time::timeout(Duration::from_secs(5), peer.wait())
        .await??
        .success());
    eprintln!(
        "native libmodbus owned PTY: {}",
        serde_json::json!({"requests": requests, "retired": retired})
    );
    Ok(())
}

/// An RTU deadline retires the written request without a confirmed write or a replay.
#[cfg(unix)]
#[tokio::test]
async fn timed_out_rtu_write_is_indeterminate_after_exactly_one_wire_request(
) -> Result<(), Box<dyn Error>> {
    let (mut peer, transport) = SerialStream::pair()?;
    let (handle, device, _) = fixture()?;
    let owner = Arc::new(Connection::rtu(
        MeteredStream::new(transport, Arc::new(NoopSouthwardTransportMeter)),
        tokio_util::sync::CancellationToken::new(),
        32,
        32 * 1024 * 1024,
        None,
        Duration::from_micros(4011),
    ));
    handle.attach(Arc::clone(&owner));
    let grant = control_context::Input::new()?.context(
        &device,
        binding()?,
        Duration::from_millis(250),
        None,
    );
    let read_request = async {
        let mut frame = [0u8; 8];
        peer.read_exact(&mut frame).await?;
        Ok::<_, io::Error>(frame)
    };
    let (outcome, frame) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            handle.dispatch_writes(
                Slave(1),
                vec![write_plan()],
                grant,
                ControlSendPhase::Action
            ),
            read_request,
        )
    })
    .await?;
    assert_eq!(frame?, [1, 6, 0, 0, 0, 123, 0xc9, 0xe9]);
    assert!(matches!(
        outcome?,
        ControlOutcome::Indeterminate { evidence: Some(evidence), .. }
            if evidence["acceptedRequests"] == 0 && evidence["indeterminateRequests"] == 1
    ));
    assert!(owner.cancellation().is_cancelled() && !owner.available().await);
    let later = control_context::Input::new()?.context(
        &device,
        binding()?,
        Duration::from_millis(250),
        None,
    );
    assert!(matches!(
        handle
            .dispatch_writes(
                Slave(1),
                vec![write_plan()],
                later,
                ControlSendPhase::Action
            )
            .await,
        Err(DriverError::ServiceUnavailable)
    ));
    assert!(!matches!(
        tokio::time::timeout(Duration::from_millis(100), peer.read(&mut [0; 1])).await,
        Ok(Ok(count)) if count > 0
    ));
    Ok(())
}

#[tokio::test]
async fn expired_partial_write_drops_the_native_buffer_before_releasing_lease(
) -> Result<(), Box<dyn Error>> {
    let (handle, device, probe) = fixture()?;
    let journal = Arc::new(control_context::JournalProbe::default());
    let context = control_context::Input::new()
        .expect("standalone original control input")
        .context(
            &device,
            binding()?,
            Duration::from_millis(100),
            Some(Arc::clone(&journal)),
        );
    assert!(matches!(
        handle
            .dispatch_writes(
                Slave(1),
                vec![write_plan()],
                context,
                ControlSendPhase::ParameterWrite
            )
            .await,
        Ok(ControlOutcome::Indeterminate { .. })
    ));
    assert_eq!(journal.dispatches.load(Ordering::Acquire), 1);
    assert_eq!(probe.bytes.lock().expect("test bytes").len(), 1);
    assert!(
        probe.dropped.load(Ordering::Acquire),
        "buffered native transport must already be destroyed"
    );
    assert!(!handle.connection()?.available().await);
    probe.resume.store(true, Ordering::Release);
    probe.waker.wake();
    let context = control_context::Input::new()
        .expect("standalone original control input")
        .context(&device, binding()?, Duration::from_secs(1), None);
    assert!(matches!(
        handle
            .dispatch_writes(
                Slave(1),
                vec![write_plan()],
                context,
                ControlSendPhase::ParameterWrite
            )
            .await,
        Err(DriverError::ServiceUnavailable)
    ));
    assert_eq!(
        probe.bytes.lock().expect("test bytes").len(),
        1,
        "a later operation cannot flush the old buffered request"
    );
    Ok(())
}

#[tokio::test]
async fn invalid_later_parameter_prevents_the_entire_batch_from_being_dispatched(
) -> Result<(), Box<dyn Error>> {
    let (handle, device, probe) = fixture()?;
    let journal = Arc::new(control_context::JournalProbe::default());
    let context = control_context::Input::new()
        .expect("standalone original control input")
        .context(
            &device,
            binding()?,
            Duration::from_secs(1),
            Some(Arc::clone(&journal)),
        );
    let invalid = Write {
        address: 0,
        data: Data::Registers(Vec::new()),
    };
    assert!(matches!(
        handle
            .dispatch_writes(
                Slave(1),
                vec![write_plan(), invalid],
                context,
                ControlSendPhase::Action
            )
            .await,
        Err(DriverError::ValidationError(_))
    ));
    assert_eq!(journal.dispatches.load(Ordering::Acquire), 0);
    assert!(probe.bytes.lock().expect("test bytes").is_empty());
    Ok(())
}

#[tokio::test]
async fn accepted_prefix_survives_rejection_or_transport_loss_without_sending_the_tail(
) -> Result<(), Box<dyn Error>> {
    for reject in [true, false] {
        let (handle, device, _) = fixture()?;
        let (transport, mut peer) = tokio::io::duplex(1024);
        handle.attach(Arc::new(Connection::tcp(
            transport,
            tokio_util::sync::CancellationToken::new(),
            32,
            32 * 1024 * 1024,
            None,
        )));
        let context = control_context::Input::new()
            .expect("standalone original control input")
            .context(&device, binding()?, Duration::from_millis(150), None);
        let server = async {
            let mut request = [0u8; 12];
            peer.read_exact(&mut request).await?;
            peer.write_all(&request).await?;
            peer.read_exact(&mut request).await?;
            if reject {
                let response = [request[0], request[1], 0, 0, 0, 3, 1, 0x86, 2];
                peer.write_all(&response).await?;
            }
            Ok::<_, io::Error>(peer)
        };
        let (outcome, peer) = tokio::join!(
            handle.dispatch_writes(
                Slave(1),
                vec![write_plan(), write_plan(), write_plan()],
                context,
                ControlSendPhase::Action
            ),
            server
        );
        let mut peer = peer?;
        let evidence = match outcome? {
            ControlOutcome::PartialServiceAcceptance { evidence } if reject => evidence,
            ControlOutcome::Indeterminate {
                evidence: Some(evidence),
                ..
            } if !reject => evidence,
            _ => return Err("incorrect aggregate Modbus certainty".into()),
        };
        assert_eq!(evidence["acceptedRequests"], 1);
        assert_eq!(evidence["notAttemptedRequests"], 1);
        assert_eq!(evidence["indeterminateRequests"], usize::from(!reject));
        if reject {
            assert!(handle.connection()?.available().await);
            assert!(
                tokio::time::timeout(Duration::from_millis(20), peer.read(&mut [0; 1]))
                    .await
                    .is_err()
            );
        } else {
            assert!(!handle.connection()?.available().await);
            assert_eq!(peer.read(&mut [0; 1]).await?, 0);
        }
    }
    Ok(())
}

#[tokio::test]
async fn interrupted_poll_destroys_the_partial_transport_before_any_reuse(
) -> Result<(), Box<dyn Error>> {
    let (handle, _, probe) = fixture()?;
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            },
            attempt: 1,
        },
        ng_gateway_sdk::collection::plan::CollectionPlan::new(std::iter::empty(), {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })?,
        std::time::Instant::now() + Duration::from_millis(20),
        tokio_util::sync::CancellationToken::new(),
    )?;
    let connection = handle.connection()?;
    let mut lease = connection
        .acquire(context.deadline(), context.cancellation(), 260)
        .await?;
    let result = handle
        .read(
            &mut lease,
            &connection,
            crate::planner::Input {
                function: crate::planner::Function::HoldingRegisters,
                address: 0,
                quantity: 1,
            },
            Slave(1),
            &context,
        )
        .await;
    drop(lease);
    assert!(matches!(result, Err(DriverError::Timeout(_))));
    assert!(probe.dropped.load(Ordering::Acquire));
    assert!(!connection.available().await);
    let transmitted = probe.bytes.lock().map_err(|_| "probe poisoned")?.len();
    assert_eq!(transmitted, 1);
    probe.resume.store(true, Ordering::Release);
    probe.waker.wake();
    tokio::task::yield_now().await;
    assert_eq!(probe.bytes.lock().map_err(|_| "probe poisoned")?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn wrong_native_echo_never_becomes_service_acceptance_in_release_builds(
) -> Result<(), Box<dyn Error>> {
    for mode in 0..3 {
        let (handle, device, _) = fixture()?;
        let (transport, mut peer) = tokio::io::duplex(1024);
        handle.attach(Arc::new(Connection::tcp(
            transport,
            tokio_util::sync::CancellationToken::new(),
            32,
            32 * 1024 * 1024,
            None,
        )));
        let plan = if mode == 2 {
            Write {
                address: 0,
                data: Data::Registers(vec![123, 456]),
            }
        } else {
            write_plan()
        };
        let binding = ControlBinding {
            authority_id: control_context::authority_id(),
            footprints: crate::control::footprints(1, std::slice::from_ref(&plan))?,
            requires_termination: false,
            requires_release: false,
        };
        let context = control_context::Input::new()
            .expect("standalone original control input")
            .context(&device, binding, Duration::from_secs(1), None);
        let server = async {
            let mut header = [0u8; 7];
            peer.read_exact(&mut header).await?;
            let length = usize::from(u16::from_be_bytes([header[4], header[5]])) - 1;
            let mut pdu = vec![0u8; length];
            peer.read_exact(&mut pdu).await?;
            let mut response = Vec::from(header);
            response[4..6].copy_from_slice(&6u16.to_be_bytes());
            if mode == 0 {
                pdu[2] ^= 1;
            }
            if mode == 1 {
                pdu[4] ^= 1;
            }
            if mode == 2 {
                pdu[3..5].copy_from_slice(&1u16.to_be_bytes());
            }
            response.extend_from_slice(&pdu[..5]);
            peer.write_all(&response).await?;
            Ok::<_, io::Error>(peer)
        };
        let (result, peer) = tokio::join!(
            handle.dispatch_writes(Slave(1), vec![plan], context, ControlSendPhase::Action),
            server
        );
        let mut peer = peer?;
        assert!(
            matches!(result?, ControlOutcome::Indeterminate { evidence: Some(evidence), .. } if evidence["acceptedRequests"] == 0 && evidence["indeterminateRequests"] == 1)
        );
        assert!(!handle.connection()?.available().await);
        assert_eq!(peer.read(&mut [0; 1]).await?, 0);
    }
    Ok(())
}
