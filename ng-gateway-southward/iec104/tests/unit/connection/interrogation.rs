use super::{
    control_tests::connect_socket,
    monitor::{Event, Scope},
    state::ConnectionConfig,
    Connection, ConnectionLifecycle, Error,
};
use crate::{
    connection::{
        interrogation_tests,
        monitor::{Event as MonitorEvent, Scope as MonitorScope},
    },
    framing::Codec,
};
use anyhow::{Error as AnyhowError, Result as AnyhowResult};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use ng_gateway_error::capability::CapabilityError;
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    cancellation::Authority,
    capability::{Context, ResponseReservation},
    installation::InstallationRoot,
    southward::commissioning::{
        Command, Context as CommissioningContext, Limits, ObservationScope,
    },
};
use ng_proto_iec104::{
    asdu::{Asdu, Cause, TypeId},
    frame::{Apdu, Function, Kind},
    interrogation::Conclusion,
};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::{self, JoinHandle},
    time::timeout,
};
use tokio_util::{codec::Framed, sync::CancellationToken};

struct Link {
    session: Arc<Connection>,
    peer: Framed<TcpStream, Codec>,
    cancel: CancellationToken,
    owner: JoinHandle<()>,
}

/// Completing the writer and GI exchange cannot revoke the SDK work used to encode its reply.
#[tokio::test]
async fn admitted_sdk_native_work_stays_live_after_real_interrogation_and_encodes_reply(
) -> AnyhowResult<()> {
    struct Reservation(ByteBudget);
    impl ResponseReservation for Reservation {
        fn response_limit(&self) -> usize {
            128
        }
        fn allocation_budget(&self) -> &ByteBudget {
            &self.0
        }
        fn reserve_response(&self, bytes: usize) -> Result<ByteLease, CapabilityError> {
            self.0
                .reserve(bytes)
                .ok_or(CapabilityError::ResourceExhausted {
                    resource: "GI response fixture",
                })
        }
    }
    let mut link = Link::open(ConnectionConfig::default()).await?;
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let root = Authority::new(budget.clone())?;
    let context = Context::new(
        Instant::now() + Duration::from_secs(2),
        root,
        Arc::new(Reservation(budget.clone())),
    )?;
    let work = context.child()?;
    let retained = work.clone();
    let session = Arc::clone(&link.session);
    let query = tokio::spawn(async move {
        let completion = session
            .interrogate(
                request(100, 20)?,
                work.deadline(),
                work.cancellation().clone(),
            )
            .await?;
        work.check()?;
        let reply = work.respond(&())?;
        Ok::<_, AnyhowError>((completion, reply))
    });
    let frame = link.information().await?;
    let asdu = frame
        .asdu
        .ok_or_else(|| anyhow::anyhow!("GI frame absent"))?;
    link.response(&asdu, Cause::ActivationCon, 0, 1).await?;
    link.response(&asdu, Cause::ActivationTerm, 1, 1).await?;
    let (completion, reply) = timeout(Duration::from_secs(1), query).await???;
    assert_eq!(completion.result, Conclusion::Completed);
    assert_eq!(reply.as_ref(), b"null");
    retained.check()?;
    context.check()?;
    drop(reply);
    drop(retained);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    link.stop().await
}

