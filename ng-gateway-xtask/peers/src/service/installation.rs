//! Only the isolated native fixture may submit the two registered product images.
use super::{client, local, local_port, multipart, LOGIN, MAX_RESPONSE};
use crate::storage::installation::{Installation, Installed, Lock, Role};
use anyhow::{ensure, Context as _, Error as AnyhowError, Result as AnyhowResult};
use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use reqwest::{
    header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE},
    Body as RequestBody, Client, RequestBuilder, Response,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, OpenOptions},
    future::Future,
    io::{self, Error as IoError, ErrorKind as StdErrorKind, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    pin::Pin,
    str,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    runtime::Builder,
    sync::oneshot::{self, Receiver, Sender},
    task::JoinHandle,
    time::{sleep, timeout},
};
use uuid::Uuid;

const SESSION: &str = ".native-password";
const QUOTAS: &str = "/api/system/resource-quotas";
const INFO: &str = "/api/user/userinfo";
const MAX_BINARY: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
enum Action {
    Register,
    Remove,
    Interrupt,
    Reconcile,
    Retain,
    Reopen,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    device: u64,
    inode: u64,
    owner: String,
    action: Action,
    images: BTreeMap<Role, String>,
    managed_mib: Option<u16>,
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

async fn response(mut answer: Response) -> AnyhowResult<(u16, Vec<u8>)> {
    let status = answer.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = answer.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= MAX_RESPONSE,
            "Oversized native API response"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, bytes))
}

async fn json_response(answer: Response) -> AnyhowResult<(u16, Value)> {
    let (status, bytes) = response(answer).await?;
    let data = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, data))
}

async fn api(request: RequestBuilder) -> AnyhowResult<Value> {
    let answer = request.send().await.map_err(|e| e.without_url())?;
    let (status, mut envelope) = json_response(answer).await?;
    ensure!(
        status == 200 && envelope["code"] == 0,
        "Native API status {status}, code {}",
        envelope["code"]
    );
    Ok(envelope["data"].take())
}

struct Host {
    web: Client,
    origin: String,
    token: String,
}

impl Host {
    async fn login(&mut self, secret: &str) -> AnyhowResult<()> {
        let reply = api(self
            .web
            .post(format!("{}{LOGIN}", self.origin))
            .header("Origin", &self.origin)
            .header("X-Gateway-Contract", "boot")
            .json(
                &json!({"username":"system_admin","password":secret,"request_id":Uuid::new_v4()}),
            ))
        .await?;
        self.token = reply["token"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() < 16384)
            .context("No native session")?
            .to_owned();
        Ok(())
    }

    async fn connect(first: bool) -> AnyhowResult<Self> {
        let origin = format!("http://127.0.0.1:{}", local_port()?);
        let web = client(20)?;
        let start = Instant::now();
        loop {
            ensure!(
                start.elapsed() < Duration::from_secs(40),
                "Disposable user endpoint was not ready"
            );
            match web
                .get(format!("{origin}{INFO}"))
                .header("X-Gateway-Contract", "boot")
                .header("Origin", &origin)
                .send()
                .await
            {
                Ok(reply) if reply.status().as_u16() == 401 => break,
                Ok(reply) if reply.status().as_u16() == 503 => {}
                Err(e) if e.is_connect() => {}
                _ => anyhow::bail!("Unexpected unauthenticated user response"),
            }
            sleep(Duration::from_millis(30)).await;
        }
        let mut host = Self {
            web,
            origin,
            token: String::new(),
        };
        if first {
            let file: Value = serde_json::from_slice(&local(
                "data/ng-gateway.db.identity/bootstrap-admin.json",
                16384,
            )?)?;
            let previous = file["password"]
                .as_str()
                .context("Missing disposable seed")?;
            host.login(previous).await?;
            let secret = format!("Disposable Gateway test {}", Uuid::new_v4());
            api(host
                .auth(host.web.put(format!("{}/api/auth/password", host.origin)))
                .json(&json!({"old_password":previous,"new_password":secret})))
            .await?;
            let mut owned = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(SESSION)?;
            owned.write_all(secret.as_bytes())?;
            owned.sync_all()?;
        }
        host.login(str::from_utf8(&local(SESSION, 256)?)?).await?;
        Ok(host)
    }

