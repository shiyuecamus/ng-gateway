use super::harness::{create_association, requests::empty_response};
use crate::{
    app::parse::options::ParseOptions,
    link::reader::LinkModes,
    master::{
        control::OwnedMaster, task::MasterTask, AssociationHandler, AssociationInformation,
        MasterChannel, MasterChannelType, ReadHandler,
    },
    util::{phys::PhysLayer, session::Enabled},
};
use crate::{
    app::{
        control::CommandStatus, format::write::start_response, variations::Group41Var1,
        ControlField, FunctionCode, Iin, ResponseFunction, Sequence,
    },
    link::{EndpointAddress, LinkErrorMode},
    master::{
        control::{ControlEvent, ControlGate, ControlOptions},
        AssociationConfig, Classes, CommandBuilder, CommandError, CommandHeaders, CommandMode,
        CommandSupport, MasterChannelConfig, ReadRequest, TaskError,
    },
};
use scursor::WriteCursor;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use std::{
    io,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_util::sync::CancellationToken;

#[cfg(feature = "unstable")]
use crate::{
    app::{ConnectStrategy, NullListener},
    link::LinkReadMode,
    master::{MasterBuilder, UdpMasterBuilder},
    tcp::EndpointList,
};
#[cfg(feature = "unstable")]
use tokio::net::{TcpListener, UdpSocket};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
struct Gate {
    events: Arc<Mutex<Vec<ControlEvent>>>,
    deny_operate: bool,
    delay_operate: bool,
}
impl ControlGate for Gate {
    fn record(
        &mut self,
        event: ControlEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), TaskError>> + Send + '_>> {
        Box::pin(async move {
            self.events
                .lock()
                .expect("test journal")
                .push(event.clone());
            if matches!(event, ControlEvent::BeforeSend(FunctionCode::Operate)) {
                if self.deny_operate {
                    return Err(TaskError::ControlGateDenied);
                }
                if self.delay_operate {
                    std::future::pending::<()>().await;
                }
            }
            Ok(())
        })
    }
}
fn options(
    events: Arc<Mutex<Vec<ControlEvent>>>,
    timeout: Duration,
    deny_operate: bool,
    delay_operate: bool,
) -> ControlOptions {
    ControlOptions::new(
        (tokio::time::Instant::now() + timeout).into_std(),
        CancellationToken::new(),
        Box::new(Gate {
            events,
            deny_operate,
            delay_operate,
        }),
    )
}
fn commands(values: &[(u16, i32)]) -> CommandHeaders {
    let mut builder = CommandBuilder::new();
    for (index, value) in values {
        builder.add_u16(Group41Var1::new(*value), *index);
    }
    builder.build()
}
fn response(sequence: u8, values: &[(u16, i32, CommandStatus)]) -> Vec<u8> {
    let items: Vec<_> = values
        .iter()
        .map(|(index, value, status)| {
            (
                Group41Var1 {
                    value: *value,
                    status: *status,
                },
                *index,
            )
        })
        .collect();
    let mut buffer = [0u8; 256];
    let mut cursor = WriteCursor::new(&mut buffer);
    let mut header = start_response(
        ControlField::response(Sequence::new(sequence), true, true, false),
        ResponseFunction::Response,
        Iin::default(),
        &mut cursor,
    )
    .expect("response header");
    header
        .write_prefixed_items(items.iter())
        .expect("test command response");
    cursor.written().to_vec()
}

