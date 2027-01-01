//! Independent Linux hostapd station iterator over a real Unix datagram socket.

use anyhow::{bail, ensure, Context, Result};
use serde::Serialize;
use std::{
    env,
    ffi::OsString,
    fs::File,
    io::{self, ErrorKind},
    os::{
        linux::net::SocketAddrExt,
        unix::{
            fs::MetadataExt,
            net::{SocketAddr, UnixDatagram},
        },
    },
    path::Path,
    process::ExitCode,
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Eq, PartialEq)]
enum Mode {
    Normal,
    Silent,
    Partial,
    Large,
    Malformed,
    Cycle,
    Slow,
}

struct Trial {
    mode: Mode,
    stations: u32,
    payload: usize,
}

impl Trial {
    fn parse(arguments: impl Iterator<Item = OsString>) -> Result<Self> {
        let args = arguments.take(4).collect::<Vec<_>>();
        let [mode, stations, payload] = args.as_slice() else {
            bail!("Expected mode, stations and payload")
        };
        let mode = match mode.to_str() {
            Some("normal") => Mode::Normal,
            Some("timeout") => Mode::Silent,
            Some("partial_timeout") => Mode::Partial,
            Some("oversize") => Mode::Large,
            Some("malformed") => Mode::Malformed,
            Some("cycle") => Mode::Cycle,
            Some("slow") => Mode::Slow,
            _ => bail!("Unknown station reply"),
        };
        let stations = stations
            .to_str()
            .context("Invalid station count")?
            .parse::<u32>()?;
        let payload = payload
            .to_str()
            .context("Invalid payload")?
            .parse::<usize>()?;
        ensure!(
            stations <= 1024 && payload <= 65536 && (mode != Mode::Large || payload > 0),
            "Invalid datagram fixture bounds"
        );
        Ok(Self {
            mode,
            stations,
            payload,
        })
    }
}

#[derive(Serialize)]
struct Receipt {
    requests: Vec<String>,
    stations_sent: u32,
    abstract_address: String,
    client_address_retired: bool,
}

fn sent(socket: &UnixDatagram, bytes: &[u8], destination: &SocketAddr) -> io::Result<()> {
    let n = socket.send_to_addr(bytes, destination)?;
    if n != bytes.len() {
        return Err(ErrorKind::WriteZero.into());
    }
    Ok(())
}

fn retired(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ECONNREFUSED | libc::ENOENT)
    )
}

/// Linux recvfrom includes the abstract namespace's leading NUL. SocketAddrExt omits it.
fn raw_address(sender: &SocketAddr) -> Result<String> {
    let name = sender
        .as_abstract_name()
        .context("Expected an abstract client address")?;
    let id = name
        .strip_prefix(b"nggw-")
        .context("Foreign station client")?;
    ensure!(
        id.len() == 32
            && id
                .iter()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')),
        "Malformed station client identity"
    );
    let mut raw = Vec::with_capacity(name.len() + 1);
    raw.push(0);
    raw.extend_from_slice(name);
    Ok(hex::encode(raw))
}

impl Trial {
    fn exchange(&self, server: &UnixDatagram) -> Result<Receipt> {
        let mut receipt = Receipt {
            requests: Vec::new(),
            stations_sent: 0,
            abstract_address: String::new(),
            client_address_retired: false,
        };
        let mut previous = None::<String>;
        let started = Instant::now();
        let lifetime = Duration::from_secs(15);
        let released = Path::new("release");
        let mut client = None;
        loop {
            ensure!(
                started.elapsed() < lifetime,
                "No station request before fixture deadline"
            );
            let mut buffer = [0; 128];
            let (length, address) = match server.recv_from(&mut buffer) {
                Ok(value) => value,
                Err(error)
                    if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
                {
                    if client.is_some() && released.try_exists()? {
                        break;
                    }
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let addr = raw_address(&address)?;
            if client.is_none() {
                receipt.abstract_address = addr;
                File::create_new("entered")?;
            } else {
                ensure!(
                    addr == receipt.abstract_address,
                    "Station query crossed client addresses"
                );
            }
            client = Some(address);
            let target = client.as_ref().context("No current client")?;
            let expected = match previous.as_ref() {
                None => "STA-FIRST".to_owned(),
                Some(mac) => format!("STA-NEXT {mac}"),
            };
            ensure!(
                buffer[..length] == *expected.as_bytes(),
                "Invalid hostapd command sequence"
            );
            receipt.requests.push(expected);
            let index = receipt.stations_sent;
            match self.mode {
                Mode::Silent => break,
                Mode::Partial if index == 1 => break,
                Mode::Large => {
                    sent(server, &vec![b'x'; self.payload], target)?;
                    break;
                }
                Mode::Malformed => {
                    sent(server, b"not-a-station\n", target)?;
                    break;
                }
                Mode::Cycle if let Some(mac) = &previous => {
                    sent(server, format!("{mac}\nsignal=-20\n").as_bytes(), target)?;
                    break;
                }
                _ => {}
            }
            if index >= self.stations {
                sent(server, b"FAIL\n", target)?;
                break;
            }
            if self.mode == Mode::Slow {
                thread::sleep(Duration::from_millis(30));
            }
            let [a, b, c, d] = index.to_be_bytes();
            let mac = format!("02:00:{a:02x}:{b:02x}:{c:02x}:{d:02x}");
            match sent(server, format!("{mac}\nsignal=-20\n").as_bytes(), target) {
                Ok(()) => {
                    previous = Some(mac);
                    receipt.stations_sent += 1;
                }
                Err(error) if self.mode == Mode::Slow && retired(&error) => {
                    receipt.client_address_retired = true;
                    return Ok(receipt);
                }
                Err(error) => return Err(error.into()),
            }
        }
        while !released.try_exists()? {
            ensure!(
                started.elapsed() < lifetime,
                "No release after station query"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let address = client.context("No station query")?;
        match sent(server, b"X", &address) {
            Err(error) if retired(&error) => receipt.client_address_retired = true,
            Err(error) => return Err(error.into()),
            Ok(()) => bail!("Client abstract address survived its query"),
        }
        Ok(receipt)
    }
}

/// Exchange a bounded series of Linux hostapd commands in the caller's private directory.
pub(super) fn run(arguments: impl Iterator<Item = OsString>) -> Result<ExitCode> {
    let trial = Trial::parse(arguments)?;
    let root = env::current_dir()?;
    let meta = root.metadata()?;
    ensure!(
        meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o077 == 0
            && root.read_dir()?.next().is_none(),
        "Station fixture requires its own empty private directory"
    );
    let server = UnixDatagram::bind(root.join("wlan0"))?;
    server.set_read_timeout(Some(Duration::from_millis(50)))?;
    server.set_write_timeout(Some(Duration::from_millis(50)))?;
    File::create_new("ready")?;
    let result = trial.exchange(&server)?;
    serde_json::to_writer(File::create_new("peer-result.json")?, &result)?;
    Ok(ExitCode::SUCCESS)
}
