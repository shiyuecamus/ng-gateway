use super::*;
use ng_gateway_sdk::southward::transport::noop::NoopSouthwardTransportMeter;
use std::{
    error::Error as StdError,
    io::Error as IoError,
    sync::{atomic::AtomicUsize, mpsc},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    runtime::Builder,
    sync::oneshot,
    task,
    time::timeout,
};

/// Each test uses a separate native execution limiter while exercising the same owner path.
fn connector(original: ByteBudget, limit: usize) -> Connector {
    let mut value = Connector::new(original, Arc::new(NoopSouthwardTransportMeter));
    value.limiter = Arc::new(Semaphore::new(limit));
    value
}

/// Fixed result values never contain native iterators or allocation aliases.
fn found() -> Lookup {
    Lookup::collect([SocketAddr::from(([127, 0, 0, 1], 2404))])
}

#[test]
fn endpoint_domains_preserve_literals_and_bounded_dns_presentation() -> Result<(), Box<dyn StdError>>
{
    for host in [
        "127.0.0.1",
        "::1",
        "[::1]",
        "[fe80::1%3]",
        "fe80::1%en0",
        "[fe80::1%en0]",
        "localhost",
        "example.test.",
    ] {
        Endpoint::try_from((host, 2404))?;
    }
    let scoped = Endpoint::try_from(("[fe80::1%3]", 2404))?;
    assert!(matches!(scoped.address, Some(SocketAddr::V6(value)) if value.scope_id()==3));
    for host in [
        "",
        "bad name",
        "a..b",
        "-bad",
        "bad-",
        "tcp://localhost",
        "localhost:2404",
        "a\0b",
    ] {
        assert!(matches!(
            Endpoint::try_from((host, 2404)),
            Err(Error(Kind::Invalid(_)))
        ));
    }
    let label = "a".repeat(64);
    assert!(Endpoint::try_from((label.as_str(), 2404)).is_err());
    let maximum = [
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(61),
    ]
    .join(".");
    assert_eq!(maximum.len(), 253);
    Endpoint::try_from((maximum.as_str(), 2404))?;
    Endpoint::try_from(((maximum + ".").as_str(), 2404))?;
    // Numeric scopes must obey the same presentation bound before integer parsing.
    let prefix = "fe80::1%";
    let maximum_scope = format!(
        "{prefix}{}3",
        "0".repeat(Endpoint::MAX_HOST_BYTES - prefix.len() - 1)
    );
    assert_eq!(maximum_scope.len(), Endpoint::MAX_HOST_BYTES);
    Endpoint::try_from((maximum_scope.as_str(), 2404))?;
    for host in [
        format!("{maximum_scope}0"),
        format!("{prefix}{}3", "0".repeat(1024)),
    ] {
        assert!(matches!(
            Endpoint::try_from((host.as_str(), 2404)),
            Err(Error(Kind::Invalid(_)))
        ));
    }
    assert!(Endpoint::try_from(("localhost", 0)).is_err());
    Ok(())
}

#[test]
fn native_result_count_and_diagnostic_data_are_fixed_and_explicit() {
    assert_eq!(Lookup::collect([]).outcome, Outcome::Failed);
    assert_eq!(
        Lookup::collect([SocketAddr::from(([127, 0, 0, 1], 1)); 16]).outcome,
        Outcome::Found
    );
    assert_eq!(
        Lookup::collect([SocketAddr::from(([127, 0, 0, 1], 1)); 17]).outcome,
        Outcome::Limited
    );
    let diagnostic = Diagnostic::capture("界".repeat(200));
    assert!(diagnostic.truncated && diagnostic.len <= 256);
    assert!(diagnostic.to_string().ends_with(" [truncated]"));
}

