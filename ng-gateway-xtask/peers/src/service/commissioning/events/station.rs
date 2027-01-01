//! Drive one compiled reference station using a bounded, synchronous command
//! channel. Its stdout remains an independent source for the outer verifier.
use super::{mms, relay::Relay, Protocol};
use anyhow::{ensure, Context, Result as AnyhowResult};
use std::{
    fs::{self, File},
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener},
    path::Path,
    process::{Child, Command, Stdio},
    str,
    time::{Duration, Instant},
};
use tokio::time::sleep;

const LOG_BYTES: u64 = 4 * 1024 * 1024;

struct Process {
    child: Child,
    reader: File,
    bytes: u64,
    tail: Vec<u8>,
    retired: bool,
}

impl Drop for Process {
    fn drop(&mut self) {
        if !self.retired {
            if let Err(error) = self.child.kill() {
                eprintln!("Reference cancellation: {error}");
            }
            if let Err(error) = self.child.wait() {
                eprintln!("Reference termination: {error}");
            }
        }
    }
}

impl Process {
    fn start(
        program: &Path,
        prefix: &str,
        port: u16,
        width: usize,
        lane: usize,
        epoch: u8,
    ) -> AnyhowResult<Self> {
        let log = format!("{prefix}.log");
        let sink = File::create_new(&log)?;
        let reader = File::open(&log)?;
        let child = Command::new(program)
            .env_clear()
            .args([
                port.to_string(),
                width.to_string(),
                lane.to_string(),
                epoch.to_string(),
            ])
            .stdin(Stdio::piped())
            .stdout(sink)
            .stderr(File::create_new(format!("{prefix}.err"))?)
            .spawn()?;
        Ok(Self {
            child,
            reader,
            bytes: 0,
            tail: Vec::new(),
            retired: false,
        })
    }

    fn send(&mut self, command: u8) -> AnyhowResult<()> {
        self.child
            .stdin
            .as_mut()
            .context("Missing station control")?
            .write_all(&[command])?;
        Ok(())
    }

    fn contains(&mut self, prefix: &str) -> AnyhowResult<bool> {
        let n = Read::by_ref(&mut self.reader)
            .take(LOG_BYTES + 1 - self.bytes)
            .read_to_end(&mut self.tail)?;
        self.bytes += n as u64;
        ensure!(self.bytes <= LOG_BYTES, "Oversized station transcript");
        let Some(end) = self.tail.iter().rposition(|b| *b == b'\n') else {
            return Ok(false);
        };
        let mut consumed = 0;
        let mut matched = false;
        // A fast restart can put READY and a registration in the same read.
        // Consume exactly one requested boundary and keep all later evidence.
        for line in str::from_utf8(&self.tail[..=end])?.split_inclusive('\n') {
            consumed += line.len();
            if line.starts_with(prefix) {
                matched = true;
                break;
            }
        }
        self.tail.drain(..consumed);
        Ok(matched)
    }

    async fn wait_for(&mut self, prefix: &str, limit: Duration) -> AnyhowResult<()> {
        let deadline = Instant::now() + limit;
        while !self.contains(prefix)? {
            ensure!(Instant::now() < deadline, "Timed out waiting for {prefix}");
            if let Some(status) = self.child.try_wait()? {
                self.retired = true;
                anyhow::bail!("Station exited before {prefix}: {status}");
            }
            sleep(Duration::from_millis(3)).await;
        }
        Ok(())
    }

    async fn close(mut self) -> AnyhowResult<()> {
        self.send(b'x')?;
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            if let Some(status) = self.child.try_wait()? {
                self.retired = true;
                ensure!(status.success(), "Independent station failed: {status}");
                return Ok(());
            }
            ensure!(Instant::now() < deadline, "Station did not retire");
            sleep(Duration::from_millis(5)).await;
        }
    }
}

pub(super) struct Station {
    pub port: u16,
    protocol: Protocol,
    prefix: String,
    process: Process,
    relay: Option<Relay>,
}