    fn auth(&self, request: RequestBuilder) -> RequestBuilder {
        request
            .header("X-Gateway-Contract", "boot")
            .header("Origin", &self.origin)
            .bearer_auth(&self.token)
    }

    fn get(&self, path: &str) -> RequestBuilder {
        self.auth(self.web.get(format!("{}{path}", self.origin)))
    }

    async fn remove(&self, role: Role, item: &Installed) -> AnyhowResult<()> {
        ensure!(
            api(self.auth(self.web.delete(format!(
                "{}/api/{}/{}",
                self.origin,
                role.name(),
                item.id
            ))))
            .await?
                == true,
            "Uninstall not confirmed"
        );
        ensure!(
            !Path::new(&item.path).try_exists()?,
            "Published file outlived removal"
        );
        Ok(())
    }

    fn upload(&self, role: Role, checksum: &str) -> AnyhowResult<(RequestBuilder, Bytes)> {
        let name = role.binary();
        let image = local(&name, MAX_BINARY)?;
        ensure!(sha(&image) == checksum, "Foreign upload bytes");
        let (content, wire) = multipart(&name, &image);
        let builder = self
            .auth(
                self.web
                    .post(format!("{}/api/{}/install", self.origin, role.name())),
            )
            .header(CONTENT_TYPE, content)
            .header(CONTENT_LENGTH, wire.len())
            .header(CONNECTION, "close");
        Ok((builder, Bytes::from(wire)))
    }
}

/// Pause the HTTP body itself. Reqwest and its registered HTTP stack still own transport,
/// framing and response decoding. Each task holds exactly one reviewed image.
struct Paused {
    first: Option<Bytes>,
    remainder: Option<Bytes>,
    gate: Receiver<()>,
}

impl Body for Paused {
    type Data = Bytes;
    type Error = IoError;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, IoError>>> {
        if let Some(first) = self.first.take() {
            return Poll::Ready(Some(Ok(Frame::data(first))));
        }
        if self.remainder.is_none() {
            return Poll::Ready(None);
        }
        match Pin::new(&mut self.gate).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => {
                Poll::Ready(self.remainder.take().map(|body| Ok(Frame::data(body))))
            }
            Poll::Ready(Err(_)) => {
                Poll::Ready(Some(Err(IoError::other("Cancelled multipart upload"))))
            }
        }
    }
    fn size_hint(&self) -> SizeHint {
        let size = self.first.as_ref().map_or(0, Bytes::len)
            + self.remainder.as_ref().map_or(0, Bytes::len);
        SizeHint::with_exact(size as u64)
    }
    fn is_end_stream(&self) -> bool {
        self.remainder.is_none()
    }
}

struct Pending {
    gate: Option<Sender<()>>,
    task: JoinHandle<AnyhowResult<(u16, Value)>>,
}

impl Pending {
    fn begin(host: &Host, role: Role, checksum: &str) -> AnyhowResult<Self> {
        let (request, mut data) = host.upload(role, checksum)?;
        let (release, gate) = oneshot::channel();
        let first = data.split_to(data.len() / 2);
        let body = RequestBody::wrap(Paused {
            first: Some(first),
            remainder: Some(data),
            gate,
        });
        let task = tokio::spawn(async move {
            let answer = request
                .body(body)
                .send()
                .await
                .map_err(|e| e.without_url())?;
            json_response(answer).await
        });
        Ok(Self {
            gate: Some(release),
            task,
        })
    }

    fn release(&mut self) -> AnyhowResult<()> {
        self.gate
            .take()
            .context("Multipart already released")?
            .send(())
            .map_err(|_| anyhow::anyhow!("Upload exited before release"))
    }