#[tokio::test]
async fn actual_localhost_connects_on_the_native_runtime_and_releases_its_domain(
) -> Result<(), Box<dyn StdError>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let baseline = original.used_bytes();
    let mut connector = connector(original.clone(), 2);
    let meter = Arc::new(CountingMeter::default());
    connector.meter = Arc::clone(&meter) as Arc<dyn SouthwardTransportMeter>;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = Endpoint::try_from(("localhost", listener.local_addr()?.port()))?;
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let mut byte = [0];
        stream.read_exact(&mut byte).await?;
        assert_eq!(byte, [0x5a]);
        stream.write_all(&[0xa5]).await?;
        Ok::<_, IoError>(())
    });
    let mut stream = connector
        .connect(
            endpoint,
            Instant::now() + Duration::from_secs(2),
            &CancellationToken::new(),
        )
        .await?;
    stream.write_all(&[0x5a]).await?;
    let mut response = [0];
    stream.read_exact(&mut response).await?;
    assert_eq!(response, [0xa5]);
    peer.await??;
    assert_eq!(meter.inbound.load(Ordering::Relaxed), 1);
    assert_eq!(meter.outbound.load(Ordering::Relaxed), 1);
    connector.shutdown().await?;
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn failed_first_candidate_preserves_later_success_under_the_original_deadline(
) -> Result<(), Box<dyn StdError>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let connector = connector(original.clone(), 1);
    let closed = TcpListener::bind("127.0.0.1:0").await?;
    let closed_address = closed.local_addr()?;
    drop(closed);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let open = listener.local_addr()?;
    let result = Shared::try_new(&original, || Lookup::collect([closed_address, open]))?;
    let endpoint = Endpoint::try_from(("localhost", open.port()))?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let stream = connector
        .connect_candidates(endpoint, Some(result), deadline, &CancellationToken::new())
        .await?;
    assert!(Instant::now() < deadline);
    let (accepted, _) = timeout(Duration::from_secs(1), listener.accept()).await??;
    drop((stream, accepted));
    connector.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn dns_deadline_and_dropped_shutdown_waiter_keep_native_work_and_data_owned(
) -> Result<(), Box<dyn StdError>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let baseline = original.used_bytes();
    let connector = Arc::new(connector(original.clone(), 1));
    let (started, observed) = oneshot::channel();
    let (release, blocked) = mpsc::sync_channel(1);
    let endpoint = Endpoint::try_from(("localhost", 2404))?;
    let owner = Arc::clone(&connector);
    let request = tokio::spawn(async move {
        owner
            .resolve_with(
                endpoint,
                Instant::now() + Duration::from_millis(100),
                &CancellationToken::new(),
                move |_| {
                    let _ = started.send(());
                    blocked
                        .recv_timeout(Duration::from_secs(5))
                        .expect("release the started native resolver test worker");
                    found()
                },
            )
            .await
    });
    timeout(Duration::from_secs(1), observed).await??;
    assert!(matches!(request.await?, Err(Error(Kind::Deadline))));
    assert_eq!(connector.limiter.available_permits(), 0);
    assert!(original.used_bytes() > baseline);
    let calls = Arc::new(AtomicUsize::new(0));
    let marker = Arc::clone(&calls);
    let result = connector
        .resolve_with(
            endpoint,
            Instant::now() + Duration::from_secs(1),
            &CancellationToken::new(),
            move |_| {
                marker.fetch_add(1, Ordering::Relaxed);
                found()
            },
        )
        .await;
    assert!(matches!(result, Err(Error(Kind::Capacity))));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    {
        let mut shutdown = Box::pin(connector.shutdown());
        assert!(timeout(Duration::from_millis(30), &mut shutdown)
            .await
            .is_err());
    }
    assert_eq!(
        connector
            .lookups
            .lock()
            .await
            .as_ref()
            .ok_or("registry absent")?
            .len(),
        1
    );
    assert!(original.used_bytes() > baseline);
    release.send(())?;
    timeout(Duration::from_secs(1), connector.shutdown()).await??;
    assert_eq!(connector.limiter.available_permits(), 1);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn cancellation_refusal_and_shutdown_are_terminal_without_faking_native_retirement(
) -> Result<(), Box<dyn StdError>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let connector = Arc::new(connector(original, 1));
    let (started, observed) = oneshot::channel();
    let (release, blocked) = mpsc::sync_channel(1);
    let cancel = CancellationToken::new();
    let own_cancel = cancel.clone();
    let owner = Arc::clone(&connector);
    let request = tokio::spawn(async move {
        owner
            .resolve_with(
                Endpoint::try_from(("localhost", 2404))?,
                Instant::now() + Duration::from_secs(2),
                &own_cancel,
                move |_| {
                    let _ = started.send(());
                    blocked
                        .recv_timeout(Duration::from_secs(5))
                        .expect("release the cancelled native resolver test worker");
                    found()
                },
            )
            .await
    });
    timeout(Duration::from_secs(1), observed).await??;
    cancel.cancel();
    assert!(matches!(request.await?, Err(Error(Kind::Cancelled))));
    assert_eq!(connector.limiter.available_permits(), 0);
    release.send(())?;
    connector.shutdown().await?;
    assert!(matches!(
        connector
            .connect(
                Endpoint::try_from(("127.0.0.1", 1))?,
                Instant::now() + Duration::from_secs(1),
                &CancellationToken::new()
            )
            .await,
        Err(Error(Kind::Cancelled))
    ));
    Ok(())
}

