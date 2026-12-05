//! Operate a disposable host through its real probes, notification socket and persistent installation.

use super::{field, GatewayProcess, TestResult};
use reqwest::{Method, StatusCode};
use std::{
    fs::{self, OpenOptions},
    io::ErrorKind as StdErrorKind,
    os::unix::fs::MetadataExt,
    time::Duration,
};
use tokio::{
    net::UnixDatagram,
    time::{timeout_at, Instant},
};
use uuid::Uuid;

async fn notice(socket: &UnixDatagram, expected: &[u8]) -> TestResult {
    let until = Instant::now() + Duration::from_secs(10);
    let mut buffer = [0; 512];
    loop {
        let len = timeout_at(until, socket.recv(&mut buffer)).await??;
        if &buffer[..len] == expected {
            return Ok(());
        }
    }
}

async fn verify_failed_startup(
    gateway: &mut GatewayProcess,
    socket: &UnixDatagram,
    diagnostics: &[&str],
    failed_log: &str,
) -> TestResult {
    assert!(
        gateway.spawn().await.is_err(),
        "failed startup became ready"
    );
    let status = gateway
        .child
        .as_mut()
        .ok_or("missing failed Gateway process")?
        .try_wait()?
        .ok_or("failed Gateway still owns a live process")?;
    assert!(!status.success());
    let root = gateway.directory.path();
    let log = root.join("gateway.log");
    let failure = fs::read_to_string(&log)?;
    for &diagnostic in diagnostics {
        assert!(
            failure.contains(diagnostic),
            "missing startup diagnostic {diagnostic}"
        );
    }
    assert!(failure.contains("cleanup: None"), "startup rollback failed");
    let mut signal = [0; 512];
    loop {
        match socket.try_recv(&mut signal) {
            Ok(count) => assert!(signal[..count]
                .split(|byte| *byte == b'\n')
                .all(|field| field != b"READY=1")),
            Err(error) if error.kind() == StdErrorKind::WouldBlock => break,
            Err(error) => return Err(error.into()),
        }
    }
    assert!(gateway
        .client
        .get(format!("{}/health/ready", gateway.origin))
        .send()
        .await
        .is_err());
    fs::rename(log, root.join(failed_log))?;
    gateway.child = None;
    Ok(())
}

