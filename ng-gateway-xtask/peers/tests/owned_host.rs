//! Transport roles must not contact an arbitrary URL or open a substituted database.
use anyhow::{ensure, Context, Result as AnyhowResult};
use httparse::Request as HttpRequest;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{ErrorKind as StdErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::{symlink, MetadataExt},
    path::Path,
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

fn request(root: &Path, role: &str, body: &Value) -> AnyhowResult<Output> {
    let exe = env::var_os("CARGO_BIN_EXE_ng-gateway-verification-peer")
        .context("Missing verification program")?;
    let mut child = Command::new(exe)
        .arg(role)
        .current_dir(root)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .context("No request pipe")?
        .write_all(&serde_json::to_vec(body)?)?;
    Ok(child.wait_with_output()?)
}

#[test]
fn inspection_never_creates_or_follows_a_replaced_database() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::create_dir(root.join("data"))?;
    let file = root.join("data/ng-gateway.db");
    let original = root.join("original");
    let db = Connection::open(&file)?;
    // The independent fixture encodes -13.25 and 1024.5 as IEEE-754 bits.
    db.execute_batch(r#"CREATE TABLE point(id INTEGER PRIMARY KEY,unit TEXT,min_value TEXT,max_value TEXT,driver_config TEXT);
        INSERT INTO point VALUES(7,'kPa','f:c02a800000000000','f:4090020000000000','{"address":11}');
        INSERT INTO point VALUES(8,'kPa','-13.25','1024.5','{"address":11}');
        INSERT INTO point VALUES(9,'kPa','i:-9007199254740993','i:9007199254740993','{"address":11}');"#)?;
    db.close().map_err(|(_, e)| e)?;
    let before = fs::read(&file)?;
    let meta = file.metadata()?;
    let input = json!({"device":meta.dev(),"inode":meta.ino(),"point":7});
    let first = request(root, "inspect-point", &input)?;
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&first.stdout)?,
        json!({"unit":"kPa","min_value":-13.25,"max_value":1024.5,"driver_config":{"address":11}})
    );
    let mut another = input.clone();
    another["point"] = json!(8);
    assert!(!request(root, "inspect-point", &another)?.status.success());
    another["point"] = json!(9);
    let wide = request(root, "inspect-point", &another)?;
    assert!(wide.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&wide.stdout)?,
        json!({"unit":"kPa","min_value":"-9007199254740993","max_value":"9007199254740993","driver_config":{"address":11}})
    );
    assert_eq!(fs::read(&file)?, before);
    fs::rename(&file, &original)?;
    assert!(!request(root, "inspect-point", &input)?.status.success());
    assert!(!file.try_exists()?);
    symlink(&original, &file)?;
    assert!(!request(root, "inspect-point", &input)?.status.success());
    fs::remove_file(&file)?;
    fs::write(&file, &before)?;
    assert!(!request(root, "inspect-point", &input)?.status.success());
    Ok(())
}

#[test]
fn gateway_api_does_not_accept_a_destination_or_unregistered_route() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    for route in [
        "https://example.invalid",
        "//example.invalid",
        "/api/point/detail/../user",
        "/api/point/page?device_id=1&key=sdk-reference-register&extra=1",
        "/api/point/page?device_id=1&key=sdk-linux-register&extra=1",
        "/api/system/resource-quotas/apps/../delivery-queue",
        "/api/system/resource-quotas/apps/1/delivery-queue/changes",
        "/api/driver/referenced/1/other",
        "/api/unknown",
    ] {
        let refused = request(
            temp.path(),
            "gateway-http",
            &json!({"method":"GET","path":route}),
        )?;
        assert!(!refused.status.success());
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("Unregistered verification endpoint")
        );
    }
    Ok(())
}

#[test]
fn sdk_upload_requires_an_explicit_registered_target() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join(".gateway-port"), "1")?;
    fs::write(dir.path().join(".gateway-session"), "disposable")?;
    for body in [
        Value::Null,
        json!("other"),
        json!("../native"),
        json!({"file":"x"}),
    ] {
        let response = request(
            dir.path(),
            "gateway-http",
            &json!({"method":"POST","path":"/api/driver/probe","body":body}),
        )?;
        assert!(!response.status.success());
        assert!(
            String::from_utf8_lossy(&response.stderr).contains("Unregistered SDK module target")
        );
    }
    Ok(())
}