#[tokio::test]
async fn refused_registry_or_result_admission_never_runs_the_native_factory(
) -> Result<(), Box<dyn StdError>> {
    let original = ByteBudget::try_new(ByteBudget::control_bytes()? + 1)?;
    let connector = connector(original, 1);
    let invoked = Arc::new(AtomicBool::new(false));
    let marker = Arc::clone(&invoked);
    let result = connector
        .resolve_with(
            Endpoint::try_from(("localhost", 2404))?,
            Instant::now() + Duration::from_secs(1),
            &CancellationToken::new(),
            move |_| {
                marker.store(true, Ordering::Relaxed);
                found()
            },
        )
        .await;
    assert!(matches!(result, Err(Error(Kind::Capacity))));
    assert!(!invoked.load(Ordering::Relaxed));
    connector.shutdown().await?;
    Ok(())
}

/// The exact observer injected into a real stream counts only successful I/O.
#[derive(Debug, Default)]
struct CountingMeter {
    inbound: AtomicUsize,
    outbound: AtomicUsize,
}

impl SouthwardTransportMeter for CountingMeter {
    fn add_bytes_in(&self, bytes: u64) {
        self.inbound.fetch_add(bytes as usize, Ordering::Relaxed);
    }

    fn add_bytes_out(&self, bytes: u64) {
        self.outbound.fetch_add(bytes as usize, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn native_limit_is_shared_across_connectors_until_actual_completion(
) -> Result<(), Box<dyn StdError>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let baseline = original.used_bytes();
    let first = Arc::new(connector(original.clone(), 1));
    let mut second = connector(original.clone(), 1);
    second.limiter = Arc::clone(&first.limiter);
    let (started, observed) = oneshot::channel();
    let (release, blocked) = mpsc::sync_channel(1);
    let owner = Arc::clone(&first);
    let endpoint = Endpoint::try_from(("localhost", 2404))?;
    let task = tokio::spawn(async move {
        owner
            .resolve_with(
                endpoint,
                Instant::now() + Duration::from_millis(100),
                &CancellationToken::new(),
                move |_| {
                    let _ = started.send(());
                    blocked
                        .recv_timeout(Duration::from_secs(5))
                        .expect("release first native lookup");
                    found()
                },
            )
            .await
    });
    timeout(Duration::from_secs(1), observed).await??;
    assert!(matches!(task.await?, Err(Error(Kind::Deadline))));
    let invoked = Arc::new(AtomicBool::new(false));
    let marker = Arc::clone(&invoked);
    let refused = second
        .resolve_with(
            endpoint,
            Instant::now() + Duration::from_secs(1),
            &CancellationToken::new(),
            move |_| {
                marker.store(true, Ordering::Relaxed);
                found()
            },
        )
        .await;
    assert!(matches!(refused, Err(Error(Kind::Capacity))));
    assert!(!invoked.load(Ordering::Relaxed));
    release.send(())?;
    first.shutdown().await?;
    let value = second
        .resolve_with(
            endpoint,
            Instant::now() + Duration::from_secs(1),
            &CancellationToken::new(),
            |_| found(),
        )
        .await?;
    drop(value);
    second.shutdown().await?;
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[test]
fn queued_native_lookup_is_aborted_and_joined_without_invocation() -> Result<(), Box<dyn StdError>>
{
    let runtime = Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let (started, observed) = oneshot::channel();
        let (release, blocked) = mpsc::sync_channel(1);
        let occupant = task::spawn_blocking(move || {
            let _ = started.send(());
            blocked
                .recv_timeout(Duration::from_secs(5))
                .expect("release blocking pool occupant");
        });
        timeout(Duration::from_secs(1), observed).await??;
        let original = ByteBudget::try_new(128 * 1024)?;
        let baseline = original.used_bytes();
        let connector = connector(original.clone(), 1);
        let invoked = Arc::new(AtomicBool::new(false));
        let marker = Arc::clone(&invoked);
        let result = connector
            .resolve_with(
                Endpoint::try_from(("localhost", 2404))?,
                Instant::now() + Duration::from_millis(100),
                &CancellationToken::new(),
                move |_| {
                    marker.store(true, Ordering::Relaxed);
                    found()
                },
            )
            .await;
        assert!(matches!(result, Err(Error(Kind::Deadline))));
        assert_eq!(connector.limiter.available_permits(), 0);
        {
            let mut shutdown = Box::pin(connector.shutdown());
            assert!(timeout(Duration::from_millis(30), &mut shutdown)
                .await
                .is_err());
        }
        assert!(!invoked.load(Ordering::Relaxed));
        assert_eq!(connector.limiter.available_permits(), 0);
        assert_eq!(
            connector
                .lookups
                .lock()
                .await
                .as_ref()
                .ok_or("queued registry absent")?
                .len(),
            1
        );
        assert!(original.used_bytes() > baseline);
        release.send(())?;
        occupant.await?;
        timeout(Duration::from_secs(1), connector.shutdown()).await??;
        assert!(!invoked.load(Ordering::Relaxed));
        assert_eq!(connector.limiter.available_permits(), 1);
        assert_eq!(original.used_bytes(), baseline);
        Ok::<_, Box<dyn StdError>>(())
    })
}