/// The caller is observed after its first poll enqueues a real bounded request.
/// Drop must close both native queue gates before a later S-ACK frees the window.
#[tokio::test]
async fn dropped_queued_read_cannot_escape_when_the_window_reopens() -> AnyhowResult<()> {
    let mut link = Link::open(ConnectionConfig {
        k_window: 1,
        w_threshold: 1,
        send_queue_capacity: 1,
        ..Default::default()
    })
    .await?;
    link.session.send_asdu(request(100, 20)?).await?;
    let _ = link.information().await?;
    let (started, observed) = oneshot::channel();
    let session = Arc::clone(&link.session);
    let query = tokio::spawn(async move {
        let _ = started.send(());
        session
            .interrogate(
                request(100, 20).map_err(Error::ErrAnyHow)?,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new().into(),
            )
            .await
    });
    observed.await?;
    timeout(Duration::from_secs(1), async {
        loop {
            let dequeued = link
                .session
                .sender
                .load()
                .as_ref()
                .is_some_and(|sender| sender.capacity() == 1);
            if dequeued {
                break;
            }
            task::yield_now().await;
        }
    })
    .await?;
    assert!(!query.is_finished());
    query.abort();
    assert!(query.await.is_err_and(|error| error.is_cancelled()));
    link.peer.send(Apdu::supervisory(1)?).await?;
    let session = Arc::clone(&link.session);
    let sentinel = tokio::spawn(async move {
        let read = Asdu::try_from(Bytes::from_static(&[102, 1, 5, 0, 0x34, 0x12, 7, 0, 0]))
            .map_err(|error| Error::ErrAnyHow(error.into()))?;
        session
            .send_control_asdu(
                read,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new(),
            )
            .await
    });
    let frame = link.information().await?;
    assert_eq!(
        frame
            .asdu
            .ok_or_else(|| anyhow::anyhow!("sentinel absent"))?
            .identifier
            .type_id,
        TypeId::C_RD_NA_1
    );
    assert_eq!(
        timeout(Duration::from_secs(1), sentinel)
            .await???
            .send_sequence,
        1
    );
    link.peer.send(Apdu::supervisory(2)?).await?;
    let session = Arc::clone(&link.session);
    let fresh = tokio::spawn(async move {
        session
            .interrogate(
                request(100, 20)?,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new().into(),
            )
            .await
            .map_err(AnyhowError::from)
    });
    let frame = link.information().await?;
    assert!(matches!(frame.header.kind(),Kind::Information {send,..}if u16::from(send)==2));
    let request = frame
        .asdu
        .ok_or_else(|| anyhow::anyhow!("fresh query absent"))?;
    link.response(&request, Cause::ActivationCon, 0, 3).await?;
    link.response(&request, Cause::ActivationTerm, 1, 3).await?;
    assert_eq!(
        timeout(Duration::from_secs(1), fresh).await???.result,
        Conclusion::Completed
    );
    link.stop().await
}

/// Native P/N and exact echo prove rejection without a positive acceptance.
#[tokio::test]
async fn rejected_counter_read_returns_exact_facts_and_releases_its_owner() -> AnyhowResult<()> {
    let mut link = Link::open(ConnectionConfig {
        send_queue_capacity: 1,
        ..Default::default()
    })
    .await?;
    let session = Arc::clone(&link.session);
    let query = tokio::spawn(async move {
        session
            .interrogate(
                request(101, 5)?,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new().into(),
            )
            .await
            .map_err(AnyhowError::from)
    });
    let mut request = link
        .information()
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("CI absent"))?;
    request.identifier.transmission.negative = true;
    link.response(&request, Cause::ActivationCon, 0, 1).await?;
    let completion = timeout(Duration::from_secs(1), query).await???;
    assert_eq!(
        completion.result,
        Conclusion::Rejected(Cause::ActivationCon)
    );
    assert_eq!(completion.acceptance, None);
    assert_eq!(completion.terminal, (71, 0, 1));
    let session = Arc::clone(&link.session);
    let next = tokio::spawn(async move {
        session
            .interrogate(
                interrogation_tests::request(101, 5)?,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new().into(),
            )
            .await
            .map_err(AnyhowError::from)
    });
    let request = link
        .information()
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("next CI absent"))?;
    link.response(&request, Cause::ActivationCon, 1, 2).await?;
    link.response(&request, Cause::ActivationTerm, 2, 2).await?;
    assert_eq!(
        timeout(Duration::from_secs(1), next).await???.result,
        Conclusion::Completed
    );
    link.stop().await
}

impl Link {
    async fn open(config: ConnectionConfig) -> AnyhowResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let client = connect_socket(&listener, &config).await?;
        let (session, event_loop) = Connection::with_stream(config, client);
        let cancel = event_loop.cancel_token();
        let owner = event_loop.spawn();
        let (stream, _) = timeout(Duration::from_secs(2), listener.accept()).await??;
        let mut peer = Framed::new(stream, Codec);
        let start = timeout(Duration::from_secs(2), peer.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("STARTDT absent"))??;
        assert_eq!(
            start.header.kind(),
            Kind::Unnumbered(Function::StartActivation)
        );
        peer.send(Apdu::unnumbered(Function::StartConfirmation)?)
            .await?;
        assert!(
            timeout(
                Duration::from_secs(2),
                session.wait_for_state(ConnectionLifecycle::Active)
            )
            .await?
        );
        Ok(Self {
            session,
            peer,
            cancel,
            owner,
        })
    }

    async fn information(&mut self) -> AnyhowResult<Apdu> {
        timeout(Duration::from_secs(2), async {
            loop {
                let frame = self
                    .peer
                    .next()
                    .await
                    .ok_or_else(|| anyhow::anyhow!("association closed"))??;
                if matches!(frame.header.kind(), Kind::Information { .. }) {
                    return Ok(frame);
                }
            }
        })
        .await?
    }

    async fn response(
        &mut self,
        request: &Asdu,
        cause: Cause,
        send: u16,
        receive: u16,
    ) -> AnyhowResult<()> {
        let mut response = request.clone();
        response.identifier.transmission.cause = cause;
        self.peer
            .send(Apdu::information(response, send, receive)?)
            .await?;
        Ok(())
    }

    async fn stop(self) -> AnyhowResult<()> {
        self.cancel.cancel();
        timeout(Duration::from_secs(2), self.owner).await??;
        Ok(())
    }
}