#[test]
fn quota_receipts_require_the_owned_generation_and_reject_extra_rows() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let config = root.join("gateway.toml");
    let data = root.join("data");
    fs::create_dir(&data)?;
    let file = data.join("ng-gateway.db");
    fs::write(&config, b"abc")?;
    let config_id = config.metadata()?;
    let db = Connection::open(&file)?;
    db.execute_batch("CREATE TABLE resource_quota_change (
        operation_id TEXT PRIMARY KEY, actor_id INTEGER, request_id TEXT, phase INTEGER,
        intent TEXT, applied_owner TEXT, applied_revision TEXT, created_at_ms INTEGER, updated_at_ms INTEGER
    );")?;
    let id = file.metadata()?;
    let input = json!({"database":{"device":id.dev(),"inode":id.ino()},
        "source":{"device":config_id.dev(),"inode":config_id.ino()}});
    let read = |request_body: &Value| request(root, "quota-journal", request_body);
    let first = read(&input)?;
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let empty = serde_json::from_slice::<Value>(&first.stdout)?;
    assert_eq!(
        empty,
        json!({"sourceHash":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","rows":[]})
    );
    db.execute_batch("INSERT INTO resource_quota_change VALUES('operation',17,'request',3,'{}','owner','2',100,103);")?;
    let before = fs::read(&file)?;
    let applied = read(&input)?;
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&applied.stdout)?["rows"],
        json!([
        {"operation_id":"operation","actor_id":17,"request_id":"request","phase":3,"intent":"{}",
        "applied_owner":"owner","applied_revision":"2","created_at_ms":100,"updated_at_ms":103}])
    );
    assert_eq!(fs::read(&file)?, before);
    let mut wrong = input.clone();
    wrong["database"]["inode"] = json!(id.ino().wrapping_add(1));
    let result = read(&wrong)?;
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("does not belong"));
    fs::rename(&config, root.join("previous"))?;
    symlink(root.join("previous"), &config)?;
    let replaced = read(&input)?;
    assert!(!replaced.status.success() && replaced.stdout.is_empty());
    fs::remove_file(&config)?;
    fs::rename(root.join("previous"), &config)?;
    db.execute_batch(
        "INSERT INTO resource_quota_change VALUES('other',12,'unknown',1,'{}',NULL,NULL,99,101);",
    )?;
    let extra = read(&input)?;
    assert!(!extra.status.success() && extra.stdout.is_empty());
    assert!(String::from_utf8_lossy(&extra.stderr).contains("Multiple quota changes"));
    Ok(())
}

const HEAD_BYTES: usize = 2048;

/// Darwin can propagate the listener's nonblocking mode to accepted sockets.
/// A single read need not contain the entire request line, even on loopback.
fn request_head(stream: &mut TcpStream, method: &str, path: &str) -> AnyhowResult<()> {
    stream.set_nonblocking(false)?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut header = [0; HEAD_BYTES];
    let mut used = 0;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "Timed out waiting for the request head"
        );
        ensure!(used < header.len(), "Oversized loopback request head");
        stream.set_read_timeout(Some(remaining))?;
        let count = stream.read(&mut header[used..])?;
        ensure!(count > 0, "Incomplete loopback request head");
        used += count;
        // Even an empty one-character header consumes four bytes on the wire.
        let mut fields = [httparse::EMPTY_HEADER; HEAD_BYTES / 4];
        let mut head = HttpRequest::new(&mut fields);
        if head.parse(&header[..used])?.is_complete() {
            ensure!(
                head.method == Some(method) && head.path == Some(path) && head.version == Some(1),
                "Wrong loopback request target"
            );
            return Ok(());
        }
    }
}

/// Respond once, or intentionally close a fully received request before sending any headers.
fn observe(
    listener: TcpListener,
    method: &str,
    path: &str,
    reply: Option<&str>,
) -> AnyhowResult<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut stream = loop {
        match listener.accept() {
            Ok((connection, peer)) => {
                ensure!(peer.ip().is_loopback(), "Unowned HTTP client");
                break connection;
            }
            Err(error) if error.kind() == StdErrorKind::WouldBlock => {
                ensure!(Instant::now() < deadline, "No direct loopback request");
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error.into()),
        }
    };
    request_head(&mut stream, method, path)?;
    if let Some(response) = reply {
        stream.set_write_timeout(Some(Duration::from_secs(1)))?;
        write!(stream, "HTTP/1.1 {response}")?;
    }
    Ok(())
}

#[test]
fn a_split_or_unfinished_loopback_header_is_not_a_complete_request_line() -> AnyhowResult<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let mut sender = TcpStream::connect(listener.local_addr()?)?;
    let (mut receiver, _) = listener.accept()?;
    receiver.set_nonblocking(true)?;
    assert!(receiver
        .peek(&mut [0; 1])
        .is_err_and(|err| err.kind() == StdErrorKind::WouldBlock));
    sender.write_all(b"GET /hea")?;
    let continuation = thread::spawn(move || {
        thread::sleep(Duration::from_millis(25));
        sender.write_all(b"lth/ready HTTP/1.1\r\nHost: localhost\r\n\r\n")
    });
    let result = request_head(&mut receiver, "GET", "/health/ready");
    continuation
        .join()
        .map_err(|_| anyhow::anyhow!("Split request failed"))??;
    result?;
    for (payload, reason) in [
        (b"GET /health/ready HTTP/1.1\r\n".to_vec(), "Incomplete"),
        (b"POST /health/ready HTTP/1.1\r\n\r\n".to_vec(), "Wrong"),
        (
            b"GET /health/ready-extra HTTP/1.1\r\n\r\n".to_vec(),
            "Wrong",
        ),
        (vec![b'X'; HEAD_BYTES + 1], "Oversized"),
    ] {
        let mut sender = TcpStream::connect(listener.local_addr()?)?;
        let (mut receiver, _) = listener.accept()?;
        sender.write_all(&payload)?;
        drop(sender);
        let cause = request_head(&mut receiver, "GET", "/health/ready")
            .expect_err("Invalid bounded request");
        assert!(cause.to_string().contains(reason), "{cause}");
    }
    Ok(())
}