#[tokio::test]
async fn expired_queued_control_never_reaches_the_host_grant_or_writer() -> TestResult {
    let mut harness = create_association(AssociationConfig::quiet()).await;
    let mut association = harness.association.clone();
    let read = tokio::spawn(async move {
        association
            .read(ReadRequest::class_scan(Classes::all()), read_options())
            .await
    });
    assert_eq!(harness.pop_write().await[1], FunctionCode::Read as u8);
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut association = harness.association.clone();
    let control = options(Arc::clone(&events), Duration::from_millis(20), false, false);
    let command = tokio::spawn(async move {
        association
            .operate(CommandMode::DirectOperate, commands(&[(7, 42)]), control)
            .await
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    harness
        .process_response(empty_response(Sequence::new(0)))
        .await;
    read.await??;
    assert!(matches!(
        command.await?,
        Err(CommandError::Task(TaskError::ControlExpiredBeforeSend))
    ));
    assert!(events.lock().expect("test journal").is_empty());
    harness.assert_no_events();
    drop(harness.association);
    drop(harness.master);
    harness.task.await?;
    Ok(())
}

#[tokio::test]
async fn dropped_queued_read_never_becomes_a_late_native_request() -> TestResult {
    let mut harness = create_association(AssociationConfig::quiet()).await;
    let mut first = harness.association.clone();
    let busy = tokio::spawn(async move {
        first
            .read(ReadRequest::class_scan(Classes::all()), read_options())
            .await
    });
    assert_eq!(harness.pop_write().await[1], FunctionCode::Read as u8);
    let mut second = harness.association.clone();
    let abandoned = tokio::spawn(async move {
        second
            .read(ReadRequest::class_scan(Classes::class123()), read_options())
            .await
    });
    tokio::task::yield_now().await;
    abandoned.abort();
    assert!(abandoned
        .await
        .expect_err("abandoned read must end")
        .is_cancelled());
    harness
        .process_response(empty_response(Sequence::new(0)))
        .await;
    busy.await??;
    tokio::time::sleep(Duration::from_millis(20)).await;
    harness.assert_no_events();
    drop(harness.association);
    drop(harness.master);
    harness.task.await?;
    Ok(())
}

#[tokio::test]
async fn solicited_read_caps_apply_before_admission_and_confirmation() -> TestResult {
    for (fragments, bytes, first_allowed) in [(1, 8, true), (2, 3, false)] {
        let mut harness = create_association(AssociationConfig::quiet()).await;
        let mut association = harness.association.clone();
        let options = crate::master::ReadOptions::new(
            std::time::Instant::now() + Duration::from_secs(1),
            CancellationToken::new(),
            fragments,
            bytes,
        )?;
        let read = tokio::spawn(async move {
            association
                .read(ReadRequest::class_scan(Classes::all()), options)
                .await
        });
        harness.pop_write().await;
        harness.process_response(vec![0xa0, 0x81, 0, 0]).await;
        if first_allowed {
            assert_eq!(harness.pop_write().await, vec![0xc0, 0]);
            harness.process_response(vec![0x61, 0x81, 0, 0]).await;
        }
        assert!(matches!(read.await?, Err(TaskError::ReadResponseLimit)));
        harness.assert_no_events();
        drop(harness.association);
        drop(harness.master);
        harness.task.await?;
    }
    Ok(())
}

#[tokio::test]
async fn continuation_cannot_renew_the_original_read_deadline() -> TestResult {
    let mut harness = create_association(AssociationConfig::quiet()).await;
    let mut association = harness.association.clone();
    let options = crate::master::ReadOptions::new(
        std::time::Instant::now() + Duration::from_millis(80),
        CancellationToken::new(),
        4,
        1024,
    )?;
    let read = tokio::spawn(async move {
        association
            .read(ReadRequest::class_scan(Classes::all()), options)
            .await
    });
    harness.pop_write().await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    harness.process_response(vec![0xa0, 0x81, 0, 0]).await;
    assert_eq!(harness.pop_write().await, vec![0xc0, 0]);
    assert!(matches!(
        tokio::time::timeout(Duration::from_millis(70), read).await??,
        Err(TaskError::ReadInterrupted)
    ));
    harness.assert_no_events();
    drop(harness.association);
    drop(harness.master);
    harness.task.await?;
    Ok(())
}

#[tokio::test]
async fn select_confirmation_requires_a_separate_operate_grant_under_the_same_deadline(
) -> TestResult {
    for delay in [false, true] {
        let mut harness = create_association(AssociationConfig::quiet()).await;
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut association = harness.association.clone();
        let control = options(
            Arc::clone(&events),
            Duration::from_millis(100),
            !delay,
            delay,
        );
        let command = tokio::spawn(async move {
            association
                .operate(
                    CommandMode::SelectBeforeOperate,
                    commands(&[(7, 42)]),
                    control,
                )
                .await
        });
        assert_eq!(
            harness.pop_write().await,
            vec![0xC0, 3, 41, 1, 0x28, 1, 0, 7, 0, 42, 0, 0, 0, 0]
        );
        harness
            .process_response(response(0, &[(7, 42, CommandStatus::Success)]))
            .await;
        let error = command
            .await?
            .expect_err("Operate cannot pass denied or expired grant");
        if delay {
            // The original request already wrote Select. The original caller budget
            // now terminates the whole native waiter; confirmed selection remains journaled.
            assert!(matches!(
                error,
                CommandError::Task(TaskError::ControlInterrupted)
            ));
        } else {
            assert!(matches!(
                error,
                CommandError::Task(TaskError::ControlGateDenied)
            ));
        }
        let observed = events.lock().expect("test journal").clone();
        assert!(matches!(
            observed.as_slice(),
            [
                ControlEvent::BeforeSend(FunctionCode::Select),
                ControlEvent::Selected(_),
                ControlEvent::BeforeSend(FunctionCode::Operate)
            ]
        ));
        harness.assert_no_events();
        drop(harness.association);
        drop(harness.master);
        harness.task.await?;
    }
    Ok(())
}

#[tokio::test]
async fn matched_mixed_statuses_and_verified_prefix_are_retained() -> TestResult {
    for malformed in [false, true] {
        let mut harness = create_association(AssociationConfig::quiet()).await;
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut association = harness.association.clone();
        let control = options(events, Duration::from_secs(1), false, false);
        let command = tokio::spawn(async move {
            association
                .operate(
                    CommandMode::DirectOperate,
                    commands(&[(7, 42), (8, 84)]),
                    control,
                )
                .await
        });
        assert_eq!(
            harness.pop_write().await[1],
            FunctionCode::DirectOperate as u8
        );
        harness
            .process_response(response(
                0,
                &[
                    (7, 42, CommandStatus::Success),
                    (
                        8,
                        if malformed { 85 } else { 84 },
                        CommandStatus::NotSupported,
                    ),
                ],
            ))
            .await;
        match command.await? {
            Ok(outcome) => {
                assert!(!malformed);
                assert_eq!(outcome.items.len(), 2);
                assert_eq!(outcome.items[0].status, CommandStatus::Success);
                assert_eq!(outcome.items[1].status, CommandStatus::NotSupported);
            }
            Err(CommandError::Response { verified_items, .. }) => {
                assert!(malformed);
                assert_eq!(verified_items.len(), 1);
                assert_eq!(verified_items[0].index, 7);
                assert_eq!(verified_items[0].status, CommandStatus::Success);
            }
            other => panic!("unexpected result: {other:?}"),
        }
        drop(harness.association);
        drop(harness.master);
        harness.task.await?;
    }
    Ok(())
}

#[tokio::test]
async fn parameter_error_keeps_correlated_command_statuses_and_never_advances_select() -> TestResult
{
    for mode in [CommandMode::DirectOperate, CommandMode::SelectBeforeOperate] {
        let mut harness = create_association(AssociationConfig::quiet()).await;
        let mut association = harness.association.clone();
        let events = Arc::new(Mutex::new(Vec::new()));
        let control = options(Arc::clone(&events), Duration::from_secs(1), false, false);
        let command = tokio::spawn(async move {
            association
                .operate(mode, commands(&[(7, 42), (8, 84)]), control)
                .await
        });
        harness.pop_write().await;
        let mut fragment = response(
            0,
            &[
                (7, 42, CommandStatus::Success),
                (8, 84, CommandStatus::NotSupported),
            ],
        );
        // OpenDNP3 sets PARAMETER_ERROR alongside the complete per-object status echo.
        fragment[3] = crate::app::Iin2::PARAMETER_ERROR.value;
        harness.process_response(fragment).await;
        let outcome = command.await??;
        assert_eq!(outcome.items.len(), 2);
        assert_eq!(outcome.items[0].status, CommandStatus::Success);
        assert_eq!(outcome.items[1].status, CommandStatus::NotSupported);
        harness.assert_no_events();
        assert_eq!(events.lock().expect("test journal").len(), 1);
        drop(harness.association);
        drop(harness.master);
        harness.task.await?;
    }
    Ok(())
}

#[cfg(feature = "unstable")]
#[tokio::test]
async fn owned_tcp_shutdown_closes_the_actual_socket() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let (builder, channel) =
        MasterBuilder::new(MasterChannelConfig::new(EndpointAddress::try_new(1)?));
    let task = builder.into_tcp(
        LinkErrorMode::Close,
        EndpointList::single(listener.local_addr()?.to_string())
            .into_connect_handler(ConnectStrategy::default()),
        NullListener::create(),
    );
    let mut owner = OwnedMaster::spawn_task(channel, task, tracing::Span::none());
    let mut channel = owner.channel().clone();
    channel.enable().await?;
    let (mut peer, _) = tokio::time::timeout(Duration::from_secs(1), listener.accept()).await??;
    owner.shutdown().await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), peer.read(&mut [0; 1])).await??,
        0
    );
    owner.shutdown().await?;
    Ok(())
}