#[tokio::test]
async fn database_failure_releases_owners() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    let route = "/system/lifecycle";
    let first = gateway.ok(Method::GET, route, &admin, None).await?;
    let run_id = Uuid::parse_str(field(&first, "run_id")?)?;
    gateway.stop().await?;

    let root = gateway.directory.path();
    let database = root.join("data/ng-gateway.db");
    let identity = database.metadata()?;
    let marker = root.join("data/ng-gateway.db.identity/installation.json");
    let manifest = fs::read(&marker)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join("data/ng-gateway.db.gateway-lock"))?;
    lock.try_lock()?;
    let socket = UnixDatagram::bind(root.join("notify.socket"))?;

    verify_failed_startup(
        &mut gateway,
        &socket,
        &["Database", "another Gateway owns this SQLite installation"],
        "database-startup-failure.log",
    )
    .await?;
    drop(lock);

    gateway.spawn().await?;
    notice(&socket, b"READY=1").await?;
    let reopened = database.metadata()?;
    assert_eq!(
        (reopened.dev(), reopened.ino()),
        (identity.dev(), identity.ino())
    );
    assert_eq!(fs::read(marker)?, manifest);
    let login = gateway
        .login(
            "system_admin",
            "Independent acceptance credential 123",
            Uuid::new_v4(),
        )
        .await?;
    let recovered = gateway
        .ok(Method::GET, route, field(&login, "token")?, None)
        .await?;
    let prior = &recovered["previous_run"];
    assert_eq!(Uuid::parse_str(field(prior, "run_id")?)?, run_id);
    assert_eq!(prior["outcome"], "clean");
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test]
async fn logging_failure_releases_writer() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    gateway.stop().await?;
    let root = gateway.directory.path();
    let blocked = root.join("file-in-place-of-log-directory");
    fs::write(&blocked, b"original file")?;
    let config = fs::read_to_string(&gateway.config)?;
    fs::write(
        &gateway.config,
        format!("{config}\n[logging.output.file]\nenabled = true\ndir = \"file-in-place-of-log-directory\"\n"),
    )?;
    let socket = UnixDatagram::bind(root.join("notify.socket"))?;
    verify_failed_startup(
        &mut gateway,
        &socket,
        &["Logging", "AlreadyExists"],
        "logging-startup-failure.log",
    )
    .await?;
    assert_eq!(fs::read(blocked)?.as_slice(), b"original file");
    fs::write(&gateway.config, config)?;
    gateway.spawn().await?;
    notice(&socket, b"READY=1").await?;
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probes_and_notifications_agree_with_the_prior_run_after_clean_stop_and_kill() -> TestResult
{
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    let path = "/system/lifecycle";
    assert_eq!(
        gateway
            .send_request(Method::GET, path, None, None)
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    for probe in ["/health/live", "/health/ready"] {
        let response = gateway
            .client
            .get(format!("{}{probe}", gateway.origin))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await?, "OK");
    }
    let first = gateway.ok(Method::GET, path, &admin, None).await?;
    let first_id = Uuid::parse_str(field(&first, "run_id")?)?;
    assert_eq!(first["phase"], "ready");
    assert_eq!(first["live"], true);
    assert_eq!(first["management_ready"], true);
    assert_eq!(first["persistence_ready"], true);
    assert!(first["previous_run"].is_null());
    let used: usize = field(&first, "managed_bytes_used")?.parse()?;
    let limit: usize = field(&first, "managed_bytes_limit")?.parse()?;
    let runtime: usize = field(&first, "runtime_bytes_used")?.parse()?;
    assert!(runtime > 0 && used >= runtime && used <= limit);
    gateway.stop().await?;
    let socket = UnixDatagram::bind(gateway.directory.path().join("notify.socket"))?;
    gateway.spawn().await?;
    notice(&socket, b"READY=1").await?;
    notice(&socket, b"WATCHDOG=1").await?;
    let login = gateway
        .login(
            "system_admin",
            "Independent acceptance credential 123",
            Uuid::new_v4(),
        )
        .await?;
    let second = gateway
        .ok(Method::GET, path, field(&login, "token")?, None)
        .await?;
    let prior = &second["previous_run"];
    assert_eq!(Uuid::parse_str(field(prior, "run_id")?)?, first_id);
    assert_eq!(prior["outcome"], "clean");
    assert!(prior["forwarding"]["publication_wakes"].is_string());
    assert_eq!(prior["deliveries"]["captured"], "0");
    assert_eq!(prior["deliveries"]["broker_acknowledged"], "0");
    let second_id = Uuid::parse_str(field(&second, "run_id")?)?;
    let mut running = gateway.child.take().ok_or("missing private host")?;
    running.kill()?;
    assert!(!running.wait()?.success());
    gateway.spawn().await?;
    notice(&socket, b"READY=1").await?;
    let login = gateway
        .login(
            "system_admin",
            "Independent acceptance credential 123",
            Uuid::new_v4(),
        )
        .await?;
    let third = gateway
        .ok(Method::GET, path, field(&login, "token")?, None)
        .await?;
    let prior = &third["previous_run"];
    assert_eq!(Uuid::parse_str(field(prior, "run_id")?)?, second_id);
    assert_eq!(prior["outcome"], "unconfirmed");
    assert!(prior["forwarding"].is_null());
    assert!(prior["deliveries"].is_null());
    gateway.stop().await?;
    notice(&socket, b"STOPPING=1").await?;
    gateway.completed = true;
    Ok(())
}