/// R089. Exercise the real client with a dead proxy and a redirect to the successful health route.
#[test]
fn lifecycle_health_uses_only_the_owned_address_and_never_follows_redirects() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    fs::write(
        dir.path().join(".gateway-port"),
        listener.local_addr()?.port().to_string(),
    )?;
    let exe = env::var_os("CARGO_BIN_EXE_ng-gateway-verification-peer").context("Missing peer")?;
    for (name, reply, outcome) in [
        ("ready", "200 OK\r\nContent-Length: 2\r\n\r\nOK", true),
        (
            "live",
            "302 Found\r\nLocation: /health/ready\r\nContent-Length: 0\r\n\r\n",
            false,
        ),
        ("ready", "200 OK\r\nContent-Length: 3\r\n\r\nOK!", false),
    ] {
        let client = listener.try_clone()?;
        let server =
            thread::spawn(move || observe(client, "GET", &format!("/health/{name}"), Some(reply)));
        let peer = Command::new(&exe)
            .current_dir(dir.path())
            .env_clear()
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("http_proxy", "http://127.0.0.1:1")
            .env("NO_PROXY", "")
            .args(["gateway-health", name])
            .output();
        server
            .join()
            .map_err(|_| anyhow::anyhow!("Health fixture failed"))??;
        let result = peer?;
        assert!(result.status.success());
        assert_eq!(serde_json::from_slice::<bool>(&result.stdout)?, outcome);
        assert!(listener
            .accept()
            .is_err_and(|e| e.kind() == StdErrorKind::WouldBlock));
    }
    Ok(())
}

#[test]
fn lifecycle_journal_is_read_only_and_requires_both_slot_and_inode() -> AnyhowResult<()> {
    let root = tempfile::tempdir()?;
    fs::create_dir(root.path().join("data"))?;
    let file = root.path().join("data/ng-gateway.db");
    let conn = Connection::open(&file)?;
    let first = Uuid::new_v4().to_string();
    let previous = Uuid::new_v4().to_string();
    conn.execute_batch(
        "CREATE TABLE gateway_run(slot INTEGER PRIMARY KEY,run_id TEXT,publication_wakes INTEGER);",
    )?;
    conn.execute(
        "INSERT INTO gateway_run VALUES(0,?1,NULL),(1,?2,NULL)",
        [&first, &previous],
    )?;
    let id = file.metadata()?;
    let input = json!({"device":id.dev(),"inode":id.ino()});
    let actual = request(root.path(), "gateway-runs", &input)?;
    assert!(
        actual.status.success(),
        "{}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&actual.stdout)?,
        json!([[0, first, null], [1, previous, null]])
    );
    conn.execute("INSERT INTO gateway_run VALUES(2,?1,NULL)", [previous])?;
    assert!(!request(root.path(), "gateway-runs", &input)?
        .status
        .success());
    conn.close().map_err(|(_, e)| e)?;
    fs::rename(&file, root.path().join("original"))?;
    assert!(!request(root.path(), "gateway-runs", &input)?
        .status
        .success());
    assert!(!file.exists());
    Ok(())
}

/// A published Docker port may accept TCP before the HTTP listener has started.
#[test]
fn closed_before_headers_only_marks_readiness_unavailable() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    fs::write(
        dir.path().join(".gateway-port"),
        listener.local_addr()?.port().to_string(),
    )?;
    for (method, path, ready) in [
        ("GET", "/health/ready", true),
        ("POST", "/api/auth/login", false),
    ] {
        let port = listener.try_clone()?;
        let server = thread::spawn(move || observe(port, method, path, None));
        let observed = request(
            dir.path(),
            "gateway-http",
            &json!({"method":method,"path":path}),
        );
        server
            .join()
            .map_err(|_| anyhow::anyhow!("HTTP disconnect fixture failed"))??;
        let observed = observed?;
        assert_eq!(observed.status.success(), ready);
        if ready {
            assert_eq!(observed.stdout, b"0\n");
        } else {
            assert!(String::from_utf8_lossy(&observed.stderr)
                .contains("Disposable HTTP transport failed"));
        }
    }
    Ok(())
}