#[derive(Default, Debug)]
struct PartialProbe {
    bytes: Mutex<Vec<u8>>,
    dropped: AtomicBool,
    resume: AtomicBool,
    transmitted: AtomicUsize,
}

#[tokio::test]
async fn cancelled_shutdown_waiter_preserves_the_original_join_owner() -> TestResult {
    let probe = Arc::new(PartialProbe::default());
    let io = PartialIo(Arc::clone(&probe));
    let (sender, receiver) = crate::util::channel::request_channel();
    let channel = MasterChannel::new(sender, MasterChannelType::Stream);
    let mut owner = OwnedMaster::spawn(channel, async move {
        let _io = io;
        let _receiver = receiver;
        std::future::pending::<()>().await;
    });
    tokio::task::yield_now().await;
    {
        let mut shutdown = std::pin::pin!(owner.shutdown());
        std::future::poll_fn(|cx| {
            assert!(shutdown.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        // This waiter leaves before the native task can observe cancellation.
    }
    assert!(!probe.dropped.load(Ordering::Acquire));
    owner.shutdown().await?;
    assert!(probe.dropped.load(Ordering::Acquire));
    assert!(owner.channel().clone().enable().await.is_err());
    owner.shutdown().await?;
    Ok(())
}
impl crate::physical::PhysicalObserver for PartialProbe {
    fn received(&self, _: usize) {}
    fn transmitted(&self, count: usize) {
        self.transmitted.fetch_add(count, Ordering::Relaxed);
    }
}
struct PartialIo(Arc<PartialProbe>);
impl Drop for PartialIo {
    fn drop(&mut self) {
        self.0.dropped.store(true, Ordering::Release);
    }
}

struct ReadyPartialIo {
    probe: Arc<PartialProbe>,
}
impl AsyncRead for ReadyPartialIo {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}
impl AsyncWrite for ReadyPartialIo {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        self.probe
            .bytes
            .lock()
            .expect("ready partial test probe")
            .push(data[0]);
        std::thread::sleep(Duration::from_millis(40));
        Poll::Ready(Ok(1))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}
impl Drop for ReadyPartialIo {
    fn drop(&mut self) {
        self.probe.dropped.store(true, Ordering::Release);
    }
}

#[tokio::test]
async fn ready_partial_native_write_cannot_send_the_suffix_after_original_expiry() -> TestResult {
    let probe = Arc::new(PartialProbe::default());
    let observer = Arc::clone(&probe);
    let observer: Arc<dyn crate::physical::PhysicalObserver> = observer;
    let config = MasterChannelConfig {
        physical_observer: Some(observer),
        ..MasterChannelConfig::new(EndpointAddress::try_new(1)?)
    };
    let (tx, rx) = crate::util::channel::request_channel();
    let mut task = MasterTask::new(
        Enabled::Yes,
        LinkModes::stream(LinkErrorMode::Close),
        ParseOptions::default(),
        config,
        rx,
    );
    let mut io = PhysLayer::test_io(ReadyPartialIo {
        probe: Arc::clone(&probe),
    });
    let mut owner = OwnedMaster::spawn(
        MasterChannel::new(tx, MasterChannelType::Stream),
        async move {
            task.run(&mut io).await;
        },
    );
    let mut channel = owner.channel().clone();
    let mut association = channel
        .add_association(
            EndpointAddress::try_new(1024)?,
            AssociationConfig::quiet(),
            Box::new(EmptyHandler),
            Box::new(EmptyHandler),
            Box::new(EmptyHandler),
        )
        .await?;
    let events = Arc::new(Mutex::new(Vec::new()));
    let result = association
        .operate(
            CommandMode::DirectOperate,
            commands(&[(7, 42)]),
            options(events, Duration::from_millis(20), false, false),
        )
        .await;
    assert!(result.is_err());
    owner.shutdown().await?;
    assert_eq!(
        probe.bytes.lock().expect("ready partial test probe").len(),
        1,
        "a cooperative outer timer cannot preempt several Ready writes in one poll"
    );
    assert!(probe.dropped.load(Ordering::Acquire));
    assert_eq!(
        probe.transmitted.load(Ordering::Relaxed),
        1,
        "failed writes retain actual accepted prefix accounting"
    );
    Ok(())
}
impl AsyncRead for PartialIo {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}
impl AsyncWrite for PartialIo {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut bytes = self.0.bytes.lock().expect("partial probe");
        if bytes.is_empty() && !data.is_empty() {
            bytes.push(data[0]);
            return Poll::Ready(Ok(1));
        }
        if self.0.resume.load(Ordering::Acquire) {
            bytes.extend_from_slice(data);
            return Poll::Ready(Ok(data.len()));
        }
        Poll::Pending
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}
#[derive(Clone, Copy)]
struct EmptyHandler;
impl AssociationHandler for EmptyHandler {}
impl AssociationInformation for EmptyHandler {}
impl ReadHandler for EmptyHandler {}

#[tokio::test]
async fn partial_native_write_deadline_terminates_transport_before_replacement() -> TestResult {
    let config = MasterChannelConfig::new(EndpointAddress::try_new(1)?);
    let (tx, rx) = crate::util::channel::request_channel();
    let mut task = MasterTask::new(
        Enabled::Yes,
        LinkModes::stream(LinkErrorMode::Close),
        ParseOptions::default(),
        config,
        rx,
    );
    let probe = Arc::new(PartialProbe::default());
    let mut io = PhysLayer::test_io(PartialIo(Arc::clone(&probe)));
    let mut owner = OwnedMaster::spawn(
        MasterChannel::new(tx, MasterChannelType::Stream),
        async move {
            task.run(&mut io).await;
        },
    );
    let mut channel = owner.channel().clone();
    let mut association = channel
        .add_association(
            EndpointAddress::try_new(1024)?,
            AssociationConfig::quiet(),
            Box::new(EmptyHandler),
            Box::new(EmptyHandler),
            Box::new(EmptyHandler),
        )
        .await?;
    let events = Arc::new(Mutex::new(Vec::new()));
    let result = association
        .operate(
            CommandMode::DirectOperate,
            commands(&[(7, 42)]),
            options(events, Duration::from_millis(30), false, false),
        )
        .await;
    assert!(matches!(
        result,
        Err(CommandError::Task(TaskError::ControlInterrupted))
    ));
    owner.shutdown().await?;
    assert!(probe.dropped.load(Ordering::Acquire));
    assert_eq!(
        probe.bytes.lock().expect("partial probe").as_slice(),
        &[0xC0]
    );
    probe.resume.store(true, Ordering::Release);
    assert!(channel.enable().await.is_err());
    assert_eq!(probe.bytes.lock().expect("partial probe").len(), 1);
    Ok(())
}

#[cfg(feature = "unstable")]
#[tokio::test]
async fn owned_udp_shutdown_releases_the_bound_native_socket() -> TestResult {
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let address = socket.local_addr()?;
    drop(socket);
    let (builder, channel) =
        UdpMasterBuilder::new(MasterChannelConfig::new(EndpointAddress::try_new(1)?));
    let task = builder.into_udp(address, LinkReadMode::Datagram);
    let mut owner = OwnedMaster::spawn_task(channel, task, tracing::Span::none());
    let mut channel = owner.channel().clone();
    channel.enable().await?;
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            match UdpSocket::bind(address).await {
                Ok(socket) => {
                    drop(socket);
                    tokio::task::yield_now().await;
                }
                Err(error) if error.kind() == io::ErrorKind::AddrInUse => break,
                Err(error) => return Err(error),
            }
        }
        Ok::<_, io::Error>(())
    })
    .await??;
    owner.shutdown().await?;
    let _replacement = UdpSocket::bind(address).await?;
    Ok(())
}

