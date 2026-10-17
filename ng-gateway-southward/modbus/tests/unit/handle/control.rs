use super::ModbusHandle;
use crate::types::{ModbusChannel, ModbusDevice};
use crate::{
    connection::Connection,
    write::{Data, Write},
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
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_modbus::slave::Slave;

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

#[tokio::test]
async fn expired_partial_write_drops_the_native_buffer_before_releasing_lease(
) -> Result<(), Box<dyn Error>> {
    let (handle, device, probe) = fixture()?;
    let journal = Arc::new(control_context::JournalProbe::default());
    let context = control_context::context(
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
    let context = control_context::context(&device, binding()?, Duration::from_secs(1), None);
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
    let context = control_context::context(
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
        let context =
            control_context::context(&device, binding()?, Duration::from_millis(150), None);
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
        Arc::from([]),
        std::time::Instant::now() + Duration::from_millis(20),
        tokio_util::sync::CancellationToken::new(),
        Arc::new(ng_gateway_sdk::ingress::PendingIngressBudget::new(
            16 * 1024 * 1024,
        )),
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
        let context = control_context::context(&device, binding, Duration::from_secs(1), None);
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
