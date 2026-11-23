//! Real binary, HTTP, WebSocket, protected identity files and persistent SQLite.
//! This runs with the ordinary workspace test gate; no mock gateway or field device is used.
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Value};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    error::Error,
    fs::File,
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{self, client::IntoClientRequest, http::HeaderValue, Message},
    MaybeTlsStream, WebSocketStream,
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct GatewayProcess {
    completed: bool,
    directory: TempDir,
    config: PathBuf,
    child: Option<Child>,
    origin: String,
    client: Client,
}
impl GatewayProcess {
    async fn start(
        lifetime_seconds: u64,
        json_body_timeout_ms: u64,
        policy_entries: usize,
    ) -> TestResult<Self> {
        let directory = TempDir::new()?;
        #[cfg(unix)]
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let config = directory.path().join("gateway.toml");
        std::fs::write(
            &config,
            format!(
                r#"
[general]
runtime_dir = {:?}
[web]
host = "127.0.0.1"
port = {port}
workers = 2
json_body_timeout_ms = {json_body_timeout_ms}
[web.ui]
enabled = false
[web.jwt]
ttl_seconds = {lifetime_seconds}
[web.authentication]
request_timeout_ms = 15000
login_account_burst = 64
login_burst = 128
ws_ack_timeout_ms = 700
max_ws_connections_per_session = 2
max_policy_entries = {policy_entries}
allowed_ws_origins = ["http://console.example"]
"#,
                directory.path().to_string_lossy()
            ),
        )?;
        drop(listener);
        let mut gateway = Self {
            completed: false,
            directory,
            config,
            child: None,
            origin: format!("http://127.0.0.1:{port}"),
            client: Client::builder().timeout(Duration::from_secs(20)).build()?,
        };
        gateway.spawn().await?;
        Ok(gateway)
    }
    async fn spawn(&mut self) -> TestResult {
        let log = File::create(self.directory.path().join("gateway.log"))?;
        let mut command = Command::new(env!("CARGO_BIN_EXE_ng-gateway-bin"));
        command
            .arg("--config")
            .arg(&self.config)
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log));
        // Test fixtures never inherit deployment paths, listener addresses or credentials.
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("NG_") {
                command.env_remove(name);
            }
        }
        if let Some(validator) = std::env::var_os("NG__GENERAL__ENGINEERING__VALIDATOR_PATH") {
            if !std::path::Path::new(&validator).is_absolute() {
                return Err("engineering qualification requires an absolute validator path".into());
            }
            command.env("NG__GENERAL__ENGINEERING__VALIDATOR_PATH", validator);
        }
        // Per-fixture read-only tools never change the user's process environment.
        let tools = self.directory.path().join("native-tools");
        if tools.is_dir() {
            let original = std::env::var_os("PATH").unwrap_or_default();
            let paths = std::iter::once(tools).chain(std::env::split_paths(&original));
            command.env("PATH", std::env::join_paths(paths)?);
        }
        self.child = Some(command.spawn()?);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        for _ in 0..400 {
            if self
                .child
                .as_mut()
                .ok_or("missing child")?
                .try_wait()?
                .is_some()
            {
                return Err(format!(
                    "gateway failed to start; inspect {}",
                    self.directory.path().join("gateway.log").display()
                )
                .into());
            }
            if let Ok(response) = tokio::time::timeout_at(
                deadline,
                self.client.get(format!("{}/health", self.origin)).send(),
            )
            .await?
            {
                if response.status() == StatusCode::OK
                    && tokio::time::timeout_at(deadline, response.text()).await?? == "OK"
                {
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Err("gateway startup deadline exceeded".into())
    }
    async fn stop(&mut self) -> TestResult {
        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };
        #[cfg(unix)]
        {
            if !Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status()?
                .success()
            {
                return Err("failed to signal isolated gateway".into());
            }
        }
        #[cfg(not(unix))]
        child.kill()?;
        for _ in 0..400 {
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    return Err(format!("gateway shutdown failed: {status}").into());
                }
                self.child = None;
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Err("gateway did not confirm owned shutdown".into())
    }
    async fn request(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> TestResult<(StatusCode, Value)> {
        let mut request = self
            .client
            .request(method, format!("{}/api{path}", self.origin))
            .header("X-Gateway-Contract", "boot")
            .header("Origin", &self.origin);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        Ok((
            status,
            if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes)?
            },
        ))
    }
    async fn ok(
        &self,
        method: Method,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> TestResult<Value> {
        let (status, value) = self.request(method, path, Some(token), body).await?;
        assert_eq!(status, StatusCode::OK, "request {path} failed");
        Ok(value["data"].clone())
    }
    async fn login(&self, username: &str, password: &str, id: Uuid) -> TestResult<Value> {
        let (status, value) = self
            .request(
                Method::POST,
                "/auth/login",
                None,
                Some(json!({"username":username,"password":password,"requestId":id})),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "login did not succeed");
        Ok(value["data"].clone())
    }
    async fn ticket(&self, token: &str, endpoint: &str) -> TestResult<Value> {
        self.ok(
            Method::POST,
            "/auth/ws-ticket",
            token,
            Some(json!({"endpoint":endpoint})),
        )
        .await
    }
    async fn connect(
        &self,
        ticket: &Value,
        endpoint: &str,
        origin: &str,
    ) -> Result<Socket, tungstenite::Error> {
        let mut request = format!("{}/api/ws/{endpoint}", self.origin.replace("http:", "ws:"))
            .into_client_request()?;
        request.headers_mut().insert(
            "Origin",
            HeaderValue::from_str(origin).map_err(|_| tungstenite::Error::AttackAttempt)?,
        );
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            HeaderValue::from_str(&format!(
                "{},{}",
                ticket["protocol"].as_str().unwrap_or_default(),
                ticket["ticketProtocol"].as_str().unwrap_or_default()
            ))
            .map_err(|_| tungstenite::Error::AttackAttempt)?,
        );
        let (socket, response) = connect_async(request).await?;
        assert_eq!(
            response
                .headers()
                .get("Sec-WebSocket-Protocol")
                .and_then(|value| value.to_str().ok()),
            Some("ng-gateway-boot")
        );
        Ok(socket)
    }
    async fn bootstrap(&self) -> TestResult<String> {
        let path = self
            .directory
            .path()
            .join("data/ng-gateway.db.identity/bootstrap-admin.json");
        let credential: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        let password = field(&credential, "password")?;
        let login = self.login("system_admin", password, Uuid::new_v4()).await?;
        assert_eq!(login["mustChangePassword"], true);
        let token = field(&login, "token")?;
        assert_eq!(
            self.request(Method::GET, "/channel/list", Some(token), None)
                .await?
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            self.request(
                Method::POST,
                "/auth/ws-ticket",
                Some(token),
                Some(json!({"endpoint":"metrics"}))
            )
            .await?
            .0,
            StatusCode::FORBIDDEN
        );
        self.ok(Method::PUT,"/auth/password",token,Some(json!({"oldPassword":password,"newPassword":"Independent acceptance credential 123"}))).await?;
        assert!(
            !path.exists(),
            "the obsolete one-time credential file must be removed"
        );
        assert_eq!(
            self.request(Method::GET, "/user/userinfo", Some(token), None)
                .await?
                .0,
            StatusCode::UNAUTHORIZED
        );
        let login = self
            .login(
                "system_admin",
                "Independent acceptance credential 123",
                Uuid::new_v4(),
            )
            .await?;
        assert_eq!(login["mustChangePassword"], false);
        Ok(field(&login, "token")?.into())
    }
}
impl Drop for GatewayProcess {
    fn drop(&mut self) {
        if !self.completed {
            self.directory.disable_cleanup(true);
            eprintln!(
                "Retained failed acceptance fixture: {}",
                self.directory.path().display()
            );
        }
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
/// Parameter routes keep current admin authorization before native lookup or validation.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_network_parameter_routes_require_current_admin_before_validation() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    gateway
        .ok(
            Method::POST,
            "/user",
            &admin,
            Some(json!({
                "username": "network_viewer",
                "password": "Initial network observer credential 123",
                "nickname": "Network observer"
            })),
        )
        .await?;
    let initial = gateway
        .login(
            "network_viewer",
            "Initial network observer credential 123",
            Uuid::new_v4(),
        )
        .await?;
    gateway
        .ok(
            Method::PUT,
            "/auth/password",
            field(&initial, "token")?,
            Some(json!({
                "oldPassword": "Initial network observer credential 123",
                "newPassword": "Current network observer credential 456"
            })),
        )
        .await?;
    let observer = gateway
        .login(
            "network_viewer",
            "Current network observer credential 456",
            Uuid::new_v4(),
        )
        .await?;
    for (method, body, expected) in [
        (Method::GET, None, StatusCode::NOT_FOUND),
        (
            Method::PUT,
            Some(json!({
                "ipConfig": {
                    "method": "static", "ipAddress": "192.0.2.20", "prefixLength": 0
                }
            })),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let path = "/network/interfaces/ng-uc20-missing";
        assert_eq!(
            gateway
                .request(method.clone(), path, None, body.clone())
                .await?
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            gateway
                .request(
                    method.clone(),
                    path,
                    Some(field(&observer, "token")?),
                    body.clone()
                )
                .await?
                .0,
            StatusCode::FORBIDDEN
        );
        let status = if expected == StatusCode::BAD_REQUEST {
            let mut request = gateway
                .client
                .request(method, format!("{}/api{path}", gateway.origin))
                .header("X-Gateway-Contract", "boot")
                .header("Origin", &gateway.origin)
                .bearer_auth(&admin);
            if let Some(body) = body {
                request = request.json(&body);
            }
            let response = request.send().await?;
            let status = response.status();
            // Public validation diagnostics preserve the outer field and safe error code.
            assert_eq!(
                response.text().await?,
                "Request validation failed: ip_config:invalid_nested_object"
            );
            status
        } else {
            gateway.request(method, path, Some(&admin), body).await?.0
        };
        assert_eq!(status, expected);
    }
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

fn field<'a>(value: &'a Value, name: &str) -> TestResult<&'a str> {
    value[name]
        .as_str()
        .ok_or_else(|| format!("missing {name}").into())
}
fn http_rejected(result: Result<Socket, tungstenite::Error>, expected: u16) {
    assert!(
        matches!(result,Err(tungstenite::Error::Http(response)) if response.status().as_u16()==expected),
        "unexpected upgrade result"
    );
}
async fn send(socket: &mut Socket, value: Value) -> TestResult {
    socket.send(Message::Text(value.to_string().into())).await?;
    Ok(())
}
async fn batch(socket: &mut Socket) -> TestResult<Value> {
    tokio::time::timeout(Duration::from_secs(4), async {
        while let Some(message) = socket.next().await {
            if let Message::Text(text) = message? {
                let value: Value = serde_json::from_str(&text)?;
                if value["type"] == "batch" {
                    return Ok(value);
                }
            }
        }
        Err("stream closed before snapshot".into())
    })
    .await?
}
async fn closed(socket: &mut Socket) -> TestResult {
    tokio::time::timeout(Duration::from_secs(4), async {
        while let Some(message) = socket.next().await {
            match message {
                Ok(Message::Close(_))
                | Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                    return Ok(())
                }
                Err(error) => return Err(error.into()),
                _ => {}
            }
        }
        Ok(())
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_gateway_sessions_tickets_flow_control_revocation_and_restart() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    assert_eq!(
        gateway
            .request(Method::GET, "/user/userinfo", None, None)
            .await?
            .0,
        StatusCode::UNAUTHORIZED
    );
    http_rejected(
        gateway
            .connect(&json!({}), "monitor", &gateway.origin)
            .await,
        401,
    );
    let admin = gateway.bootstrap().await?;
    let identity = Uuid::new_v4();
    let one = gateway
        .login(
            "system_admin",
            "Independent acceptance credential 123",
            identity,
        )
        .await?;
    let repeated = gateway
        .login(
            "system_admin",
            "Independent acceptance credential 123",
            identity,
        )
        .await?;
    assert_eq!(one["jti"], repeated["jti"]);
    assert_eq!(
        gateway
            .request(
                Method::PUT,
                "/user/change-status",
                Some(&admin),
                Some(json!({"id":1,"status":1}))
            )
            .await?
            .0,
        StatusCode::CONFLICT
    );

    let ticket = gateway.ticket(&admin, "metrics").await?;
    http_rejected(
        gateway.connect(&ticket, "monitor", &gateway.origin).await,
        401,
    );
    http_rejected(
        gateway.connect(&ticket, "metrics", &gateway.origin).await,
        401,
    );
    let ticket = gateway.ticket(&admin, "metrics").await?;
    http_rejected(
        gateway
            .connect(&ticket, "metrics", "http://console.example")
            .await,
        401,
    );
    http_rejected(
        gateway.connect(&ticket, "metrics", &gateway.origin).await,
        401,
    );

    let ticket = gateway.ticket(&admin, "metrics").await?;
    let mut slow = gateway.connect(&ticket, "metrics", &gateway.origin).await?;
    http_rejected(
        gateway.connect(&ticket, "metrics", &gateway.origin).await,
        401,
    );
    send(
        &mut slow,
        json!({"type":"subscribe","requestId":"slow","scope":"global","intervalMs":200}),
    )
    .await?;
    let first = batch(&mut slow).await?;
    assert_eq!(first["sequence"], "1");
    send(&mut slow, json!({"type":"ping","ts":0})).await?;
    closed(&mut slow).await?;

    let mut active = gateway
        .connect(
            &gateway.ticket(&admin, "metrics").await?,
            "metrics",
            &gateway.origin,
        )
        .await?;
    send(
        &mut active,
        json!({"type":"subscribe","requestId":"active","scope":"global","intervalMs":200}),
    )
    .await?;
    let first = batch(&mut active).await?;
    send(
        &mut active,
        json!({"type":"ack","sequence":first["sequence"]}),
    )
    .await?;
    assert_eq!(batch(&mut active).await?["sequence"], "2");
    let mut second = gateway
        .connect(
            &gateway.ticket(&admin, "monitor").await?,
            "monitor",
            &gateway.origin,
        )
        .await?;
    http_rejected(
        gateway
            .connect(
                &gateway.ticket(&admin, "monitor").await?,
                "monitor",
                &gateway.origin,
            )
            .await,
        429,
    );
    let pending = gateway.ticket(&admin, "metrics").await?;
    gateway
        .ok(Method::POST, "/auth/logout", &admin, None)
        .await?;
    closed(&mut active).await?;
    closed(&mut second).await?;
    assert_eq!(
        gateway
            .request(Method::GET, "/user/userinfo", Some(&admin), None)
            .await?
            .0,
        StatusCode::UNAUTHORIZED
    );
    http_rejected(
        gateway.connect(&pending, "metrics", &gateway.origin).await,
        401,
    );

    gateway.stop().await?;
    gateway.spawn().await?;
    assert_eq!(
        gateway
            .request(Method::GET, "/user/userinfo", Some(&admin), None)
            .await?
            .0,
        StatusCode::UNAUTHORIZED
    );
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_permissions_user_disable_and_password_reset_revoke_live_streams() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    gateway.ok(Method::POST,"/user",&admin,Some(json!({"username":"viewer","password":"Initial viewer credential 123","nickname":"Viewer"}))).await?;
    let users = gateway.ok(Method::GET, "/user/list", &admin, None).await?;
    let user_id = users
        .as_array()
        .ok_or("user list is missing")?
        .iter()
        .find(|value| value["username"] == "viewer")
        .and_then(|value| value["id"].as_i64())
        .ok_or("created user is missing")?;
    gateway.ok(Method::PUT,"/user",&admin,Some(json!({"id":user_id,"nickname":"Viewer","phone":"+12025550111","email":"viewer@example.test"}))).await?;
    gateway
        .ok(
            Method::PUT,
            "/user",
            &admin,
            Some(json!({"id":user_id,"nickname":"Viewer","phone":null})),
        )
        .await?;
    let profile = gateway
        .ok(
            Method::GET,
            &format!("/user/detail/{user_id}"),
            &admin,
            None,
        )
        .await?;
    assert!(profile["phone"].is_null());
    assert_eq!(profile["email"], "viewer@example.test");
    gateway
        .ok(
            Method::POST,
            "/role",
            &admin,
            Some(json!({"name":"Metrics observer","code":"METRICS_OBSERVER","type":1})),
        )
        .await?;
    let roles = gateway.ok(Method::GET, "/role/list", &admin, None).await?;
    let role_id = roles
        .as_array()
        .ok_or("role list is missing")?
        .iter()
        .find(|value| value["code"] == "METRICS_OBSERVER")
        .and_then(|value| value["id"].as_i64())
        .ok_or("created role is missing")?;
    gateway
        .ok(
            Method::PUT,
            &format!("/user/{user_id}/roles"),
            &admin,
            Some(json!([role_id])),
        )
        .await?;
    let permissions = json!([{"kind":"scope","resource":"metrics:read","operation":"access"},{"kind":"scope","resource":"metrics:global","operation":"access"}]);
    gateway
        .ok(
            Method::PUT,
            &format!("/role/{role_id}/permissions"),
            &admin,
            Some(permissions.clone()),
        )
        .await?;
    let oversized = (0..128).map(|index| json!({"kind":"scope","resource":format!("bounded:{index}"),"operation":"access"})).collect::<Vec<_>>();
    assert_eq!(
        gateway
            .request(
                Method::PUT,
                &format!("/role/{role_id}/permissions"),
                Some(&admin),
                Some(json!(oversized))
            )
            .await?
            .0,
        StatusCode::TOO_MANY_REQUESTS
    );
    // The previous grants must still be usable after the rejected candidate graph.
    let login = gateway
        .login("viewer", "Initial viewer credential 123", Uuid::new_v4())
        .await?;
    gateway.ok(Method::PUT,"/auth/password",field(&login,"token")?,Some(json!({"oldPassword":"Initial viewer credential 123","newPassword":"Changed viewer credential 456"}))).await?;
    let login = gateway
        .login("viewer", "Changed viewer credential 456", Uuid::new_v4())
        .await?;
    let viewer = field(&login, "token")?;
    assert_eq!(
        gateway
            .request(
                Method::POST,
                "/auth/ws-ticket",
                Some(viewer),
                Some(json!({"endpoint":"monitor"}))
            )
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        gateway
            .request(
                Method::PUT,
                &format!("/role/{role_id}/permissions"),
                Some(viewer),
                Some(permissions.clone())
            )
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    let mut stream = gateway
        .connect(
            &gateway.ticket(viewer, "metrics").await?,
            "metrics",
            &gateway.origin,
        )
        .await?;
    send(
        &mut stream,
        json!({"type":"subscribe","requestId":"viewer","scope":"global"}),
    )
    .await?;
    let first = batch(&mut stream).await?;
    send(
        &mut stream,
        json!({"type":"ack","sequence":first["sequence"]}),
    )
    .await?;
    gateway
        .ok(
            Method::PUT,
            &format!("/role/{role_id}/permissions"),
            &admin,
            Some(json!([])),
        )
        .await?;
    closed(&mut stream).await?;
    assert_eq!(
        gateway
            .request(
                Method::POST,
                "/auth/ws-ticket",
                Some(viewer),
                Some(json!({"endpoint":"metrics"}))
            )
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    gateway
        .ok(
            Method::PUT,
            &format!("/role/{role_id}/permissions"),
            &admin,
            Some(permissions),
        )
        .await?;
    let mut stream = gateway
        .connect(
            &gateway.ticket(viewer, "metrics").await?,
            "metrics",
            &gateway.origin,
        )
        .await?;
    gateway
        .ok(
            Method::PUT,
            "/user/change-status",
            &admin,
            Some(json!({"id":user_id,"status":1})),
        )
        .await?;
    closed(&mut stream).await?;
    assert_eq!(
        gateway
            .request(Method::GET, "/user/userinfo", Some(viewer), None)
            .await?
            .0,
        StatusCode::UNAUTHORIZED
    );
    gateway
        .ok(
            Method::PUT,
            "/user/change-status",
            &admin,
            Some(json!({"id":user_id,"status":0})),
        )
        .await?;
    assert_eq!(
        gateway
            .request(Method::GET, "/user/userinfo", Some(viewer), None)
            .await?
            .0,
        StatusCode::UNAUTHORIZED
    );
    let login = gateway
        .login("viewer", "Changed viewer credential 456", Uuid::new_v4())
        .await?;
    let viewer = field(&login, "token")?;
    let mut stream = gateway
        .connect(
            &gateway.ticket(viewer, "metrics").await?,
            "metrics",
            &gateway.origin,
        )
        .await?;
    gateway
        .ok(
            Method::PUT,
            "/user/reset-password",
            &admin,
            Some(json!({"id":user_id,"newPassword":"Reset viewer credential 789"})),
        )
        .await?;
    closed(&mut stream).await?;
    assert_eq!(
        gateway
            .request(Method::GET, "/user/userinfo", Some(viewer), None)
            .await?
            .0,
        StatusCode::UNAUTHORIZED
    );
    let login = gateway
        .login("viewer", "Reset viewer credential 789", Uuid::new_v4())
        .await?;
    assert_eq!(login["mustChangePassword"], true);
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_idle_stream_expiry_and_input_limits_cannot_keep_a_session_alive() -> TestResult {
    let mut gateway = GatewayProcess::start(8, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    let mut invalid = gateway
        .connect(
            &gateway.ticket(&admin, "monitor").await?,
            "monitor",
            &gateway.origin,
        )
        .await?;
    send(
        &mut invalid,
        json!({"type":"subscribe","requestId":"over-budget","deviceIds":vec![1;129]}),
    )
    .await?;
    closed(&mut invalid).await?;
    let mut oversized = gateway
        .connect(
            &gateway.ticket(&admin, "monitor").await?,
            "monitor",
            &gateway.origin,
        )
        .await?;
    oversized
        .send(Message::Text("x".repeat(65537).into()))
        .await?;
    closed(&mut oversized).await?;
    let mut idle = gateway
        .connect(
            &gateway.ticket(&admin, "metrics").await?,
            "metrics",
            &gateway.origin,
        )
        .await?;
    tokio::time::sleep(Duration::from_secs(5)).await;
    closed(&mut idle).await?;
    assert_eq!(
        gateway
            .request(Method::GET, "/user/userinfo", Some(&admin), None)
            .await?
            .0,
        StatusCode::UNAUTHORIZED
    );
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test]
async fn real_partial_gateway_activation_retires_before_failed_ui_start_returns() -> TestResult {
    let directory = TempDir::new()?;
    #[cfg(unix)]
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let config = directory.path().join("gateway.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[general]
runtime_dir = {:?}
shutdown_timeout_ms = 10000
[web]
host = "127.0.0.1"
port = {port}
workers = 1
[web.ui]
enabled = true
mode = "filesystem"
filesystem_root = {:?}
"#,
            directory.path().to_string_lossy(),
            directory
                .path()
                .join("missing-public-store")
                .to_string_lossy()
        ),
    )?;
    drop(listener);
    let mut gateway = GatewayProcess {
        completed: false,
        directory,
        config,
        child: None,
        origin: format!("http://127.0.0.1:{port}"),
        client: Client::builder().timeout(Duration::from_secs(2)).build()?,
    };
    assert!(
        gateway.spawn().await.is_err(),
        "failed UI preparation became ready"
    );
    let status = gateway
        .child
        .as_mut()
        .ok_or("missing actual process")?
        .try_wait()?
        .ok_or("partial initialization still owns running process")?;
    assert!(!status.success());
    let logs = std::fs::read_to_string(gateway.directory.path().join("gateway.log"))?;
    assert!(
        logs.contains("WebStart"),
        "failure did not retain its real initialization stage"
    );
    assert!(
        logs.contains("Database connections closed; retained row data remains with its consumers"),
        "partial Gateway/HTTP owners did not confirm retirement before database close"
    );
    assert!(!logs.contains("All process service owners activated"));
    assert!(gateway
        .client
        .get(format!("{}/health", gateway.origin))
        .send()
        .await
        .is_err());
    gateway.child = None;
    gateway.completed = true;
    Ok(())
}

#[tokio::test]
async fn real_original_startup_deadline_never_publishes_ready() -> TestResult {
    let directory = TempDir::new()?;
    #[cfg(unix)]
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let config = directory.path().join("gateway.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[general]
runtime_dir = {:?}
startup_timeout_ms = 1
shutdown_timeout_ms = 10000
[web]
host = "127.0.0.1"
port = {port}
workers = 1
[web.ui]
enabled = false
"#,
            directory.path().to_string_lossy()
        ),
    )?;
    drop(listener);
    let mut gateway = GatewayProcess {
        completed: false,
        directory,
        config,
        child: None,
        origin: format!("http://127.0.0.1:{port}"),
        client: Client::builder().timeout(Duration::from_secs(2)).build()?,
    };
    assert!(
        gateway.spawn().await.is_err(),
        "expired original startup became ready"
    );
    let status = gateway
        .child
        .as_mut()
        .ok_or("missing actual process")?
        .try_wait()?
        .ok_or("expired initialization did not retire")?;
    assert!(!status.success());
    let logs = std::fs::read_to_string(gateway.directory.path().join("gateway.log"))?;
    assert!(
        logs.contains("Deadline"),
        "original startup deadline was lost"
    );
    assert!(!logs.contains("All process service owners activated"));
    assert!(gateway
        .client
        .get(format!("{}/health", gateway.origin))
        .send()
        .await
        .is_err());
    gateway.child = None;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_json_limits_safe_errors_and_original_slow_body_deadline() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 80, 16384).await?;
    let admin = gateway.bootstrap().await?;
    let (status, _) = gateway
        .request(
            Method::PATCH,
            "/system/settings/logging_runtime",
            Some(&admin),
            Some(json!({"level":"info","padding":"x".repeat(32768)})),
        )
        .await?;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    let response = gateway
        .client
        .post(format!("{}/api/auth/login", gateway.origin))
        .header("X-Gateway-Contract", "boot")
        .header("Content-Type", "text/plain")
        .body("{}")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let (status, error) = gateway
        .request(
            Method::PATCH,
            "/system/settings/logging_runtime",
            Some(&admin),
            Some(json!({"level":"private-input-must-not-appear"})),
        )
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!error.to_string().contains("private-input-must-not-appear"));

    gateway.ok(Method::POST, "/role", &admin,
        Some(json!({"name":"JSON policy qualification","code":"JSON_POLICY_QUALIFICATION","type":1}))).await?;
    let roles = gateway.ok(Method::GET, "/role/list", &admin, None).await?;
    let role = roles
        .as_array()
        .ok_or("role list missing")?
        .iter()
        .find(|role| role["code"] == "JSON_POLICY_QUALIFICATION")
        .and_then(|role| role["id"].as_i64())
        .ok_or("qualification role missing")?;
    let permissions = (0..128)
        .map(|index| {
            let prefix = format!("qualification:{index}:");
            let resource = format!("{prefix}{}", "x".repeat(256 - prefix.len()));
            json!({"kind":"scope","resource":resource,"operation":"access"})
        })
        .collect::<Vec<_>>();
    assert!(serde_json::to_vec(&permissions)?.len() > 32768);
    gateway
        .ok(
            Method::PUT,
            &format!("/role/{role}/permissions"),
            &admin,
            Some(Value::Array(permissions)),
        )
        .await?;

    let address = gateway
        .origin
        .strip_prefix("http://")
        .ok_or("unexpected test origin")?;
    let mut stream = TcpStream::connect(address).await?;
    let head = format!("POST /api/point/write HTTP/1.1\r\nHost: localhost\r\nX-Gateway-Contract: boot\r\nAuthorization: Bearer {admin}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{");
    tokio::io::AsyncWriteExt::write_all(&mut stream, head.as_bytes()).await?;
    let mut response = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(3),
        tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut response),
    )
    .await??;
    assert!(
        response.starts_with(b"HTTP/1.1 408"),
        "original incomplete-body deadline was not enforced"
    );
    drop(stream);
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

/// Ordinary native interface reads keep the sole HTTP worker live and retire real children on stop.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_interface_read_keeps_worker_responsive_and_reaps_pending_child() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    gateway.stop().await?;
    let configuration = std::fs::read_to_string(&gateway.config)?;
    assert!(configuration.contains("workers = 2"));
    std::fs::write(
        &gateway.config,
        configuration.replace("workers = 2", "workers = 1"),
    )?;
    let tools = gateway.directory.path().join("native-tools");
    std::fs::create_dir(&tools)?;
    let program = tools.join("networksetup");
    std::fs::write(
        &program,
        r#"#!/bin/sh
fixture=${0%/*}
printf '%s' "$$" > "$fixture/entered"
i=0
while [ ! -f "$fixture/release" ] && [ "$i" -lt 500 ]; do
    /bin/sleep 0.02
    i=$((i+1))
done
printf done > "$fixture/ended"
printf '(1) Ethernet\n(Hardware Port: Ethernet, Device: en0)\n'
"#,
    )?;
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
    gateway.spawn().await?;
    let admin = gateway.bootstrap().await?;
    for stopping in [false, true] {
        let client = gateway.client.clone();
        let url = format!("{}/api/network/interfaces", gateway.origin);
        let token = admin.clone();
        let origin = gateway.origin.clone();
        let pending = tokio::spawn(async move {
            client
                .get(url)
                .header("X-Gateway-Contract", "boot")
                .header("Origin", origin)
                .bearer_auth(token)
                .send()
                .await
        });
        let entered = tools.join("entered");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let pid = loop {
            if let Ok(text) = std::fs::read_to_string(&entered) {
                if let Ok(pid) = text.parse::<u32>() {
                    break pid;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("ordinary native read did not publish its child identity".into());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        if stopping {
            gateway.stop().await?;
            let _terminal = pending.await?;
            assert!(
                !tools.join("ended").exists(),
                "child reached its own timeout instead of being retired"
            );
        } else {
            let health = gateway
                .client
                .get(format!("{}/health", gateway.origin))
                .timeout(Duration::from_secs(2))
                .send()
                .await;
            // Release before any assertion so a failed pre-fix diagnostic cannot strand its tool.
            std::fs::write(tools.join("release"), b"ready")?;
            assert_eq!(pending.await??.status(), StatusCode::OK);
            assert_eq!(
                health?.status(),
                StatusCode::OK,
                "the only HTTP worker was blocked"
            );
            std::fs::remove_file(tools.join("release"))?;
            std::fs::remove_file(tools.join("entered"))?;
            std::fs::remove_file(tools.join("ended"))?;
        }
        assert!(
            !Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?
                .success(),
            "native child was not reaped"
        );
    }
    gateway.completed = true;
    Ok(())
}