fn request(type_id: u8, qualifier: u8) -> AnyhowResult<Asdu> {
    Ok(Asdu::try_from(Bytes::from(vec![
        type_id, 1, 6, 9, 0x34, 0x12, 0, 0, 0, qualifier,
    ]))?)
}

/// S/I acknowledgements and unrelated service echoes do not prove acceptance.
#[tokio::test]
async fn read_completion_requires_original_apci_causality_and_ordered_echo() -> AnyhowResult<()> {
    let mut link = Link::open(ConnectionConfig::default()).await?;
    let session = Arc::clone(&link.session);
    let mut query = tokio::spawn(async move {
        session
            .interrogate(
                request(100, 20)?,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new().into(),
            )
            .await
            .map_err(AnyhowError::from)
    });
    let sent = link
        .information()
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("ASDU absent"))?;
    link.response(&sent, Cause::ActivationCon, 0, 0).await?;
    assert!(timeout(Duration::from_millis(25), &mut query)
        .await
        .is_err());
    link.peer.send(Apdu::supervisory(1)?).await?;
    assert!(timeout(Duration::from_millis(25), &mut query)
        .await
        .is_err());
    let mut other = sent.clone();
    other.identifier.originator ^= 1;
    link.response(&other, Cause::ActivationCon, 1, 1).await?;
    link.response(&sent, Cause::ActivationTerm, 2, 1).await?;
    assert!(timeout(Duration::from_millis(25), &mut query)
        .await
        .is_err());
    link.response(&sent, Cause::ActivationCon, 3, 1).await?;
    assert!(timeout(Duration::from_millis(25), &mut query)
        .await
        .is_err());
    link.response(&sent, Cause::ActivationTerm, 4, 1).await?;
    let completion = timeout(Duration::from_secs(1), query).await???;
    assert_eq!(completion.result, Conclusion::Completed);
    assert_eq!(completion.acceptance, Some((7, 3, 1)));
    assert_eq!(completion.terminal, (10, 4, 1));
    assert_eq!(completion.transmission_ordinal, 1);
    link.stop().await
}

/// An expired caller leaves one original fence; counter reads and subsequent
/// qualified late completion cannot be confused with a fresh general request.
#[tokio::test]
async fn deadline_retains_the_read_fence_without_blocking_another_service() -> AnyhowResult<()> {
    let config = ConnectionConfig {
        send_queue_capacity: 2,
        ..Default::default()
    };
    let mut link = Link::open(config).await?;
    let session = Arc::clone(&link.session);
    let query = tokio::spawn(async move {
        session
            .interrogate(
                request(100, 20).map_err(Error::ErrAnyHow)?,
                Instant::now() + Duration::from_millis(150),
                CancellationToken::new().into(),
            )
            .await
    });
    let general = link
        .information()
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("GI absent"))?;
    link.peer.send(Apdu::supervisory(1)?).await?;
    assert!(matches!(
        timeout(Duration::from_secs(1), query).await??,
        Err(Error::ErrInterrogationTimeout)
    ));
    let refused = link
        .session
        .interrogate(
            request(100, 21)?,
            Instant::now() + Duration::from_secs(1),
            CancellationToken::new().into(),
        )
        .await;
    assert!(matches!(refused, Err(Error::ErrApplicationTargetBusy)));
    let session = Arc::clone(&link.session);
    let counter = tokio::spawn(async move {
        session
            .interrogate(
                request(101, 5)?,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new().into(),
            )
            .await
            .map_err(AnyhowError::from)
    });
    let ci = link.information().await?;
    assert!(matches!(ci.header.kind(), Kind::Information { send, .. } if u16::from(send)==1));
    let ci = ci.asdu.ok_or_else(|| anyhow::anyhow!("CI absent"))?;
    assert_eq!(ci.identifier.type_id, TypeId::C_CI_NA_1);
    link.response(&ci, Cause::ActivationCon, 0, 2).await?;
    link.response(&ci, Cause::ActivationTerm, 1, 2).await?;
    assert_eq!(
        timeout(Duration::from_secs(1), counter).await???.result,
        Conclusion::Completed
    );
    link.response(&general, Cause::ActivationCon, 2, 2).await?;
    link.response(&general, Cause::ActivationTerm, 3, 2).await?;
    // A receive-side sentinel observes the already ordered late replies without a sleep.
    let sentinel = Asdu::try_from(Bytes::from_static(&[1, 1, 3, 0, 1, 0, 7, 0, 0, 1]))?;
    link.peer.send(Apdu::information(sentinel, 4, 2)?).await?;
    let mut telemetry = link
        .session
        .take_monitoring()
        .await
        .ok_or_else(|| anyhow::anyhow!("receiver absent"))?;
    timeout(Duration::from_secs(1), telemetry.recv())
        .await?
        .ok_or_else(|| anyhow::anyhow!("sentinel absent"))?;
    let session = Arc::clone(&link.session);
    let fresh = tokio::spawn(async move {
        session
            .interrogate(
                request(100, 20)?,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new().into(),
            )
            .await
            .map_err(AnyhowError::from)
    });
    let new = link.information().await?;
    assert!(matches!(new.header.kind(), Kind::Information { send, .. } if u16::from(send)==2));
    let new = new.asdu.ok_or_else(|| anyhow::anyhow!("fresh GI absent"))?;
    link.response(&new, Cause::ActivationCon, 5, 3).await?;
    link.response(&new, Cause::ActivationTerm, 6, 3).await?;
    assert_eq!(
        timeout(Duration::from_secs(1), fresh)
            .await???
            .transmission_ordinal,
        3
    );
    link.stop().await
}