impl Station {
    pub async fn start(
        program: &Path,
        protocol: Protocol,
        lane: usize,
        width: usize,
        reopen: Option<u16>,
    ) -> AnyhowResult<Self> {
        let epoch = u8::from(reopen.is_some());
        let prefix = format!("station-{lane}-{epoch}");
        let port = match (protocol, reopen) {
            (Protocol::Opcua, Some(port)) => port,
            _ => TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
                .local_addr()?
                .port(),
        };
        ensure!(port > 1024, "Refusing a privileged test port");
        let mut process = Process::start(program, &prefix, port, width, lane, epoch)?;
        process
            .wait_for(&format!("READY {port} {lane} "), Duration::from_secs(45))
            .await?;
        let relay = match protocol {
            Protocol::Opcua => None,
            Protocol::Iec61850 => {
                Some(Relay::bind(reopen.unwrap_or(0), port, width / mms::MEMBERS).await?)
            }
        };
        Ok(Self {
            port: relay.as_ref().map_or(port, |relay| relay.port),
            protocol,
            prefix,
            process,
            relay,
        })
    }

    pub fn record(&self) {
        if let Some(link) = &self.relay {
            link.record();
        }
    }

    pub async fn seal(&self) -> AnyhowResult<()> {
        if let Some(link) = &self.relay {
            link.seal().await?;
        }
        Ok(())
    }

    pub async fn milestone(&mut self) -> AnyhowResult<()> {
        self.process.send(b'?')?;
        let marker = match self.protocol {
            Protocol::Opcua => "FACT state ",
            Protocol::Iec61850 => "READS state ",
        };
        self.process.wait_for(marker, Duration::from_secs(12)).await
    }

    pub fn issue(&mut self, event: u8) -> AnyhowResult<()> {
        if let (b'a', Some(relay)) = (event, &self.relay) {
            relay.arm()?;
        }
        self.process.send(event)
    }

    pub async fn applied(&mut self, event: u8) -> AnyhowResult<()> {
        if let (b'a', Some(relay)) = (event, &mut self.relay) {
            return relay.first_report().await;
        }
        self.process
            .wait_for(
                &format!("ISSUED {} ", char::from(event)),
                Duration::from_secs(10),
            )
            .await
    }

    /// An incoming frame alone cannot confirm the source update.
    pub fn confirm_full_report(&mut self) -> AnyhowResult<()> {
        let relay = self.relay.as_ref().context("Missing report relay")?;
        ensure!(
            self.process.contains("ISSUED a ")?,
            "Missing publisher's full update after settling"
        );
        relay.finish_full_report()
    }

    pub async fn wait_for_recovery(&mut self) -> AnyhowResult<()> {
        let marker = match self.protocol {
            Protocol::Opcua => "FACT registered ",
            Protocol::Iec61850 => "COUNT primed ",
        };
        self.process.wait_for(marker, Duration::from_secs(60)).await
    }

    pub async fn retire(mut self) -> AnyhowResult<()> {
        if let Some(link) = self.relay {
            let frames = link.retire().await?;
            File::create_new(format!("{}.wire", self.prefix))?.write_all(&frames.requests)?;
            if let Some(inbound) = frames.inbound {
                File::create_new(format!("{}.first", self.prefix))?.write_all(&inbound.first)?;
                File::create_new(format!("{}.offset", self.prefix))?
                    .write_all(&inbound.offset.to_le_bytes())?;
                File::create_new(format!("{}.inbound", self.prefix))?.write_all(&inbound.reads)?;
                File::create_new(format!("{}.forward", self.prefix))?.write_all(&inbound.writes)?;
            }
            // A remote close precedes the server's local exit command.
            self.process
                .wait_for("COUNT offline ", Duration::from_secs(5))
                .await?;
        }
        self.process.close().await?;
        ensure!(
            fs::metadata(format!("{}.log", self.prefix))?.len() <= LOG_BYTES,
            "Station log overflow"
        );
        Ok(())
    }
}
