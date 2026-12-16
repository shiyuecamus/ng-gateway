//! Exercise the real isolated peer using only a loopback socket and fixed files.
use anyhow::{ensure, Context, Result as AnyhowResult};
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{Read, Write},
    net::TcpStream,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const NAMES: [&str; 4] = [
    "ng-gateway-error",
    "ng-gateway-models",
    "ng-gateway-plugin-wire",
    "ng-gateway-sdk",
];

/// Reap even if a negative assertion fails before the expected shutdown.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn request(port: u16, method: &str, path: &str) -> AnyhowResult<Vec<u8>> {
    let mut client = TcpStream::connect(("127.0.0.1", port))?;
    client.set_read_timeout(Some(Duration::from_secs(3)))?;
    write!(
        client,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = Vec::new();
    client.take(8192).read_to_end(&mut response)?;
    Ok(response)
}

/// An incomplete client must not block the other public packages or an orderly TERM.
#[test]
fn only_four_verified_archives_are_served_read_only() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let exe =
        env::var_os("CARGO_BIN_EXE_ng-gateway-verification-peer").context("Missing peer binary")?;
    let mut files = Vec::new();
    for name in NAMES {
        let index = format!("{{\"name\":\"{name}\"}}\n");
        fs::write(dir.path().join(format!("{name}.index")), &index)?;
        fs::write(dir.path().join(format!("{name}.crate")), name)?;
        files.push(json!({"name":name,"archive":hex::encode(Sha256::digest(name)),"index":hex::encode(Sha256::digest(index))}));
    }
    let spec = json!({"version":"0.5.0","host":"127.0.0.1","packages":files});
    let mut server = Running(
        Command::new(exe)
            .arg("registry")
            .current_dir(dir.path())
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    server
        .0
        .stdin
        .take()
        .context("No input")?
        .write_all(&serde_json::to_vec(&spec)?)?;
    let wait = Instant::now();
    let ready = dir.path().join("ready.json");
    while !ready.exists() {
        ensure!(
            server.0.try_wait()?.is_none(),
            "Registry exited before binding its private port"
        );
        ensure!(
            wait.elapsed() < Duration::from_secs(3),
            "Readiness timed out"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let response: Value = serde_json::from_slice(&fs::read(ready)?)?;
    assert_eq!(response["pid"], server.0.id());
    let port: u16 = serde_json::from_value(response["port"].clone())?;
    let mut slow = TcpStream::connect(("127.0.0.1", port))?;
    slow.write_all(b"GET /")?;
    let config = String::from_utf8(request(port, "GET", "/config.json")?)?;
    assert!(config.contains(&format!("http://127.0.0.1:{port}/download/")));
    for name in NAMES {
        let index = request(port, "GET", &format!("/ng/-g/{name}"))?;
        assert!(index.starts_with(b"HTTP/1.1 200 "));
        let archive = request(port, "GET", &format!("/download/{name}/0.5.0"))?;
        assert!(archive.ends_with(name.as_bytes()));
    }
    for (verb, route) in [
        ("POST", "/config.json"),
        ("GET", "/download/ng-gateway-sdk/0.4.0"),
        ("GET", "/../ng-gateway-sdk.crate"),
        ("GET", "/ng/-g/other"),
    ] {
        assert!(request(port, verb, route)?.starts_with(b"HTTP/1.1 4"));
    }
    kill_process(Pid::from_child(&server.0), Signal::TERM)?;
    let result = server.0.wait()?;
    assert!(result.success(), "{result}");
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    let summary: Value = serde_json::from_reader(server.0.stdout.take().context("No terminal")?)?;
    assert_eq!(summary["served"]["/config.json"], 1);
    assert_eq!(
        summary["served"]
            .as_object()
            .context("Missing reads")?
            .len(),
        9
    );
    assert_eq!(summary["active"], 0);
    Ok(())
}
