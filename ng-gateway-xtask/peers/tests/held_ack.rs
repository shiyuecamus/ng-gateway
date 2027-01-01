//! Independent connection generations own their packet identifiers.
use anyhow::{ensure, Context, Result as AnyhowResult};
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{ErrorKind as StdErrorKind, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[path = "unit/mqtt_reconnect/mod.rs"]
mod reconnect;

struct Relay(Child);
impl Drop for Relay {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

const ACK: [u8; 4] = [0x40, 2, 0x23, 0x17];

#[test]
fn only_the_original_telemetry_puback_is_delayed_and_consumed_once() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let broker = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    broker.set_nonblocking(true)?;
    let port = broker.local_addr()?.port();
    let program = env::var_os("CARGO_BIN_EXE_ng-gateway-verification-peer").context("No peer")?;
    let mut peer = Relay(
        Command::new(program)
            .arg("hold-puback")
            .current_dir(dir.path())
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    peer.0
        .stdin
        .take()
        .context("No broker input pipe")?
        .write_all(&serde_json::to_vec(&json!({"broker_port":port}))?)?;
    let wait = Instant::now();
    let bounded = || -> AnyhowResult<()> {
        ensure!(wait.elapsed() < Duration::from_secs(5), "Peer deadline");
        thread::sleep(Duration::from_millis(5));
        Ok(())
    };
    let ready = dir.path().join("ready.json");
    while !ready.try_exists()? {
        ensure!(peer.0.try_wait()?.is_none(), "No bound PUBACK peer");
        bounded()?;
    }
    let record: Value = serde_json::from_slice(&fs::read(ready)?)?;
    ensure!(
        record["broker_port"] == port && record["pid"] == peer.0.id(),
        "Wrong ready identity"
    );
    let listener: u16 = serde_json::from_value(record["port"].clone())?;
    let connect = |topic: &[u8]| -> AnyhowResult<TcpStream> {
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, listener))?;
        client.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut server = loop {
            match broker.accept() {
                Ok((s, _)) => break s,
                Err(err) if err.kind() == StdErrorKind::WouldBlock => bounded()?,
                Err(err) => return Err(err.into()),
            }
        };
        server.set_nonblocking(false)?;
        server.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut frame = vec![
            0x32,
            u8::try_from(topic.len() + 6)?,
            0,
            u8::try_from(topic.len())?,
        ];
        frame.extend_from_slice(topic);
        frame.extend_from_slice(&ACK[2..]);
        frame.extend_from_slice(b"{}");
        for chunk in frame.chunks(2) {
            client.write_all(chunk)?;
        }
        let mut received = vec![0; frame.len()];
        server.read_exact(&mut received)?;
        assert_eq!(frame, received);
        server.write_all(&ACK[..3])?;
        server.write_all(&ACK[3..])?;
        Ok(client)
    };
    let mut first = connect(b"v1/devices/me/telemetry")?;
    let seen = dir.path().join("publish-seen");
    while !seen.try_exists()? {
        bounded()?;
    }
    assert_eq!(fs::read(seen)?, ACK[2..]);
    let mut other = connect(b"v1/devices/me/attributes")?;
    let mut answer = [0; 4];
    other.read_exact(&mut answer)?;
    assert_eq!(answer, ACK);
    first.set_read_timeout(Some(Duration::from_millis(100)))?;
    let err = first.read(&mut answer).expect_err("ACK escaped early");
    assert!(matches!(
        err.kind(),
        StdErrorKind::TimedOut | StdErrorKind::WouldBlock
    ));
    fs::write(dir.path().join("release-puback"), b"release\n")?;
    first.set_read_timeout(Some(Duration::from_secs(2)))?;
    first.read_exact(&mut answer)?;
    assert_eq!(answer, ACK);
    drop(first);
    drop(other);
    kill_process(
        Pid::from_raw(i32::try_from(peer.0.id())?).context("No relay PID")?,
        Signal::TERM,
    )?;
    while peer.0.try_wait()?.is_none() {
        bounded()?;
    }
    assert!(peer.0.wait()?.success());
    let outcome: Value = serde_json::from_reader(peer.0.stdout.take().context("No raw witness")?)?;
    assert_eq!(outcome["held"], 1);
    assert_eq!(outcome["forwarded"], 1);
    assert_eq!(outcome["active"], 0);
    assert_eq!(outcome["connections"], 2);
    dir.close()?;
    Ok(())
}