#[cfg(feature = "unstable")]
#[tokio::test]
async fn one_owner_cannot_silently_reconnect_a_replaced_transport() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let (builder, channel) =
        MasterBuilder::new(MasterChannelConfig::new(EndpointAddress::try_new(1)?));
    let task = builder.into_tcp(
        LinkErrorMode::Close,
        EndpointList::single(listener.local_addr()?.to_string())
            .into_connect_handler(ConnectStrategy::default()),
        NullListener::create(),
    );
    let mut owner = OwnedMaster::spawn_task(channel, task, tracing::Span::none());
    let mut channel = owner.channel().clone();
    channel.enable().await?;
    let (peer, _) = tokio::time::timeout(Duration::from_secs(1), listener.accept()).await??;
    drop(peer);
    tokio::time::timeout(Duration::from_secs(1), owner.wait_closed()).await??;
    assert!(channel.enable().await.is_err());
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    owner.shutdown().await?;
    Ok(())
}

struct PanickingListener(Arc<tokio::sync::Notify>);
impl crate::app::Listener<crate::tcp::ClientState> for PanickingListener {
    fn update(&mut self, state: crate::tcp::ClientState) -> crate::app::MaybeAsync<()> {
        if state == crate::tcp::ClientState::Connected {
            self.0.notify_one();
            panic!("native owner failure fixture");
        }
        crate::app::MaybeAsync::ready(())
    }
}

