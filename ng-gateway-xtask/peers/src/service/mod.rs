//! Finite HTTP transport for a disposable SDK host. Secrets never enter argv or diagnostics.
use anyhow::{ensure, Context, Result as AnyhowResult};
use reqwest::{header::CONTENT_TYPE, redirect::Policy, Client, Method};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    env::consts,
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind as StdErrorKind, Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    str::{self, FromStr},
    thread,
    time::{Duration, Instant},
};
use tokio::runtime::Builder;
use uuid::Uuid;

pub(super) mod commissioning;
mod host;
pub(super) mod installation;
#[cfg(target_os = "linux")]
pub(super) mod systemd;

const PORT: &str = ".gateway-port";
const AUTH: &str = ".gateway-session";
const MAX_RESPONSE: usize = 4 * 1024 * 1024;
const LOGIN: &str = "/api/auth/login";
const READY: &str = "/health/ready";

/// Allocate a private endpoint once. The restart must use the same host configuration.
pub(super) fn select_port() -> AnyhowResult<()> {
    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = socket.local_addr()?.port();
    File::create_new(PORT)?.write_all(port.to_string().as_bytes())?;
    println!("{port}");
    Ok(())
}

pub(super) fn local_port() -> AnyhowResult<u16> {
    let port = str::from_utf8(&local(PORT, 5)?)?.parse::<u16>()?;
    ensure!(port > 0, "Missing temporary port");
    Ok(port)
}

#[derive(Clone, Copy)]
pub(super) enum Health {
    Ready,
    Live,
}

fn client(seconds: u64) -> AnyhowResult<Client> {
    Ok(Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(seconds))
        .http1_only()
        .build()?)
}