/// Application termination bypasses a completely full ordinary monitoring queue.
#[tokio::test]
async fn interrogation_survives_saturated_monitoring_admission() -> AnyhowResult<()> {
    let mut link = Link::open(ConnectionConfig::default()).await?;
    let session = Arc::clone(&link.session);
    let query = tokio::spawn(async move {
        session
            .interrogate(
                request(100, 20)?,
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new().into(),
            )
            .await
            .map_err(AnyhowError::from)
    });
    let sent = link
        .information()
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("GI absent"))?;
    let telemetry = Asdu::try_from(Bytes::from_static(&[1, 1, 3, 0, 1, 0, 7, 0, 0, 1]))?;
    for send in 0..1026 {
        link.peer
            .send(Apdu::information(telemetry.clone(), send, 1)?)
            .await?;
    }
    link.response(&sent, Cause::ActivationCon, 1026, 1).await?;
    link.response(&sent, Cause::ActivationTerm, 1027, 1).await?;
    let completion = timeout(Duration::from_secs(2), query).await???;
    assert_eq!(completion.result, Conclusion::Completed);
    assert_eq!(completion.acceptance, Some((7, 1026, 1)));
    let mut received = link
        .session
        .take_monitoring()
        .await
        .ok_or_else(|| anyhow::anyhow!("receiver absent"))?;
    assert_eq!(received.queued_frames(), 1024);
    assert_eq!(link.session.dropped_asdus(), 2);
    for _ in 0..1024 {
        assert!(matches!(received.try_recv(), Some(MonitorEvent::Frame(_))));
    }
    let Some(MonitorEvent::Gap(gap)) = received.try_recv() else {
        return Err(anyhow::anyhow!("ordered tail loss was not retained"));
    };
    assert_eq!((gap.first, gap.last, gap.count()), (1025, 1026, 2));
    assert_eq!((gap.first_send, gap.last_send), (1024, 1025));
    assert!(
        matches!(gap.scope,MonitorScope::Point{station:1,address,type_id:1} if u32::from(address)==7)
    );
    assert!(received.try_recv().is_none());
    link.stop().await
}

