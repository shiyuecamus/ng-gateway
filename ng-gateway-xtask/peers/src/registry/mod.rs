//! Anonymous, finite sparse registry for four externally verified SDK packages.
//! Never derive a filesystem path from an HTTP request.
use anyhow::{ensure, Context, Result as AnyhowResult};
use httparse::{Request, Status, EMPTY_HEADER};
use rustix::{
    event::{poll, PollFd, PollFlags},
    io::Errno,
    process::getppid,
    time::Timespec,
};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag,
};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind as StdErrorKind, Read, Result as StdResult, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    os::unix::fs::OpenOptionsExt,
    process,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

pub(super) mod upstream;

const NAMES: [&str; 4] = [
    "ng-gateway-error",
    "ng-gateway-models",
    "ng-gateway-plugin-wire",
    "ng-gateway-sdk",
];
const MAX_CLIENTS: usize = 8;
const MAX_REQUESTS: u32 = 512;
const MAX_HEADER: usize = 8192;
const DEADLINE: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    version: String,
    host: String,
    packages: [Package; 4],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Package {
    name: String,
    index: String,
    archive: String,
}

/// A single immutable snapshot per route. Connections hold only offsets.
struct Registry {
    host: String,
    entries: BTreeMap<String, Vec<u8>>,
}

fn read_file(path: &str, sha: &str, limit: u64) -> AnyhowResult<Vec<u8>> {
    let input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = input.metadata()?;
    ensure!(
        meta.is_file() && (1..=limit).contains(&meta.len()),
        "Invalid registry member {path}"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    input.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == meta.len() && hex::encode(Sha256::digest(&bytes)) == sha,
        "Changed registry member {path}"
    );
    Ok(bytes)
}

impl Registry {
    /// Validate every package before telling the parent which endpoint is ready.
    fn load(input: Input, port: u16) -> AnyhowResult<Self> {
        ensure!(
            matches!(input.host.as_str(), "127.0.0.1" | "host.docker.internal"),
            "Invalid registry advertisement"
        );
        let version = input.version;
        ensure!(
            !version.is_empty()
                && version.len() <= 64
                && version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b)),
            "Invalid registry version"
        );
        let host = format!("{}:{port}", input.host);
        let config = json!({"dl":format!("http://{host}/download/{{crate}}/{{version}}"),"auth-required":false});
        let mut entries = BTreeMap::from([("/config.json".into(), serde_json::to_vec(&config)?)]);
        for (package, name) in input.packages.into_iter().zip(NAMES) {
            ensure!(package.name == name, "Wrong registry package order");
            let index = read_file(&format!("{name}.index"), &package.index, 1024 * 1024)?;
            let archive = read_file(&format!("{name}.crate"), &package.archive, 64 * 1024 * 1024)?;
            entries.insert(format!("/ng/-g/{name}"), index);
            entries.insert(format!("/download/{name}/{version}"), archive);
        }
        Ok(Self { host, entries })
    }

    /// One request per connection. Unknown paths and bodies have no interpretation.
    fn response(&self, bytes: &[u8]) -> Option<Response> {
        let mut headers = [EMPTY_HEADER; 48];
        let mut request = Request::new(&mut headers);
        let consumed = match request.parse(bytes) {
            Ok(Status::Complete(n)) => n,
            Ok(Status::Partial) if bytes.len() < MAX_HEADER => return None,
            _ => return Some(Response::error("400 Bad Request")),
        };
        let mut hosts = request
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("host"));
        let matches = hosts
            .next()
            .is_some_and(|h| h.value == self.host.as_bytes())
            && hosts.next().is_none();
        if !matches
            || consumed != bytes.len()
            || request.headers.iter().any(|h| {
                h.name.eq_ignore_ascii_case("authorization")
                    || h.name.eq_ignore_ascii_case("transfer-encoding")
                    || (h.name.eq_ignore_ascii_case("content-length") && h.value != b"0")
            })
        {
            return Some(Response::error("400 Bad Request"));
        }
        if request.method != Some("GET") {
            return Some(Response::error("405 Method Not Allowed"));
        }
        let Some((route, body)) = request.path.and_then(|p| self.entries.get_key_value(p)) else {
            return Some(Response::error("404 Not Found"));
        };
        Some(Response::new("200 OK", Some(route.clone()), body.len()))
    }
}

/// A response never duplicates its large immutable body for a slow reader.
struct Response {
    route: Option<String>,
    header: Vec<u8>,
    sent: usize,
}

impl Response {
    fn new(status: &str, route: Option<String>, size: usize) -> Self {
        let header=format!("HTTP/1.1 {status}\r\nContent-Length: {size}\r\nConnection: close\r\nCache-Control: no-cache\r\n\r\n").into_bytes();
        Self {
            route,
            header,
            sent: 0,
        }
    }

    fn error(status: &str) -> Self {
        Self::new(status, None, 0)
    }
}