#[cfg(feature = "unstable")]
#[tokio::test]
async fn native_owner_failure_stays_failed_on_repeated_shutdown() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let connected = Arc::new(tokio::sync::Notify::new());
    let (builder, channel) =
        MasterBuilder::new(MasterChannelConfig::new(EndpointAddress::try_new(1)?));
    let task = builder.into_tcp(
        LinkErrorMode::Close,
        EndpointList::single(listener.local_addr()?.to_string())
            .into_connect_handler(ConnectStrategy::default()),
        Box::new(PanickingListener(Arc::clone(&connected))),
    );
    let mut owner = OwnedMaster::spawn_task(channel, task, tracing::Span::none());
    let mut channel = owner.channel().clone();
    channel.enable().await?;
    let (mut peer, _) = tokio::time::timeout(Duration::from_secs(1), listener.accept()).await??;
    connected.notified().await;
    let first = owner
        .wait_closed()
        .await
        .expect_err("panic must quarantine this owner");
    assert_eq!(owner.shutdown().await, Err(first));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), peer.read(&mut [0; 1])).await??,
        0
    );
    Ok(())
}

fn read_options() -> crate::master::ReadOptions {
    crate::master::ReadOptions::new(
        std::time::Instant::now() + std::time::Duration::from_secs(5),
        tokio_util::sync::CancellationToken::new(),
        64,
        1024 * 1024,
    )
    .expect("valid native test READ authority")
}