    async fn disconnect(&mut self) -> AnyhowResult<()> {
        ensure!(
            !self.task.is_finished(),
            "Publication replied before client disconnect"
        );
        self.task.abort();
        let stopped = (&mut self.task).await;
        ensure!(
            stopped.is_err_and(|err| err.is_cancelled()),
            "Client survived disconnect"
        );
        Ok(())
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn published(role: Role) -> AnyhowResult<Vec<PathBuf>> {
    let folder = role.folder();
    let mut files = Vec::new();
    if folder.try_exists()? {
        ensure!(
            folder.canonicalize()? == env::current_dir()?.join(&folder),
            "Redirected native folder"
        );
        for item in folder.read_dir()? {
            let path = item?.path();
            if path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| Uuid::parse_str(s).is_ok())
            {
                ensure!(path.symlink_metadata()?.is_file(), "Foreign artifact");
                files.push(path);
            }
        }
    }
    Ok(files)
}

fn submission(role: Role, expected: &str) -> AnyhowResult<Option<Value>> {
    let folder = role.folder();
    let journal = folder.join(".ng-gateway-install");
    if !journal.try_exists()? {
        return Ok(None);
    }
    ensure!(
        journal.canonicalize()? == env::current_dir()?.join(&journal),
        "Redirected registration journal"
    );
    let mut selected = None;
    for item in journal.read_dir()? {
        let path = item?.path();
        if path.extension().is_none_or(|s| s != "json") {
            continue;
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == StdErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        ensure!(
            path.symlink_metadata()?.is_file() && bytes.len() <= 65536,
            "Invalid registration intent"
        );
        let intent: Value = serde_json::from_slice(&bytes)?;
        if intent["phase"] == "submitting" {
            let target = folder.join(
                intent["target"]
                    .as_str()
                    .context("Unidentified installation target")?,
            );
            ensure!(
                published(role)? == [target.clone()]
                    && target.parent() == Some(&folder)
                    && intent["digest"] == expected
                    && sha(&fs::read(&target)?) == expected
                    && selected.replace(intent).is_none(),
                "Unbound or repeated submission"
            );
        }
    }
    Ok(selected)
}

async fn wait<T>(
    seconds: u64,
    label: &str,
    mut observe: impl FnMut() -> AnyhowResult<Option<T>>,
) -> AnyhowResult<T> {
    let start = Instant::now();
    loop {
        if let Some(out) = observe()? {
            return Ok(out);
        }
        ensure!(
            start.elapsed() < Duration::from_secs(seconds),
            "Timeout: {label}"
        );
        sleep(Duration::from_millis(30)).await;
    }
}

async fn authorization(host: &Host, db: &Installation, request: &Request) -> AnyhowResult<Value> {
    let ready = api(host.get(QUOTAS)).await?;
    ensure!(
        ready["nativeLibraries"].is_object(),
        "No authenticated resource view"
    );
    let fault = db.corrupt()?;
    let prior = fault.prior;
    let revision = fault.changed;
    let observed = async {
        db.malformed(&fault)?;
        let (status, identity) = json_response(host.get(INFO).send().await?).await?;
        ensure!(
            status == 200 && identity["code"] == 0,
            "Authentication broke during policy fault"
        );
        let (status, response) = json_response(host.get(QUOTAS).send().await?).await?;
        ensure!(
            status == 503
                && response
                    == json!({"error":"Service Unavailable","message":"ServiceUnavailable"}),
            "Malformed policy did not produce the contracted refusal"
        );
        Ok::<_, AnyhowError>(status)
    }
    .await;
    let (failure, restored) = match (observed, fault.restore()) {
        (Ok(f), Ok(revision)) => (f, revision),
        (Err(a), Err(b)) => return Err(a).context(format!("Policy restoration failed: {b}")),
        (Err(e), _) | (_, Err(e)) => return Err(e),
    };
    ensure!(
        api(host.get(QUOTAS)).await?["nativeLibraries"].is_object(),
        "Policy recovery not visible"
    );
    Ok(
        json!({"case":"installed-authorization-storage-recovers","policy_revision":revision,
        "original_policy_revision":prior,"restored_policy_revision":restored,"same_catalogue":true,
        "before_http":200,"identity_during_fault_http":200,"failure_http":failure,
        "sqlite_error":"invalid_policy_text","restored_http":200,
        "database_device":request.device,"database_inode":request.inode}),
    )
}

async fn locked(
    host: &Host,
    db: &Installation,
    role: Role,
    digest: &str,
) -> AnyhowResult<(Pending, Lock, Value)> {
    let mut client = Pending::begin(host, role, digest)?;
    wait(10, "first multipart bytes", || {
        ensure!(!client.task.is_finished(), "Upload exited before the lock");
        Ok((Installation::spool(role)? > 0).then_some(()))
    })
    .await?;
    let lock = db.hold(role)?;
    client.release()?;
    let intent = wait(10, "durable native submission", || {
        ensure!(
            !client.task.is_finished(),
            "Unexpected early installation response"
        );
        submission(role, digest)
    })
    .await?;
    lock.uncommitted()?;
    Ok((client, lock, intent))
}

async fn register(host: &Host, db: &Installation, input: &Request) -> AnyhowResult<Value> {
    let authorization = authorization(host, db, input).await?;
    let mut registrations = BTreeMap::new();
    for (index, role) in Role::ALL.into_iter().enumerate() {
        let digest = &input.images[&role];
        let (mut client, lock, intent) = locked(host, db, role, digest).await?;
        client.disconnect().await?;
        lock.uncommitted()?;
        lock.release()?;
        let item = wait(15, "disconnected installation commit", || {
            db.rows(role, digest)
        })
        .await?;
        let file = role
            .folder()
            .join(intent["target"].as_str().context("No published path")?);
        ensure!(
            file.canonicalize()? == Path::new(&item.path).canonicalize()?,
            "Changed committed registration"
        );
        let start = Instant::now();
        loop {
            let quota = api(host.get(QUOTAS)).await?;
            if number(&quota["nativeLibraries"]["runtimes"]["used"])? == index as u64 + 1 {
                break;
            }
            ensure!(
                start.elapsed() < Duration::from_secs(15),
                "Disconnected activation deadline"
            );
            sleep(Duration::from_millis(30)).await;
        }
        let (request, bytes) = host.upload(role, digest)?;
        let (duplicate, _) = response(request.body(bytes).send().await?).await?;
        ensure!(
            duplicate == 409
                && published(role)? == [file]
                && db.rows(role, digest)?.as_ref() == Some(&item),
            "Wrong duplicate registration"
        );
        let markers = role.folder().join(".ng-gateway-install");
        if markers.is_dir() {
            for entry in markers.read_dir()? {
                ensure!(
                    entry?.path().extension().is_none_or(|s| s != "json"),
                    "Unretired committed intent"
                );
            }
        }
        registrations.insert(role,json!({"row":item,"duplicate_http":duplicate,"disconnected":true,"committed_slots":index+1,"intent":intent}));
    }
    Ok(json!({"authorization_storage":authorization,"registrations":registrations}))
}

async fn remove(host: &Host, db: &Installation, input: &Request) -> AnyhowResult<Value> {
    let mut removed = BTreeMap::new();
    for role in Role::ALL {
        let checksum = &input.images[&role];
        let item = db
            .rows(role, checksum)?
            .context("Missing reopened artifact")?;
        host.remove(role, &item).await?;
        ensure!(
            db.rows(role, checksum)?.is_none() && published(role)?.is_empty(),
            "Registration survived removal"
        );
        removed.insert(role, item);
    }
    Ok(serde_json::to_value(removed)?)
}

async fn interrupt(host: &Host, db: &Installation, digest: &str) -> AnyhowResult<Value> {
    let (mut client, lock, intent) = locked(host, db, Role::Driver, digest).await?;
    let marker = Path::new("precommit.json");
    let mut temp = File::create_new("pending-command")?;
    temp.write_all(&serde_json::to_vec(&intent)?)?;
    temp.sync_all()?;
    fs::rename("pending-command", marker)?;
    // Keep the real write reservation until the host owner has observed and waited for SIGKILL.
    wait(30, "installation interruption", || {
        Ok(Path::new("release-db").is_file().then_some(()))
    })
    .await?;
    lock.uncommitted()?;
    lock.release()?;
    let result = timeout(Duration::from_secs(5), &mut client.task).await??;
    ensure!(result.is_err(), "A crashed host acknowledged installation");
    ensure!(
        db.rows(Role::Driver, digest)?.is_none(),
        "Interrupted registration was committed"
    );
    Ok(intent)
}

fn number(v: &Value) -> AnyhowResult<u64> {
    v.as_u64()
        .or_else(|| v.as_str()?.parse().ok())
        .context("Missing runtime counter")
}

async fn sample(host: &Host, mib: u16) -> AnyhowResult<Value> {
    let (status, raw) = response(
        host.web
            .get(format!("{}/metrics", host.origin))
            .send()
            .await?,
    )
    .await?;
    ensure!(
        status == 200 && str::from_utf8(&raw)?.contains("process_memory_rss_bytes"),
        "Missing live process measurements"
    );
    let quota = api(host.get(QUOTAS)).await?;
    let lifecycle = api(host.get("/api/system/lifecycle")).await?;
    ensure!(
        lifecycle["management_ready"] == true
            && lifecycle["persistence_ready"] == true
            && number(&lifecycle["managed_bytes_limit"])? == u64::from(mib) * 1024 * 1024,
        "Incorrect lifecycle profile"
    );
    for kind in ["managed", "runtime"] {
        let used = number(&lifecycle[format!("{kind}_bytes_used")])?;
        let capacity = number(&lifecycle[format!("{kind}_bytes_limit")])?;
        ensure!(
            (1..=capacity).contains(&used),
            "Missing or excessive {kind} usage"
        );
    }
    Ok(
        json!({"lifecycle":lifecycle,"native":quota["nativeLibraries"],"http":quota["httpIngress"],"rss":quota["processRss"]}),
    )
}

async fn retain(
    host: &Host,
    db: &Installation,
    input: &Request,
    managed: u16,
) -> AnyhowResult<Value> {
    let (old, next) = if managed == 64 {
        (Role::Driver, Role::Plugin)
    } else {
        (Role::Plugin, Role::Driver)
    };
    let old_sha = &input.images[&old];
    let new_sha = &input.images[&next];
    let started = Instant::now();
    let initial = loop {
        let s = sample(host, managed).await?;
        if !s["rss"].is_null() {
            break s;
        }
        ensure!(
            started.elapsed() < Duration::from_secs(12),
            "No RSS observation"
        );
        sleep(Duration::from_millis(30)).await;
    };
    ensure!(
        number(&initial["rss"]["bytes"])? > 0
            && number(&initial["native"]["runtimes"]["used"])? == 0,
        "Unexpected initial occupancy"
    );
    let (install, bytes) = host.upload(old, old_sha)?;
    ensure!(
        api(install.body(bytes)).await? == true,
        "Initial native module not installed"
    );
    let previous = db
        .rows(old, old_sha)?
        .context("First installation absent from catalogue")?;
    host.remove(old, &previous).await?;
    ensure!(db.rows(old, old_sha)?.is_none(), "Unremoved native image");
    let retained = sample(host, managed).await?;
    let mut pending = Pending::begin(host, old, old_sha)?;
    let mut second = Pending::begin(host, next, new_sha)?;
    let simultaneous = wait(10, "overlapping real multipart requests", || {
        ensure!(
            !pending.task.is_finished() && !second.task.is_finished(),
            "Early multipart return"
        );
        let mut sizes = BTreeMap::new();
        for role in Role::ALL {
            sizes.insert(role, Installation::spool(role)?);
        }
        Ok(sizes.values().all(|&v| v > 0).then_some(sizes))
    })
    .await?;
    let overlap = sample(host, managed).await?;
    ensure!(
        db.rows(next, new_sha)?.is_none(),
        "Half an upload changed installation state"
    );
    second.release()?;
    let (status, body) = timeout(Duration::from_secs(20), &mut second.task).await???;
    pending.disconnect().await?;
    ensure!(
        status == 503
            && body["error"] == "Service Unavailable"
            && body["message"]
                .as_str()
                .is_some_and(|m| m.contains("plugin runtime slots are bound; restart")),
        "Expected a specific runtime slot refusal, got {status}"
    );
    wait(10, "multipart spool release", || {
        Ok((Installation::spool(old)? == 0 && Installation::spool(next)? == 0).then_some(()))
    })
    .await?;
    ensure!(
        db.rows(old, old_sha)?.is_none(),
        "Cancelled image committed"
    );
    let registered = db
        .rows(next, new_sha)?
        .context("Refused generation did not retain committed image")?;
    let blocked = sample(host, managed).await?;
    Ok(
        json!({"managed_mib":managed,"old_role":old,"next_role":next,
        "old_image":old_sha,"next_image":new_sha,"registered":registered,
        "initial":initial,"retained":retained,"overlap":overlap,"pending_upload_bytes":simultaneous,
        "capacity_refusal":{"status":status,"body":body},"blocked":blocked}),
    )
}

async fn exercise(request: Request) -> AnyhowResult<Value> {
    let db = Installation::open(request.device, request.inode, &request.owner)?;
    ensure!(
        request.images.len() == Role::ALL.len(),
        "Unexpected product selection"
    );
    for role in Role::ALL {
        let name = role.binary();
        let bytes = local(&name, MAX_BINARY)?;
        ensure!(
            request.images.get(&role) == Some(&sha(&bytes)),
            "Different native image"
        );
    }
    if request.action == Action::Interrupt {
        wait(55, "disposable host readiness", || {
            ensure!(
                !Path::new("release-db").try_exists()?,
                "Host retired before the upload"
            );
            Ok(Path::new("begin-upload").is_file().then_some(()))
        })
        .await?;
    }
    let host = Host::connect(matches!(request.action, Action::Register | Action::Retain)).await?;
    let result = match (request.action, request.managed_mib) {
        (Action::Register, None) => register(&host, &db, &request).await?,
        (Action::Remove, None) => remove(&host, &db, &request).await?,
        (Action::Interrupt, None) => interrupt(&host, &db, &request.images[&Role::Driver]).await?,
        (Action::Reconcile, None) => {
            let sha = &request.images[&Role::Driver];
            let original: Value = serde_json::from_slice(&local("precommit.json", 65536)?)?;
            let observed =
                submission(Role::Driver, sha)?.context("Lost unresolved installation")?;
            let loaded = api(host.get(QUOTAS)).await?;
            ensure!(
                original == observed
                    && db.rows(Role::Driver, sha)?.is_none()
                    && number(&loaded["nativeLibraries"]["runtimes"]["used"])? == 0,
                "Unresolved native submission was reissued or lost"
            );
            json!({"intent":observed,"runtimes":loaded["nativeLibraries"]["runtimes"],"present_in_catalogue":false})
        }
        (Action::Retain, Some(managed @ (64 | 512))) => {
            retain(&host, &db, &request, managed).await?
        }
        (Action::Reopen, Some(managed @ (64 | 512))) => {
            let next = if managed == 64 {
                Role::Plugin
            } else {
                Role::Driver
            };
            let registered = db
                .rows(next, &request.images[&next])?
                .context("Lost retained installation")?;
            let reopened = sample(&host, managed).await?;
            json!({"registered":registered,"reopened":reopened})
        }
        _ => anyhow::bail!("Unexpected lifecycle profile or operation"),
    };
    Installation::open(request.device, request.inode, &request.owner)?;
    Ok(result)
}

pub(crate) fn run() -> AnyhowResult<()> {
    let mut input = Vec::new();
    io::stdin().take(4097).read_to_end(&mut input)?;
    ensure!(input.len() <= 4096, "Oversized native installation request");
    let request: Request = serde_json::from_slice(&input)?;
    let result = Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?
        .block_on(exercise(request))?;
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}