/// One bounded HTTP header and one absolute expiry, including write time.
struct Client {
    stream: TcpStream,
    started: Instant,
    header: Vec<u8>,
    reply: Option<Response>,
}

impl Client {
    fn advance(
        &mut self,
        registry: &Registry,
        served: &mut BTreeMap<String, u32>,
    ) -> StdResult<bool> {
        if self.started.elapsed() >= DEADLINE {
            return Ok(true);
        }
        if self.reply.is_none() {
            let mut buf = [0; MAX_HEADER];
            let remaining = MAX_HEADER - self.header.len();
            match self.stream.read(&mut buf[..remaining]) {
                Ok(0) => return Ok(true),
                Ok(size) => self.header.extend_from_slice(&buf[..size]),
                Err(e) if e.kind() == StdErrorKind::WouldBlock => return Ok(false),
                Err(e) => return Err(e),
            }
            self.reply = registry.response(&self.header);
        }
        let Some(reply) = &mut self.reply else {
            return Ok(false);
        };
        let payload = reply
            .route
            .as_ref()
            .and_then(|key| registry.entries.get(key))
            .map_or(&[][..], Vec::as_slice);
        let pending = if reply.sent < reply.header.len() {
            &reply.header[reply.sent..]
        } else {
            &payload[reply.sent - reply.header.len()..]
        };
        match self.stream.write(&pending[..pending.len().min(64 * 1024)]) {
            Ok(0) => return Ok(true),
            Ok(n) => reply.sent += n,
            Err(e) if e.kind() == StdErrorKind::WouldBlock => return Ok(false),
            Err(e) => return Err(e),
        }
        if reply.sent == reply.header.len() + payload.len() {
            if let Some(key) = reply.route.take() {
                *served.entry(key).or_default() += 1;
            }
            return Ok(true);
        }
        Ok(false)
    }
}

/// One bounded event loop owns listener, clients and counters. No client task
/// can outlive the loop, including during parent loss or a stalled download.
pub(super) fn serve() -> AnyhowResult<()> {
    let parent = getppid();
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [SIGINT, SIGTERM] {
        flag::register(sig, Arc::clone(&stop))?;
    }
    let mut data = Vec::new();
    io::stdin().take(8193).read_to_end(&mut data)?;
    ensure!(data.len() <= 8192, "Oversized registry request");
    let input: Input = serde_json::from_slice(&data)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let registry = Registry::load(input, port)?;
    let mut ready = File::create_new("ready.pending")?;
    serde_json::to_writer(&mut ready, &json!({"pid":process::id(),"port":port}))?;
    ready.sync_all()?;
    fs::hard_link("ready.pending", "ready.json")?;
    fs::remove_file("ready.pending")?;
    let mut active: Vec<Client> = Vec::with_capacity(MAX_CLIENTS);
    let mut served = BTreeMap::new();
    let mut accepted = 0u32;
    let mut abandoned = 0u32;
    let timeout = Timespec::try_from(Duration::from_millis(100))?;
    while !stop.load(Ordering::Acquire) {
        ensure!(getppid() == parent, "Registry parent exited");
        let mut fds = Vec::with_capacity(MAX_CLIENTS + 1);
        if active.len() < MAX_CLIENTS {
            fds.push(PollFd::new(&listener, PollFlags::IN));
        }
        for client in &active {
            let flag = if client.reply.is_some() {
                PollFlags::OUT
            } else {
                PollFlags::IN
            };
            fds.push(PollFd::new(&client.stream, flag));
        }
        match poll(&mut fds, Some(&timeout)) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(e) => return Err(e).context("Wait on loopback registry"),
        }
        drop(fds);
        while active.len() < MAX_CLIENTS {
            let (stream, peer) = match listener.accept() {
                Ok(accepted) => accepted,
                Err(error) if error.kind() == StdErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            };
            accepted += 1;
            ensure!(
                accepted <= MAX_REQUESTS && peer.ip().is_loopback(),
                "Registry request budget or peer mismatch"
            );
            stream.set_nonblocking(true)?;
            active.push(Client {
                stream,
                started: Instant::now(),
                header: Vec::with_capacity(MAX_HEADER),
                reply: None,
            });
        }
        for i in (0..active.len()).rev() {
            match active[i].advance(&registry, &mut served) {
                Ok(false) => continue,
                Ok(true) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        StdErrorKind::ConnectionReset
                            | StdErrorKind::BrokenPipe
                            | StdErrorKind::ConnectionAborted
                    ) =>
                {
                    abandoned += 1
                }
                Err(e) => return Err(e.into()),
            }
            active.swap_remove(i);
        }
    }
    drop(listener);
    abandoned += active.len() as u32;
    active.clear();
    println!(
        "{}",
        json!({"pid":process::id(),"port":port,"served":served,"accepted":accepted,"active":active.len(),"abandoned":abandoned})
    );
    Ok(())
}