/// A link-wide loss for the application is not necessarily a loss for
/// every address-specific engineering window. The original socket and
/// receive queue remain in use while a GI synchronizes the two streams.
#[tokio::test]
async fn saturated_telemetry_keeps_passive_loss_local_to_the_observed_station() -> AnyhowResult<()>
{
    for (addresses, expected_loss, affected) in [
        ([100, 101], 1, Scope::Association),
        (
            [101, 101],
            0,
            Scope::Point {
                station: 101,
                address: [7, 0, 0].into(),
                type_id: 1,
            },
        ),
        (
            [100, 100],
            2,
            Scope::Point {
                station: 100,
                address: [7, 0, 0].into(),
                type_id: 1,
            },
        ),
    ] {
        let mut link = Link::open(ConnectionConfig::default()).await?;
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let until = Instant::now() + Duration::from_secs(5);
        let context = CommissioningContext {
            generation: 1,
            revocations: None,
            deadline: until,
            cancel: Authority::new(budget.clone())?,
            installation: InstallationRoot::new(Path::new("/"), &budget)?,
            budget: budget.clone(),
            response_bytes: 8192,
        };
        let window = link.session.observation.prepare(ObservationScope {
            channel_id: 1,
            revision: 1,
            device: Some("100".into()),
            duration_ms: 5000,
            limits: Limits {
                items: 8,
                page: 8,
                bytes: 65536,
                work: 64,
            },
        })?;
        let baseline = budget.used_bytes();
        window.execute(Command::Open, context.clone()).await?;
        let session = Arc::clone(&link.session);
        let call = tokio::spawn(async move {
            session
                .interrogate(request(100, 20)?, until, CancellationToken::new().into())
                .await
                .map_err(AnyhowError::from)
        });
        let request = link
            .information()
            .await?
            .asdu
            .ok_or_else(|| anyhow::anyhow!("missing GI"))?;
        for send in 0u16..1026 {
            let ca = match send {
                0 => 100,
                1..=1023 => 101,
                _ => addresses[usize::from(send) - 1024],
            };
            let value = u8::from(send >= 1024);
            let asdu = Asdu::try_from(Bytes::from(vec![1, 1, 3, 0, ca, 0, 7, 0, 0, value]))?;
            link.peer.send(Apdu::information(asdu, send, 1)?).await?;
        }
        link.response(&request, Cause::ActivationCon, 1026, 1)
            .await?;
        link.response(&request, Cause::ActivationTerm, 1027, 1)
            .await?;
        assert_eq!(
            timeout(Duration::from_secs(2), call).await???.result,
            Conclusion::Completed
        );
        let report = window.execute(Command::Stop, context.clone()).await?;
        window.execute(Command::Close, context.clone()).await?;
        let mut inbox = link
            .session
            .take_monitoring()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing receiver"))?;
        assert_eq!(inbox.queued_frames(), 1024);
        assert_eq!(link.session.dropped_asdus(), 2);
        for _ in 0..1024 {
            assert!(matches!(inbox.try_recv(), Some(Event::Frame(_))));
        }
        let Some(Event::Gap(gap)) = inbox.try_recv() else {
            anyhow::bail!("lost trailing gap");
        };
        assert_eq!(
            (
                gap.first,
                gap.last,
                gap.first_send,
                gap.last_send,
                gap.scope
            ),
            (1025, 1026, 1024, 1025, affected)
        );
        assert!(inbox.try_recv().is_none());
        link.stop().await?;
        assert_eq!(budget.used_bytes(), baseline);
        assert_eq!(
            report.coverage.gaps, expected_loss,
            "observing CA100 while missing {addresses:?}"
        );
        assert_eq!(report.coverage.complete, expected_loss == 0);
        assert_eq!(report.entries.len(), 1);
        let original = report.entries[0]
            .sample
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing original"))?;
        assert_eq!(original.value, serde_json::json!(false));
    }
    Ok(())
}

/// Retention and shutdown are observable, rather than freeing an unresolved
/// owner's reservation on an HTTP/caller timeout.
#[tokio::test]
async fn retained_query_capacity_and_shutdown_do_not_masquerade_as_completion() -> AnyhowResult<()>
{
    let mut link = Link::open(ConnectionConfig {
        send_queue_capacity: 1,
        ..Default::default()
    })
    .await?;
    let session = Arc::clone(&link.session);
    let first = tokio::spawn(async move {
        session
            .interrogate(
                request(100, 20).map_err(Error::ErrAnyHow)?,
                Instant::now() + Duration::from_millis(150),
                CancellationToken::new().into(),
            )
            .await
    });
    let _ = link.information().await?;
    link.peer.send(Apdu::supervisory(1)?).await?;
    assert!(matches!(
        timeout(Duration::from_secs(1), first).await??,
        Err(Error::ErrInterrogationTimeout)
    ));
    assert!(matches!(
        link.session
            .interrogate(
                request(101, 5)?,
                Instant::now() + Duration::from_secs(1),
                CancellationToken::new().into()
            )
            .await,
        Err(Error::ErrInterrogationCapacity)
    ));
    link.stop().await?;
    let mut link = Link::open(ConnectionConfig::default()).await?;
    let session = Arc::clone(&link.session);
    let pending = tokio::spawn(async move {
        session
            .interrogate(
                request(100, 20).map_err(Error::ErrAnyHow)?,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new().into(),
            )
            .await
    });
    let _ = link.information().await?;
    link.cancel.cancel();
    assert!(matches!(
        timeout(Duration::from_secs(1), pending).await??,
        Err(Error::ErrUseClosedConnection)
    ));
    link.stop().await
}