struct RejectingReadHandler;
impl ReadHandler for RejectingReadHandler {
    fn end_fragment(
        &mut self,
        _: crate::master::ReadType,
        _: crate::app::ResponseHeader,
        _: Option<&crate::master::ReadContext>,
    ) -> crate::app::MaybeAsync<Result<(), TaskError>> {
        crate::app::MaybeAsync::ready(Err(TaskError::ReadAdmissionRejected))
    }
}

#[tokio::test]
async fn rejected_complete_read_fragment_is_not_confirmed_and_retires_native_owner() -> TestResult {
    let config = MasterChannelConfig::new(EndpointAddress::try_new(1)?);
    let (tx, rx) = crate::util::channel::request_channel();
    let mut task = MasterTask::new(
        Enabled::Yes,
        LinkModes::stream(LinkErrorMode::Close),
        ParseOptions::default(),
        config,
        rx,
    );
    task.set_rx_frame_info(crate::link::header::FrameInfo::new(
        EndpointAddress::try_new(1024)?,
        None,
        crate::link::header::FrameType::Data,
        crate::util::phys::PhysAddr::None,
    ));
    let (stream, mut peer) = tokio::io::duplex(1024);
    let mut io = PhysLayer::test_io(stream);
    let mut owner = OwnedMaster::spawn(
        MasterChannel::new(tx, MasterChannelType::Stream),
        async move {
            task.run(&mut io).await;
        },
    );
    let mut channel = owner.channel().clone();
    let mut association = channel
        .add_association(
            EndpointAddress::try_new(1024)?,
            AssociationConfig::quiet(),
            Box::new(RejectingReadHandler),
            Box::new(EmptyHandler),
            Box::new(EmptyHandler),
        )
        .await?;
    let read = tokio::spawn(async move {
        association
            .read(ReadRequest::class_scan(Classes::all()), read_options())
            .await
    });
    let mut request = [0; 14];
    peer.read_exact(&mut request).await?;
    peer.write_all(&[0xe0, 0x81, 0, 0]).await?;
    assert!(matches!(read.await?, Err(TaskError::ReadAdmissionRejected)));
    owner.wait_closed().await?;
    assert_eq!(
        peer.read(&mut [0; 1]).await?,
        0,
        "native CONFIRM must not acknowledge rejected application admission"
    );
    Ok(())
}