/// A redirect, different status, oversized reply or malformed body never establishes readiness.
pub(super) fn health(port: u16, kind: Health) -> AnyhowResult<bool> {
    let route = match kind {
        Health::Ready => READY,
        Health::Live => "/health/live",
    };
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?
        .block_on(async {
            let mut response = match client(2)?
                .get(format!("http://{address}{route}"))
                .send()
                .await
            {
                Ok(response)
                    if response.status().as_u16() == 200
                        && response.remote_addr() == Some(address.into()) =>
                {
                    response
                }
                Ok(_) => return Ok(false),
                Err(e) if e.is_connect() || e.is_timeout() => return Ok(false),
                Err(error) => return Err(error.without_url()).context("Local health probe"),
            };
            let mut bytes = Vec::with_capacity(2);
            while let Some(chunk) = response.chunk().await? {
                if bytes.len() + chunk.len() > 2 {
                    return Ok(false);
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(bytes == b"OK")
        })
}

/// Confirm that the same privately allocated local endpoint accepted a real connection.
pub(super) fn wait_for_reference() -> AnyhowResult<()> {
    let port = local_port()?;
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let start = Instant::now();
    loop {
        ensure!(
            start.elapsed() < Duration::from_secs(5),
            "Native reference startup deadline"
        );
        match TcpStream::connect_timeout(&address.into(), Duration::from_millis(100)) {
            Ok(connection) => {
                ensure!(
                    connection.peer_addr()? == address.into()
                        && connection.local_addr()?.ip().is_loopback(),
                    "Unexpected reference address"
                );
                println!("{port}");
                return Ok(());
            }
            Err(e) if e.kind() == StdErrorKind::ConnectionRefused => {
                thread::sleep(Duration::from_millis(10))
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    method: String,
    path: String,
    body: Option<Value>,
}

fn valid_id(raw: &str) -> bool {
    Uuid::parse_str(raw).is_ok_and(|id| !id.is_nil() && id.to_string() == raw)
}

/// The SDK peer can propose only a single fixture change with its original basis.
fn proposal(method: &str, path: &str) -> bool {
    let Some((resource, query)) = path.split_once("?request_id=") else {
        return false;
    };
    let Some((request, head)) = query.split_once("&expected=") else {
        return false;
    };
    if !valid_id(request) {
        return false;
    }
    match (method, resource) {
        ("POST", "/api/channel") => head == "new",
        ("POST", "/api/device" | "/api/point") | ("PUT", "/api/channel/change-status") => {
            let Some((id, revision)) = head.split_once('@') else {
                return false;
            };
            id.parse::<i32>()
                .is_ok_and(|n| n > 0 && n.to_string() == id)
                && revision
                    .parse::<i64>()
                    .is_ok_and(|n| n > 0 && n.to_string() == revision)
        }
        _ => false,
    }
}

/// Dynamic parts are identifiers returned by this same local service.
fn permitted(method: &str, path: &str) -> bool {
    let numeric = |word: &str| {
        !word.is_empty() && word.len() <= 20 && word.bytes().all(|b| b.is_ascii_digit())
    };
    match (method, path) {
        (
            "GET",
            READY
            | "/index.html"
            | "/api/plugin/list"
            | "/api/driver/list"
            | "/api/channel/list"
            | "/api/point/list"
            | "/api/northward-app/list",
        )
        | (
            "POST",
            LOGIN
            | "/api/plugin/probe"
            | "/api/plugin/install"
            | "/api/driver/probe"
            | "/api/driver/install"
            | "/api/commissioning/changes"
            | "/api/northward-app"
            | "/api/northward-sub"
            | "/api/control/authorities"
            | "/api/control/operations",
        )
        | ("PUT", "/api/auth/password") => true,
        ("POST" | "PUT", proposal_path) if proposal(method, proposal_path) => true,
        ("GET", page) if page.starts_with("/api/point/page?device_id=") => page
            .strip_prefix("/api/point/page?device_id=")
            .and_then(|value| {
                value
                    .strip_suffix("&key=sdk-reference-register")
                    .or_else(|| value.strip_suffix("&key=sdk-linux-register"))
            })
            .is_some_and(numeric),
        _ => {
            let parts = path.split('/').collect::<Vec<_>>();
            match (method, parts.as_slice()) {
                (
                    "GET",
                    ["", "api", "channel", id, "sub-devices"]
                    | ["", "api", "driver", "referenced", id]
                    | ["", "api", "system", "resource-quotas", "apps", id, "delivery-queue"]
                    | ["", "api", "channel" | "point", "detail", id],
                )
                | ("PUT", ["", "api", "control", "routes", id])
                | ("POST", ["", "api", "control", "routes", id, "verify"]) => numeric(id),
                ("GET", ["", "api", "commissioning", "changes", id]) => valid_id(id),
                ("GET", ["", "api", "control", "operations", id])
                | ("POST", ["", "api", "control", "authorities", id, "verify"]) => {
                    Uuid::parse_str(id).is_ok()
                }
                _ => false,
            }
        }
    }
}

fn local(name: &str, limit: u64) -> AnyhowResult<Vec<u8>> {
    let path = Path::new(name);
    let mut input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = input.metadata()?;
    ensure!(
        meta.is_file() && (1..=limit).contains(&meta.len()),
        "Invalid private SDK input"
    );
    let mut data = Vec::with_capacity(meta.len() as usize);
    (&mut input).take(limit + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 == meta.len(), "Private SDK input changed");
    Ok(data)
}

/// Fixed filenames prevent a URI or request from selecting arbitrary local bytes.
fn upload(role: &str, target: Option<Value>) -> AnyhowResult<(String, Vec<u8>)> {
    let suffix = match target.as_ref().and_then(Value::as_str) {
        Some("host") => consts::DLL_SUFFIX,
        Some("linux") => ".so",
        _ => anyhow::bail!("Unregistered SDK module target"),
    };
    let name = format!("libfoundation_sdk_{role}_consumer{suffix}");
    let bytes = local(&name, 64 * 1024 * 1024)?;
    Ok(multipart(&name, &bytes))
}

fn multipart(name: &str, bytes: &[u8]) -> (String, Vec<u8>) {
    let boundary = Uuid::new_v4().simple().to_string();
    let mut payload=format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
    payload.extend_from_slice(bytes);
    payload.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), payload)
}

async fn exchange(input: Request) -> AnyhowResult<()> {
    ensure!(
        permitted(&input.method, &input.path),
        "Unregistered verification endpoint"
    );
    let verb = Method::from_str(&input.method)?;
    let port = local_port()?;
    let origin = format!("http://127.0.0.1:{port}");
    let ready = input.path == READY;
    let client = client(if ready { 2 } else { 12 })?;
    let mut request = client
        .request(verb, format!("{origin}{}", input.path))
        .header("X-Gateway-Contract", "boot")
        .header("Origin", &origin);
    let auth = input.path == LOGIN;
    if !auth && !ready && input.path != "/index.html" {
        let token = local(AUTH, 16384)?;
        request = request.bearer_auth(str::from_utf8(&token)?);
    }
    let role = match input.path.as_str() {
        "/api/driver/probe" | "/api/driver/install" => Some("southward"),
        "/api/plugin/probe" | "/api/plugin/install" => Some("northward"),
        _ => None,
    };
    if let Some(role) = role {
        let (kind, bytes) = upload(role, input.body)?;
        request = request.header(CONTENT_TYPE, kind).body(bytes);
    } else if let Some(data) = input.body {
        ensure!(input.method != "GET", "Unexpected query body");
        request = request.json(&data);
    }
    let mut response = match request.send().await {
        Ok(result) => result,
        // The forwarding port can close a readiness request before the host binds.
        // A failed business request must never be replayed by this transport.
        Err(error) if ready && (error.is_connect() || error.is_timeout() || error.is_request()) => {
            println!("0");
            return Ok(());
        }
        Err(error) => return Err(error.without_url()).context("Disposable HTTP transport failed"),
    };
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= MAX_RESPONSE,
            "Oversized SDK API response"
        );
        bytes.extend_from_slice(&chunk);
    }
    if auth {
        ensure!(status == 200, "Disposable login returned HTTP {status}");
        let login: Value = serde_json::from_slice(&bytes)?;
        let token = login["data"]["token"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 16384)
            .context("No disposable SDK session")?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(".session-pending")?;
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        fs::rename(".session-pending", AUTH)?;
        bytes = serde_json::to_vec(&json!({"data":true}))?;
    }
    let mut out = io::stdout().lock();
    writeln!(out, "{status}")?;
    out.write_all(&bytes)?;
    Ok(())
}

/// One request and one current-thread executor. No background HTTP tasks survive the command.
pub(super) fn http() -> AnyhowResult<()> {
    let mut bytes = Vec::new();
    io::stdin().take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 1024 * 1024, "Oversized SDK request");
    let request: Request = serde_json::from_slice(&bytes)?;
    Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?
        .block_on(exchange(request))
}

#[cfg(test)]
mod tests {
    use super::permitted;

    #[test]
    fn staging_requires_the_exact_method_path_request_and_captured_head() {
        let request = "00000000-0000-4000-8000-000000000009";
        let route = |resource: &str, head: &str| {
            format!("/api/{resource}?request_id={request}&expected={head}")
        };
        assert!(permitted("POST", &route("channel", "new")));
        assert!(permitted("POST", &route("point", "29@1")));
        assert!(permitted(
            "PUT",
            &route("channel/change-status", "29@9007199254740993")
        ));
        assert!(permitted(
            "GET",
            &format!("/api/commissioning/changes/{request}")
        ));
        assert!(permitted("POST", "/api/commissioning/changes"));
        for head in [
            "new",
            "0@1",
            "1@0",
            "01@2",
            "1@2&extra=user",
            "1@2,3@4",
            "1@9223372036854775808",
        ] {
            assert!(!permitted("POST", &route("point", head)));
        }
        assert!(!permitted("POST", "/api/point"));
        assert!(!permitted("DELETE", &route("channel", "new")));
        assert!(!permitted(
            "POST",
            &route("point", "2@3").replace(request, "00000000-0000-0000-0000-000000000000")
        ));
    }
}