#[tokio::test]
async fn rejected_unsolicited_fragment_is_not_committed_to_duplicate_history() -> TestResult {
    struct AdmitSecond(Arc<std::sync::atomic::AtomicUsize>);
    impl ReadHandler for AdmitSecond {
        fn end_fragment(
            &mut self,
            _: crate::master::ReadType,
            _: crate::app::ResponseHeader,
            _: Option<&crate::master::ReadContext>,
        ) -> crate::app::MaybeAsync<Result<(), TaskError>> {
            let call = self.0.fetch_add(1, Ordering::Relaxed);
            crate::app::MaybeAsync::ready(if call == 0 {
                Err(TaskError::ReadAdmissionRejected)
            } else {
                Ok(())
            })
        }
    }
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let destination = crate::transport::FragmentAddr {
        link: EndpointAddress::try_new(1024)?,
        phys: crate::util::phys::PhysAddr::None,
    };
    let mut association = crate::master::Association::new(
        destination,
        AssociationConfig::quiet(),
        Box::new(AdmitSecond(Arc::clone(&calls))),
        Box::new(EmptyHandler),
        Box::new(EmptyHandler),
    );
    let response = crate::app::parse::parser::ParsedFragment::parse(
        ParseOptions::default(),
        &[0xf0, 0x82, 0, 0],
    )
    .map_err(|error| io::Error::other(format!("native response parse: {error:?}")))?
    .to_response()
    .map_err(|error| io::Error::other(format!("native response validation: {error:?}")))?;
    assert_eq!(
        association.handle_unsolicited_response(&response).await,
        Err(TaskError::ReadAdmissionRejected)
    );
    assert!(association.handle_unsolicited_response(&response).await?);
    assert_eq!(
        calls.load(Ordering::Relaxed),
        2,
        "the retransmitted rejected fragment must be processed again"
    );
    assert!(association.handle_unsolicited_response(&response).await?);
    assert_eq!(
        calls.load(Ordering::Relaxed),
        2,
        "only accepted fragments qualify as duplicates"
    );
    Ok(())
}

#[test]
fn indexed_time_interval_range_is_exact_and_does_not_hide_following_measurements() -> TestResult {
    // OpenDNP3 3.1.2 emits this legal G50V4 Range8 object during Class 0.
    // The gateway has no time/interval projection, but parsing must consume its full 11 bytes.
    let mut fragment = vec![0xc0, 0x81, 0, 0, 50, 4, 0, 0, 0];
    fragment.extend_from_slice(&[0xd2, 4, 0, 0, 0, 0, 10, 0, 0, 0, 1]);
    fragment.extend_from_slice(&[1, 2, 0, 0, 0, 0x81]);
    let parsed =
        crate::app::parse::parser::ParsedFragment::parse(ParseOptions::default(), &fragment)
            .map_err(|error| io::Error::other(format!("native time interval header: {error:?}")))?;
    let response = parsed
        .to_response()
        .map_err(|error| io::Error::other(format!("native time interval response: {error:?}")))?;
    let objects = response
        .objects
        .map_err(|error| io::Error::other(format!("native time interval objects: {error:?}")))?;
    let headers = objects.iter().collect::<Vec<_>>();
    assert_eq!(headers.len(), 2);
    assert_eq!(headers[0].variation, crate::app::Variation::Group50Var4);
    assert_eq!(headers[1].variation, crate::app::Variation::Group1Var2);
    for missing in 1..=11 {
        let truncated = &fragment[..9 + 11 - missing];
        let parsed =
            crate::app::parse::parser::ParsedFragment::parse(ParseOptions::default(), truncated)
                .map_err(|error| {
                    io::Error::other(format!("native truncation header: {error:?}"))
                })?;
        assert!(parsed
            .to_response()
            .map_err(|error| io::Error::other(format!("native truncation response: {error:?}")))?
            .objects
            .is_err());
    }
    Ok(())
}
