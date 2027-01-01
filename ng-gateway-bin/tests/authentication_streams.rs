//! Real binary, HTTP, WebSocket, protected identity files and persistent SQLite.
//! This runs with the ordinary workspace test gate; no mock gateway or field device is used.
use tungstenite::Error as TungsteniteError;
#[path = "authentication_streams/alarm_history.rs"]
mod alarm_history;
#[path = "authentication_streams/app_deletion.rs"]
mod app_deletion;
#[path = "authentication_streams/app_queue_change.rs"]
mod app_queue_change;
#[cfg(unix)]
#[path = "authentication_streams/app_queue_enabled.rs"]
mod app_queue_enabled;
#[path = "authentication_streams/control_bindings.rs"]
mod control_bindings;
#[path = "authentication_streams/entity_duplicates.rs"]
mod entity_duplicates;
#[cfg(unix)]
#[path = "authentication_streams/process_lifecycle.rs"]
mod process_lifecycle;
#[path = "authentication_streams/quota_journal.rs"]
mod quota_journal;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use futures_util::{SinkExt, StreamExt};
use ng_gateway_app::application::deadline::Expired;
use ng_gateway_sdk::{
    ffi::abi::NG_PLUGIN_SOUTHWARD,
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
    ui_schema::{DriverSchemas, Field, Node, UiDataType},
};
use ng_gateway_test_support::identity::IdentityFixture;
use reqwest::{Client, Method, Response, StatusCode};
use serde_json::{json, Value};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::{
    env::{self as std_env, consts},
    error::Error,
    fs::{self, File, Permissions},
    iter,
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{self, Instant},
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{self, client::IntoClientRequest, http::HeaderValue, Message},
    MaybeTlsStream, WebSocketStream,
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_identity_routes_keep_positional_requests_and_private_responses() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let path = gateway
        .directory
        .path()
        .join("data/ng-gateway.db.identity/bootstrap-admin.json");
    let credential: Value = serde_json::from_slice(&fs::read(path)?)?;
    let prior = field(&credential, "password")?;
    let next = "Identity wire test credential 321";
    let nonce = Uuid::new_v4();
    let (invalid, _) = gateway
        .request(
            Method::POST,
            "/auth/login",
            None,
            Some(json!({"requestId": nonce, "username":"system_admin", "password":prior})),
        )
        .await?;
    assert_eq!(invalid, StatusCode::BAD_REQUEST);

    let initial = gateway
        .send_request(
            Method::POST,
            "/auth/login",
            None,
            Some(json!([nonce, "system_admin", prior])),
        )
        .await?;
    assert_eq!(initial.status(), StatusCode::OK);
    assert_eq!(
        initial
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let initial = initial.json::<Value>().await?;
    assert_eq!(initial["data"]["must_change_password"], true);
    let token = field(&initial["data"], "token")?;
    let payload = token
        .split('.')
        .nth(1)
        .ok_or("issued token omitted its payload")?;
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload)?)?;
    for name in ["exp", "nbf", "iat", "access_token_expire"] {
        assert_eq!(
            claims[name].as_i64(),
            Some(field(&initial["data"], name)?.parse::<i64>()?)
        );
    }
    let invalid = gateway
        .request(
            Method::PUT,
            "/auth/password",
            Some(token),
            Some(json!({"oldPassword":prior,"newPassword":next})),
        )
        .await?;
    assert_eq!(invalid.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        gateway
            .ok(
                Method::PUT,
                "/auth/password",
                token,
                Some(json!([prior, next]))
            )
            .await?,
        true
    );
    assert_eq!(
        gateway
            .request(Method::GET, "/user/userinfo", Some(token), None)
            .await?
            .0,
        StatusCode::UNAUTHORIZED
    );

    let account = gateway.login("system_admin", next, Uuid::new_v4()).await?;
    assert_eq!(account["must_change_password"], false);
    let token = field(&account, "token")?;
    let profile = gateway
        .ok(Method::GET, "/user/userinfo", token, None)
        .await?;
    assert_eq!(profile["must_change_password"], false);
    assert!(profile["roles"].is_array() && profile.get("additional_info").is_some());
    assert!(profile.get("mustChangePassword").is_none() && profile.get("createdAt").is_none());
    let invalid = gateway
        .request(
            Method::POST,
            "/auth/ws-ticket",
            Some(token),
            Some(json!({"scope":"metrics"})),
        )
        .await?;
    assert_eq!(invalid.0, StatusCode::BAD_REQUEST);
    let ticket = gateway
        .send_request(
            Method::POST,
            "/auth/ws-ticket",
            Some(token),
            Some(json!(["metrics"])),
        )
        .await?;
    assert_eq!(ticket.status(), StatusCode::OK);
    assert_eq!(
        ticket
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let ticket = ticket.json::<Value>().await?;
    let ticket = &ticket["data"];
    assert_eq!(field(ticket, "protocol")?, "ng-gateway-stream.v2");
    assert!(field(ticket, "ticket_protocol")?.starts_with("ng-ticket."));
    assert!(field(ticket, "expires_in_ms")?.parse::<u64>()? > 0);
    assert!(ticket.get("token").is_none());
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

struct GatewayProcess {
    binary: PathBuf,
    completed: bool,
    directory: TempDir,
    config: PathBuf,
    child: Option<Child>,
    origin: String,
    client: Client,
}
impl GatewayProcess {
    fn new(directory: TempDir, config: PathBuf, port: u16, timeout: Duration) -> TestResult<Self> {
        let binary = std_env::var_os("CARGO_BIN_EXE_ng-gateway-bin")
            .map(PathBuf::from)
            .ok_or("missing Cargo-selected Gateway binary")?;
        Ok(Self {
            binary,
            completed: false,
            directory,
            config,
            child: None,
            origin: format!("http://127.0.0.1:{port}"),
            client: Client::builder().timeout(timeout).build()?,
        })
    }

    async fn start(
        lifetime_seconds: u64,
        json_body_timeout_ms: u64,
        policy_entries: usize,
    ) -> TestResult<Self> {
        let directory = TempDir::new()?;
        #[cfg(unix)]
        fs::set_permissions(directory.path(), Permissions::from_mode(0o700))?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let config = directory.path().join("gateway.toml");
        fs::write(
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
        let mut gateway = Self::new(directory, config, port, Duration::from_secs(20))?;
        gateway.spawn().await?;
        Ok(gateway)
    }
    async fn spawn(&mut self) -> TestResult {
        if !self
            .directory
            .path()
            .join("data/ng-gateway.db")
            .try_exists()?
        {
            let status = Command::new(&self.binary)
                .current_dir(self.directory.path())
                .env_clear()
                .arg("--init-empty")
                .arg("--config")
                .arg(&self.config)
                .output()?;
            if !status.status.success() {
                return Err(format!(
                    "fixture installation failed: {}",
                    String::from_utf8_lossy(&status.stderr)
                )
                .into());
            }
        }
        let log = File::create(self.directory.path().join("gateway.log"))?;
        let mut command = Command::new(&self.binary);
        command
            .arg("--config")
            .arg(&self.config)
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log));
        // Test fixtures never inherit deployment paths, listener addresses or credentials.
        for (name, _) in std_env::vars_os() {
            if name.to_string_lossy().starts_with("NG_") {
                command.env_remove(name);
            }
        }
        // Per-fixture read-only tools never change the user's process environment.
        let tools = self.directory.path().join("native-tools");
        if tools.is_dir() {
            let original = std_env::var_os("PATH").unwrap_or_default();
            let paths = iter::once(tools).chain(std_env::split_paths(&original));
            command.env("PATH", std_env::join_paths(paths)?);
        }
        // Only the test-owned Unix endpoint can receive supervisor notifications.
        command
            .env_remove("NOTIFY_SOCKET")
            .env_remove("WATCHDOG_USEC")
            .env_remove("WATCHDOG_PID");
        #[cfg(unix)]
        {
            let socket = self.directory.path().join("notify.socket");
            if socket.exists() {
                command
                    .env("NOTIFY_SOCKET", socket)
                    .env("WATCHDOG_USEC", "3000000");
            }
        }
        self.child = Some(command.spawn()?);
        let deadline = Instant::now() + Duration::from_secs(30);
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
            if let Ok(response) = time::timeout_at(
                deadline,
                self.client
                    .get(format!("{}/health/ready", self.origin))
                    .send(),
            )
            .await?
            {
                if response.status() == StatusCode::OK
                    && time::timeout_at(deadline, response.text()).await?? == "OK"
                {
                    return Ok(());
                }
            }
            time::sleep(Duration::from_millis(25)).await;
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
            time::sleep(Duration::from_millis(25)).await;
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
        let response = self.send_request(method, path, token, body).await?;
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
    async fn send_request(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> TestResult<Response> {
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
        Ok(request.send().await?)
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
                Some(json!({"username":username,"password":password,"request_id":id})),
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
    ) -> Result<Socket, TungsteniteError> {
        let mut request = format!("{}/api/ws/{endpoint}", self.origin.replace("http:", "ws:"))
            .into_client_request()?;
        request.headers_mut().insert(
            "Origin",
            HeaderValue::from_str(origin).map_err(|_| TungsteniteError::AttackAttempt)?,
        );
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            HeaderValue::from_str(&format!(
                "{},{}",
                ticket["protocol"].as_str().unwrap_or_default(),
                ticket["ticket_protocol"].as_str().unwrap_or_default()
            ))
            .map_err(|_| TungsteniteError::AttackAttempt)?,
        );
        let (socket, response) = connect_async(request).await?;
        assert_eq!(
            response
                .headers()
                .get("Sec-WebSocket-Protocol")
                .and_then(|value| value.to_str().ok()),
            Some("ng-gateway-stream.v2")
        );
        Ok(socket)
    }
    async fn bootstrap(&self) -> TestResult<String> {
        let path = self
            .directory
            .path()
            .join("data/ng-gateway.db.identity/bootstrap-admin.json");
        let credential: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let password = field(&credential, "password")?;
        let login = self.login("system_admin", password, Uuid::new_v4()).await?;
        assert_eq!(login["must_change_password"], true);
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
        self.ok(Method::PUT,"/auth/password",token,Some(json!({"old_password":password,"new_password":"Independent acceptance credential 123"}))).await?;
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
        assert_eq!(login["must_change_password"], false);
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
                "old_password": "Initial network observer credential 123",
                "new_password": "Current network observer credential 456"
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
                "ip_config": {
                    "method": "static", "ip_address": "192.0.2.20", "prefix_length": 0
                }
            })),
            StatusCode::BAD_REQUEST,
        ),
        (
            Method::PUT,
            Some(json!([{
                "method": "static", "ip_address": "192.0.2.20", "prefix_length": 0
            }])),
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
    for retired in [
        json!({"ipConfig":{"method":"static","ipAddress":"192.0.2.20","prefixLength":24}}),
        json!({"ip_config":{"method":"disabled","dns":[]}}),
    ] {
        assert_eq!(
            gateway
                .request(
                    Method::PUT,
                    "/network/interfaces/ng-uc20-missing",
                    Some(&admin),
                    Some(retired),
                )
                .await?
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

/// The installed macOS backend reports real interfaces and capabilities through the boot API.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_network_readback() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    let interfaces = gateway
        .ok(Method::GET, "/network/interfaces", &admin, None)
        .await?;
    let interfaces = interfaces.as_array().ok_or("missing interface rows")?;
    assert!(!interfaces
        .iter()
        .any(|interface| interface["name"] == "lo0"));
    let hidden = gateway
        .send_request(Method::GET, "/network/interfaces/lo0", Some(&admin), None)
        .await?;
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);
    drop(hidden);

    if let Some(interface) = interfaces.first() {
        let path = format!("/network/interfaces/{}", field(interface, "name")?);
        let detail = gateway.ok(Method::GET, &path, &admin, None).await?;
        assert_eq!(detail["name"], interface["name"]);
        assert_eq!(detail["kind"], interface["kind"]);
        assert!(detail["mtu"].as_u64().is_some_and(|mtu| mtu > 0));
        let rx_bytes = detail
            .get("rx_bytes")
            .ok_or("missing interface byte counter")?;
        if let Some(value) = rx_bytes.as_str() {
            assert_eq!(value.parse::<u64>()?.to_string(), value);
        } else {
            assert!(rx_bytes.is_null());
        }
        assert!(detail.get("rxBytes").is_none());
    }

    let capabilities = gateway
        .ok(Method::GET, "/network/capabilities", &admin, None)
        .await?;
    assert_eq!(capabilities["platform"], "partial");
    assert_eq!(capabilities["os"], "macos");
    assert_eq!(capabilities["arch"], consts::ARCH);
    assert_eq!(capabilities["can_configure_interfaces"], true);
    assert_eq!(capabilities["can_manage_ap"], false);
    assert_eq!(capabilities["network_manager_available"], false);
    let wireless = capabilities["wireless_interfaces"]
        .as_array()
        .ok_or("missing wireless capability rows")?;
    assert_eq!(capabilities["can_scan_wifi"], !wireless.is_empty());
    assert_eq!(
        capabilities["can_connect_wifi"],
        capabilities["can_scan_wifi"]
    );

    let status = gateway
        .ok(Method::GET, "/network/wifi/status", &admin, None)
        .await?;
    assert_eq!(status["connected"], status["ssid"].is_string());
    let absent = gateway
        .ok(
            Method::GET,
            "/network/wifi/status?interface=lo0",
            &admin,
            None,
        )
        .await?;
    assert_eq!(absent["connected"], false);
    assert_eq!(absent.get("ssid"), Some(&Value::Null));
    assert_eq!(absent["interface_name"], "lo0");

    eprintln!(
        "macOS native readback: admitted_interfaces={}, wireless_interfaces={}",
        interfaces.len(),
        wireless.len()
    );
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_gateway_role_page_enforces_window_and_projects_sqlite_rows() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let path = "/role/page";
    assert_eq!(
        gateway
            .send_request(Method::GET, path, None, None)
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let admin = gateway.bootstrap().await?;
    gateway
        .ok(
            Method::POST,
            "/role",
            &admin,
            Some(json!({
                "name": "foundation Role Observer",
                "code": "foundation_ROLE_OBSERVER",
                "type": 1,
            })),
        )
        .await?;
    let defaults = gateway.ok(Method::GET, path, &admin, None).await?;
    assert_eq!(defaults["page"], 1);
    assert_eq!(defaults["page_size"], 50);
    assert!(field(&defaults, "total")?.parse::<u64>()? >= 1);

    let filtered = gateway
        .ok(
            Method::GET,
            "/role/page?code=foundation_ROLE_OBSERVER&page_size=500",
            &admin,
            None,
        )
        .await?;
    assert_eq!(filtered["total"], "1");
    assert_eq!(filtered["pages"], 1);
    assert_eq!(filtered["page_size"], 500);
    let rows = filtered["records"]
        .as_array()
        .ok_or("role page rows are missing")?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["code"], "foundation_ROLE_OBSERVER");
    assert_eq!(rows[0]["type"], 1);
    assert!(rows[0].get("additional_info").is_some());
    assert!(field(&rows[0], "created_at")?.ends_with('Z'));
    assert!(rows[0].get("createdAt").is_none());

    for (query, expected) in [
        ("page=0", StatusCode::UNPROCESSABLE_ENTITY),
        ("page_size=501", StatusCode::UNPROCESSABLE_ENTITY),
        ("page_size=bad", StatusCode::BAD_REQUEST),
        ("pageSize=500", StatusCode::BAD_REQUEST),
        ("page=1&page=2", StatusCode::BAD_REQUEST),
    ] {
        let response = gateway
            .send_request(Method::GET, &format!("{path}?{query}"), Some(&admin), None)
            .await?;
        assert_eq!(response.status(), expected, "{query}");
        assert!(!response.bytes().await?.is_empty(), "{query}");
    }
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_gateway_user_page_keeps_filtered_identity_and_decimal_count() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let path = "/user/page";
    assert_eq!(
        gateway
            .send_request(Method::GET, path, None, None)
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let admin = gateway.bootstrap().await?;
    gateway
        .ok(
            Method::POST,
            "/user",
            &admin,
            Some(json!({
                "username": "foundation_user_observer",
                "nickname": "foundation User Observer",
                "password": "Independent user fixture only 123",
                "email": "foundation-observer@example.invalid",
            })),
        )
        .await?;
    let defaults = gateway.ok(Method::GET, path, &admin, None).await?;
    assert_eq!(defaults["page"], 1);
    assert_eq!(defaults["page_size"], 50);
    assert!(field(&defaults, "total")?.parse::<u64>()? >= 2);

    let filtered = gateway
        .ok(
            Method::GET,
            "/user/page?username=foundation_user_observer&email=example.invalid&page_size=500",
            &admin,
            None,
        )
        .await?;
    assert_eq!(filtered["total"], "1");
    assert_eq!(filtered["pages"], 1);
    assert_eq!(filtered["page_size"], 500);
    let rows = filtered["records"]
        .as_array()
        .ok_or("user page rows are missing")?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["username"], "foundation_user_observer");
    assert_eq!(rows[0]["email"], "foundation-observer@example.invalid");
    assert!(rows[0].get("additional_info").is_some());
    assert!(field(&rows[0], "created_at")?.ends_with('Z'));
    assert!(rows[0].get("createdAt").is_none() && rows[0].get("password").is_none());
    let beyond = gateway
        .ok(
            Method::GET,
            "/user/page?username=foundation_user_observer&page=2&page_size=1",
            &admin,
            None,
        )
        .await?;
    assert_eq!(beyond["total"], "1");
    assert_eq!(beyond["records"], json!([]));

    for (query, expected) in [
        ("page=0", StatusCode::UNPROCESSABLE_ENTITY),
        ("page_size=501", StatusCode::UNPROCESSABLE_ENTITY),
        ("page_size=bad", StatusCode::BAD_REQUEST),
        ("pageSize=500", StatusCode::BAD_REQUEST),
        ("username=one&username=two", StatusCode::BAD_REQUEST),
        ("principal=system_admin", StatusCode::BAD_REQUEST),
    ] {
        let response = gateway
            .send_request(Method::GET, &format!("{path}?{query}"), Some(&admin), None)
            .await?;
        assert_eq!(response.status(), expected, "{query}");
        assert!(!response.bytes().await?.is_empty(), "{query}");
    }
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_subscription_resources_are_rejected_before_commit() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    let missing = 987654;
    let subscription_path = format!("/northward-sub/{missing}");
    for (method, path, body, resource) in [
        (
            Method::POST,
            "/northward-sub",
            Some(json!({"app_id": missing, "all_devices": true, "priority": 2})),
            "northward app",
        ),
        (
            Method::PUT,
            "/northward-sub",
            Some(json!({"id": missing, "priority": 2})),
            "northward subscription",
        ),
        (
            Method::DELETE,
            subscription_path.as_str(),
            None,
            "northward subscription",
        ),
    ] {
        let (status, body) = gateway.request(method, path, Some(&admin), body).await?;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Not Found");
        assert_eq!(body["message"], format!("`{resource} {missing}` not found"));
    }
    gateway.stop().await?;
    gateway.spawn().await?;
    let login = gateway
        .login(
            "system_admin",
            "Independent acceptance credential 123",
            Uuid::new_v4(),
        )
        .await?;
    let page = gateway
        .ok(
            Method::GET,
            &format!("/northward-sub/page?app_id={missing}"),
            field(&login, "token")?,
            None,
        )
        .await?;
    assert_eq!(page["total"], "0", "orphan subscription survived restart");
    assert_eq!(page["records"], json!([]));
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test]
async fn topology_clear_routes_require_parent_fields() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let token = gateway.bootstrap().await?;
    let missing = 987_654;
    for (route, key, legacy) in [
        ("/point/clear", "device_id", "deviceId"),
        ("/action/clear", "device_id", "deviceId"),
        ("/device/clear", "channel_id", "channelId"),
    ] {
        let body = json!({(key):missing});
        // An absent editing basis fails in the query extractor, before a
        // handler has produced a JSON envelope.
        let no_basis = gateway
            .send_request(Method::POST, route, Some(&token), Some(body.clone()))
            .await?;
        assert_eq!(no_basis.status(), StatusCode::BAD_REQUEST);
        let path = format!("{route}?request_id={}&expected={missing}@1", Uuid::new_v4());
        let (status, _) = gateway
            .request(
                Method::POST,
                &path,
                Some(&token),
                Some(json!({(legacy):missing})),
            )
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Canonical fields reach the command owner. No parent exists and
        // no revision can bind that empty scope to the proposed channel.
        let (status, reason) = gateway
            .request(Method::POST, &path, Some(&token), Some(body.clone()))
            .await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(field(&reason, "message")?.contains("selected channel scope has changed"));
        let path = format!("{route}?request_id={}&expected=new", Uuid::new_v4());
        let (status, _) = gateway
            .request(Method::POST, &path, Some(&token), Some(body))
            .await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_gateway_app_sub_page_accepts_exact_scope_and_rejects_inert_filters() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let path = "/northward-sub/page";
    let tree = "/northward-sub/device-tree";
    for unauthorized in [path, tree] {
        assert_eq!(
            gateway
                .send_request(Method::GET, unauthorized, None, None)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let admin = gateway.bootstrap().await?;
    let empty_directory = json!({"records": [], "next_after_id": null});
    assert_eq!(
        gateway.ok(Method::GET, tree, &admin, None).await?,
        empty_directory
    );
    let defaults = gateway.ok(Method::GET, path, &admin, None).await?;
    assert_eq!(defaults["page"], 1);
    assert_eq!(defaults["page_size"], 50);
    assert_eq!(defaults["total"], "0");

    let scoped = gateway
        .ok(
            Method::GET,
            "/northward-sub/page?app_id=42&page_size=500",
            &admin,
            None,
        )
        .await?;
    assert_eq!(scoped["total"], "0");
    assert_eq!(scoped["pages"], 0);
    assert_eq!(scoped["page_size"], 500);
    assert_eq!(scoped["records"], json!([]));

    for (query, expected) in [
        ("page=0", StatusCode::UNPROCESSABLE_ENTITY),
        ("page_size=501", StatusCode::UNPROCESSABLE_ENTITY),
        ("page_size=bad", StatusCode::BAD_REQUEST),
        ("app_id=bad", StatusCode::BAD_REQUEST),
        ("appId=42", StatusCode::BAD_REQUEST),
        ("pageSize=100", StatusCode::BAD_REQUEST),
        (
            "start_time=2099-01-01T00%3A00%3A00Z",
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = gateway
            .send_request(Method::GET, &format!("{path}?{query}"), Some(&admin), None)
            .await?;
        assert_eq!(response.status(), expected, "{query}");
        assert!(!response.bytes().await?.is_empty(), "{query}");
    }
    // An authenticated role-page observer still needs the original subscription-read grant.
    gateway
        .ok(
            Method::POST,
            "/role",
            &admin,
            Some(json!({
                "name": "Subscription tree observer",
                "code": "SUB_TREE_OBSERVER",
                "type": 1,
            })),
        )
        .await?;
    let roles = gateway
        .ok(
            Method::GET,
            "/role/page?code=SUB_TREE_OBSERVER",
            &admin,
            None,
        )
        .await?;
    let role_id = roles["records"][0]["id"]
        .as_i64()
        .ok_or("tree role missing")?;
    let role_path = format!("/role/{role_id}/permissions");
    let role_read = json!({"kind":"scope","resource":"role:read","operation":"access"});
    gateway
        .ok(Method::PUT, &role_path, &admin, Some(json!([role_read])))
        .await?;

    let username = "tree_observer";
    let first = "Initial subscription observer credential 123";
    let current = "Current subscription observer credential 456";
    gateway
        .ok(
            Method::POST,
            "/user",
            &admin,
            Some(json!({
                "username": username, "password": first, "nickname": "Subscription tree observer",
            })),
        )
        .await?;
    let users = gateway
        .ok(
            Method::GET,
            "/user/page?username=tree_observer",
            &admin,
            None,
        )
        .await?;
    let user_id = users["records"][0]["id"]
        .as_i64()
        .ok_or("tree observer missing")?;
    gateway
        .ok(
            Method::PUT,
            &format!("/user/{user_id}/roles"),
            &admin,
            Some(json!([role_id])),
        )
        .await?;
    let login = gateway.login(username, first, Uuid::new_v4()).await?;
    gateway
        .ok(
            Method::PUT,
            "/auth/password",
            field(&login, "token")?,
            Some(json!({"old_password":first,"new_password":current})),
        )
        .await?;
    let login = gateway.login(username, current, Uuid::new_v4()).await?;
    let observer = field(&login, "token")?;
    assert_eq!(
        gateway
            .send_request(Method::GET, tree, Some(observer), None)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let subscription_read =
        json!({"kind":"scope","resource":"northward-sub:read","operation":"access"});
    gateway
        .ok(
            Method::PUT,
            &role_path,
            &admin,
            Some(json!([role_read, subscription_read])),
        )
        .await?;
    assert_eq!(
        gateway.ok(Method::GET, tree, observer, None).await?,
        empty_directory
    );
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_gateway_point_page_uses_typed_filters_and_wire_window() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let path = "/point/page";
    assert_eq!(
        gateway
            .send_request(Method::GET, path, None, None)
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let admin = gateway.bootstrap().await?;
    let defaults = gateway.ok(Method::GET, path, &admin, None).await?;
    assert_eq!(defaults["page"], 1);
    assert_eq!(defaults["page_size"], 50);
    assert_eq!(defaults["total"], "0");
    let scoped = gateway.ok(
        Method::GET, "/point/page?device_id=42&data_type=5&access_mode=2&sort_by=name&sort_order=desc&page_size=500",
        &admin, None,
    ).await?;
    assert_eq!(scoped["total"], "0");
    assert_eq!(scoped["pages"], 0);
    assert_eq!(scoped["page_size"], 500);
    assert_eq!(scoped["records"], json!([]));

    for (query, expected) in [
        ("page=0", StatusCode::UNPROCESSABLE_ENTITY),
        ("page_size=501", StatusCode::UNPROCESSABLE_ENTITY),
        ("page_size=bad", StatusCode::BAD_REQUEST),
        ("deviceId=42", StatusCode::BAD_REQUEST),
        ("sort_order=DESC", StatusCode::BAD_REQUEST),
        ("sortBy=name", StatusCode::BAD_REQUEST),
        (
            "start_time=2099-01-01T00%3A00%3A00Z",
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = gateway
            .send_request(Method::GET, &format!("{path}?{query}"), Some(&admin), None)
            .await?;
        assert_eq!(response.status(), expected, "{query}");
        assert!(!response.bytes().await?.is_empty(), "{query}");
    }
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_gateway_device_page_uses_exact_channel_and_numbered_window() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let path = "/device/page";
    assert_eq!(
        gateway
            .send_request(Method::GET, path, None, None)
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let admin = gateway.bootstrap().await?;
    let defaults = gateway.ok(Method::GET, path, &admin, None).await?;
    assert_eq!(defaults["page"], 1);
    assert_eq!(defaults["page_size"], 50);
    assert_eq!(defaults["total"], "0");
    let scoped = gateway.ok(Method::GET,
        "/device/page?channel_id=42&device_name=pump&sort_by=device_name&sort_order=desc&page_size=500",
        &admin, None).await?;
    assert_eq!(scoped["page_size"], 500);
    assert_eq!(scoped["total"], "0");
    assert_eq!(scoped["records"], json!([]));
    for (query, expected) in [
        ("page=0", StatusCode::UNPROCESSABLE_ENTITY),
        ("page_size=501", StatusCode::UNPROCESSABLE_ENTITY),
        ("page_size=bad", StatusCode::BAD_REQUEST),
        ("channelId=42", StatusCode::BAD_REQUEST),
        ("sort_order=DESC", StatusCode::BAD_REQUEST),
        (
            "start_time=2099-01-01T00%3A00%3A00Z",
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = gateway
            .send_request(Method::GET, &format!("{path}?{query}"), Some(&admin), None)
            .await?;
        assert_eq!(response.status(), expected, "{query}");
        assert!(!response.bytes().await?.is_empty(), "{query}");
    }
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_gateway_artifact_pages_keep_enum_grammar_and_numbered_windows() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    gateway.stop().await?;
    let metadata = DriverSchemas {
        channel: vec![Node::Field(Box::new(Field {
            path: "revision".into(),
            label: "Revision".into(),
            data_type: UiDataType::Integer,
            default_value: Some(json!(9_007_199_254_740_993_u64)),
            order: None,
            ui: None,
            rules: None,
            when: None,
        }))],
        ..DriverSchemas::default()
    };
    let fixture = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        true,
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some(SDK_BUILD_ID),
        Some(&serde_json::to_string(&metadata)?),
    )?;
    let directory = gateway.directory.path().join("drivers/builtin");
    fs::create_dir_all(&directory)?;
    let image = directory.join(format!("fixture.{}", consts::DLL_EXTENSION));
    fs::copy(fixture.path(), image)?;
    gateway.spawn().await?;
    let drivers = gateway
        .ok(Method::GET, "/driver/list", &admin, None)
        .await?;
    let listed = drivers
        .as_array()
        .ok_or("driver list is not an array")?
        .iter()
        .find(|value| value["driverType"] == "identity-fixture")
        .ok_or("startup discovery did not install the builtin driver")?;
    let driver_id = listed["id"].as_i64().ok_or("invalid installed driver ID")?;
    let detail_route = format!("/driver/detail/{driver_id}");
    let reference_route = format!("/driver/referenced/{driver_id}");
    let remove_route = format!("/driver/{driver_id}");
    for route in ["/driver/list", &detail_route, &reference_route] {
        let unauthorized = gateway.send_request(Method::GET, route, None, None).await?;
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    }
    let detail = gateway.ok(Method::GET, &detail_route, &admin, None).await?;
    assert_eq!(listed, &detail);
    assert_eq!(detail["driverType"], "identity-fixture");
    assert_eq!(
        detail["metadata"]["channel"][0]["default_value"].as_u64(),
        Some(9_007_199_254_740_993)
    );
    assert_eq!(
        gateway
            .ok(Method::GET, &reference_route, &admin, None)
            .await?,
        json!(false)
    );
    for (method, route, expected, message) in [
        (
            Method::GET,
            "/driver/detail/2147483647",
            StatusCode::NOT_FOUND,
            "DRIVER",
        ),
        (
            Method::DELETE,
            "/driver/2147483647",
            StatusCode::NOT_FOUND,
            "DRIVER",
        ),
        (
            Method::DELETE,
            &remove_route,
            StatusCode::BAD_REQUEST,
            "Cannot uninstall built-in driver",
        ),
    ] {
        let (status, body) = gateway.request(method, route, Some(&admin), None).await?;
        assert_eq!(status, expected);
        assert!(field(&body, "message")?.contains(message));
    }
    assert_eq!(
        gateway.ok(Method::GET, &detail_route, &admin, None).await?,
        detail
    );
    for resource in ["driver", "plugin"] {
        let path = format!("/{resource}/page");
        assert_eq!(
            gateway
                .send_request(Method::GET, &path, None, None)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let defaults = gateway.ok(Method::GET, &path, &admin, None).await?;
        assert_eq!(defaults["page"], 1);
        assert_eq!(defaults["page_size"], 50);
        field(&defaults, "total")?.parse::<u64>()?;
        let query = format!("{path}?name=absent-fixture&{resource}_type=fixture&source=0&os_type=2&os_arch=1&page_size=500");
        let scoped = gateway.ok(Method::GET, &query, &admin, None).await?;
        assert_eq!(scoped["page_size"], 500);
        assert_eq!(scoped["total"], "0");
        assert_eq!(scoped["records"], json!([]));
        for (query, expected) in [
            ("page=0", StatusCode::UNPROCESSABLE_ENTITY),
            ("page_size=501", StatusCode::UNPROCESSABLE_ENTITY),
            ("page_size=bad", StatusCode::BAD_REQUEST),
            ("source=7", StatusCode::BAD_REQUEST),
            ("os_type=4", StatusCode::BAD_REQUEST),
            ("osArch=1", StatusCode::BAD_REQUEST),
            (
                "start_time=2099-01-01T00%3A00%3A00Z",
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let response = gateway
                .send_request(Method::GET, &format!("{path}?{query}"), Some(&admin), None)
                .await?;
            assert_eq!(response.status(), expected, "{path}?{query}");
            assert!(!response.bytes().await?.is_empty(), "{path}?{query}");
        }
    }
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_gateway_action_page_uses_exact_device_and_numbered_window() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let path = "/action/page";
    for route in [
        path,
        "/action/list",
        "/action/detail/42",
        "/action/by-device/42",
    ] {
        assert_eq!(
            gateway
                .send_request(Method::GET, route, None, None)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let admin = gateway.bootstrap().await?;
    let defaults = gateway.ok(Method::GET, path, &admin, None).await?;
    assert_eq!(defaults["page"], 1);
    assert_eq!(defaults["page_size"], 50);
    assert_eq!(defaults["total"], "0");
    assert_eq!(
        gateway
            .ok(Method::GET, "/action/list", &admin, None)
            .await?,
        json!([])
    );
    assert_eq!(
        gateway
            .ok(Method::GET, "/action/by-device/42", &admin, None)
            .await?,
        json!([])
    );
    let (status, missing) = gateway
        .request(Method::GET, "/action/detail/42", Some(&admin), None)
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(field(&missing, "message")?.contains("ACTION"));
    let scoped = gateway
        .ok(
            Method::GET,
            "/action/page?device_id=42&command=read&sort_by=name&sort_order=desc&page_size=500",
            &admin,
            None,
        )
        .await?;
    assert_eq!(scoped["page_size"], 500);
    assert_eq!(scoped["total"], "0");
    assert_eq!(scoped["records"], json!([]));
    for (query, expected) in [
        ("page=0", StatusCode::UNPROCESSABLE_ENTITY),
        ("page_size=501", StatusCode::UNPROCESSABLE_ENTITY),
        ("page_size=bad", StatusCode::BAD_REQUEST),
        ("deviceId=42", StatusCode::BAD_REQUEST),
        ("sort_order=DESC", StatusCode::BAD_REQUEST),
        ("inputs=%5B%5D", StatusCode::BAD_REQUEST),
    ] {
        let response = gateway
            .send_request(Method::GET, &format!("{path}?{query}"), Some(&admin), None)
            .await?;
        assert_eq!(response.status(), expected, "{query}");
        assert!(!response.bytes().await?.is_empty(), "{query}");
    }
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_gateway_channel_and_app_pages_enforce_window_and_query_authority() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    let path = "/plugin/referenced/42";
    assert_eq!(
        gateway
            .send_request(Method::GET, path, None, None)
            .await?
            .status(),
        StatusCode::UNAUTHORIZED,
    );
    assert_eq!(
        gateway.ok(Method::GET, path, &admin, None).await?,
        json!(false)
    );
    for (path, filters, invalid_filters) in [
        (
            "/channel/page",
            "name=missing&status=1&sort_by=name&sort_order=desc",
            ["sortBy=name", "start_time=2026-11-01T00%3A00%3A00Z", "can_activate=true"],
        ),
        (
            "/northward-app/page",
            "plugin_id=42&status=1&start_time=2026-11-01T00%3A00%3A00Z&end_time=2026-11-02T00%3A00%3A00Z",
            ["pluginId=42", "start_time=not-a-date", "configuration_state=active"],
        ),
    ] {
        assert_eq!(
            gateway.send_request(Method::GET, path, None, None).await?.status(),
            StatusCode::UNAUTHORIZED,
        );
        let defaults = gateway.ok(Method::GET, path, &admin, None).await?;
        assert_eq!(defaults["page"], 1);
        assert_eq!(defaults["page_size"], 50);
        assert_eq!(defaults["total"], "0");
        let scoped = gateway.ok(
            Method::GET,
            &format!("{path}?{filters}&page_size=500"),
            &admin,
            None,
        ).await?;
        assert_eq!(scoped["page_size"], 500);
        assert_eq!(scoped["total"], "0");
        assert_eq!(scoped["records"], json!([]));
        for (query, expected) in [
            ("page=0", StatusCode::UNPROCESSABLE_ENTITY),
            ("page_size=501", StatusCode::UNPROCESSABLE_ENTITY),
            ("page_size=bad", StatusCode::BAD_REQUEST),
            ("pageSize=100", StatusCode::BAD_REQUEST),
        ]
        .into_iter()
        .chain(invalid_filters.map(|query| (query, StatusCode::BAD_REQUEST)))
        {
            let response = gateway
                .send_request(Method::GET, &format!("{path}?{query}"), Some(&admin), None)
                .await?;
            assert_eq!(response.status(), expected, "{path}?{query}");
            assert!(!response.bytes().await?.is_empty());
        }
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
fn http_rejected(result: Result<Socket, TungsteniteError>, expected: u16) {
    assert!(
        matches!(result,Err(TungsteniteError::Http(response)) if response.status().as_u16()==expected),
        "unexpected upgrade result"
    );
}
async fn send(socket: &mut Socket, value: Value) -> TestResult {
    socket.send(Message::Text(value.to_string().into())).await?;
    Ok(())
}
async fn batch(socket: &mut Socket) -> TestResult<Value> {
    time::timeout(Duration::from_secs(4), async {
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
fn applied_metrics(frame: &Value) -> TestResult<Value> {
    let messages = frame["messages"].as_array().ok_or("no metrics")?;
    assert_eq!(messages.len(), 1);
    let sample = &messages[0];
    assert_eq!(sample["type"], "snapshot");
    assert_eq!(sample["scope"], "global");
    let _: Uuid = field(sample, "subscription_id")?.parse()?;
    let transfer: Uuid = field(sample, "transfer_id")?.parse()?;
    let _: i64 = field(sample, "ts")?.parse()?;
    let _: u64 = field(&sample["data"]["metrics"], "total_collections")?.parse()?;
    Ok(
        json!({"type":"ack","sequence":frame["sequence"],"receipts":[{"part":0,"state":"applied","transfer_id":transfer}]}),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_stream_receipts_fence_replacement_sessions_and_incomplete_application() -> TestResult
{
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    let mut obsolete = gateway.ticket(&admin, "metrics").await?;
    obsolete["protocol"] = json!("ng-gateway-boot");
    http_rejected(
        gateway.connect(&obsolete, "metrics", &gateway.origin).await,
        401,
    );
    let subscribe = |request: &str| json!({"type":"subscribe","request_id":request,"scope":"global","interval_ms":"200"});
    let mut original = None;
    for fault in [
        "missing",
        "staged",
        "wrong_part",
        "old_connection",
        "duplicate",
        "foreign",
        "conflicting_replay",
        "old_selection",
    ] {
        let mut socket = gateway
            .connect(
                &gateway.ticket(&admin, "metrics").await?,
                "metrics",
                &gateway.origin,
            )
            .await?;
        send(&mut socket, subscribe("A")).await?;
        let first = batch(&mut socket).await?;
        let original_receipt = applied_metrics(&first)?;
        assert_eq!(first["sequence"], "1");
        let mut bad = original_receipt.clone();
        match fault {
            "missing" => bad = json!({"type":"ack","sequence":"1"}),
            "staged" => bad["receipts"][0]["state"] = json!("staged"),
            "wrong_part" => bad["receipts"][0]["part"] = json!(1),
            "old_connection" => bad = original.take().ok_or("missing prior receipt")?,
            "duplicate" => {
                bad["receipts"] = json!([
                    original_receipt["receipts"][0],
                    original_receipt["receipts"][0]
                ])
            }
            "foreign" => bad["receipts"][0]["transfer_id"] = json!(Uuid::new_v4()),
            "conflicting_replay" => {
                send(&mut socket, original_receipt.clone()).await?;
                send(&mut socket, original_receipt.clone()).await?;
                let second = batch(&mut socket).await?;
                assert_eq!(second["sequence"], "2");
                send(&mut socket, original_receipt).await?;
                send(&mut socket, applied_metrics(&second)?).await?;
                let third = batch(&mut socket).await?;
                assert_eq!(third["sequence"], "3");
                bad = applied_metrics(&second)?;
                bad["receipts"][0]["state"] = json!("staged");
            }
            "old_selection" => {
                send(&mut socket, subscribe("B")).await?;
                let second = batch(&mut socket).await?;
                assert_eq!(second["sequence"], "2");
                assert_eq!(second["messages"][0]["request_id"], "B");
                assert_ne!(
                    first["messages"][0]["subscription_id"],
                    second["messages"][0]["subscription_id"]
                );
                send(&mut socket, original_receipt).await?;
                send(&mut socket, applied_metrics(&second)?).await?;
                let third = batch(&mut socket).await?;
                assert_eq!(third["sequence"], "3");
                bad["sequence"] = json!("3");
            }
            _ => return Err("unknown receipt fault".into()),
        }
        if fault == "missing" {
            original = Some(applied_metrics(&first)?);
        }
        send(&mut socket, bad).await?;
        let frame = time::timeout(Duration::from_secs(3), socket.next())
            .await?
            .ok_or("no notice")??;
        let text = frame.to_text()?;
        let notice: Value = serde_json::from_str(text)?;
        assert_eq!(notice["type"], "error", "{fault}");
        assert_eq!(notice["code"], "invalid_stream_request", "{fault}");
        closed(&mut socket).await?;
    }
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

async fn closed(socket: &mut Socket) -> TestResult {
    time::timeout(Duration::from_secs(4), async {
        while let Some(message) = socket.next().await {
            match message {
                Ok(Message::Close(_))
                | Err(TungsteniteError::ConnectionClosed | TungsteniteError::AlreadyClosed) => {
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

    let mut legacy = gateway
        .connect(
            &gateway.ticket(&admin, "metrics").await?,
            "metrics",
            &gateway.origin,
        )
        .await?;
    send(
        &mut legacy,
        json!({"type":"subscribe","requestId":"legacy","scope":"global","intervalMs":200}),
    )
    .await?;
    let frame = time::timeout(Duration::from_secs(4), legacy.next())
        .await?
        .ok_or("metrics closed before reporting an input error")??;
    let Message::Text(response) = frame else {
        return Err("metrics did not report an input error".into());
    };
    let response: Value = serde_json::from_str(&response)?;
    assert_eq!(response["code"], "invalid_stream_request");
    assert!(field(&response, "message")?.contains("Invalid or oversized WebSocket frame"));
    closed(&mut legacy).await?;

    let ticket = gateway.ticket(&admin, "metrics").await?;
    let mut slow = gateway.connect(&ticket, "metrics", &gateway.origin).await?;
    http_rejected(
        gateway.connect(&ticket, "metrics", &gateway.origin).await,
        401,
    );
    send(
        &mut slow,
        json!({"type":"subscribe","request_id":"slow","scope":"global","interval_ms":"200"}),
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
        json!({"type":"subscribe","request_id":"active","scope":"global","interval_ms":"200"}),
    )
    .await?;
    let first = batch(&mut active).await?;
    send(&mut active, applied_metrics(&first)?).await?;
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
    gateway.ok(Method::PUT,"/auth/password",field(&login,"token")?,Some(json!({"old_password":"Initial viewer credential 123","new_password":"Changed viewer credential 456"}))).await?;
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
        json!({"type":"subscribe","request_id":"viewer","scope":"global"}),
    )
    .await?;
    let first = batch(&mut stream).await?;
    send(&mut stream, applied_metrics(&first)?).await?;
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
    assert_eq!(login["must_change_password"], true);
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_idle_stream_expiry_and_input_limits_cannot_keep_a_session_alive() -> TestResult {
    let mut gateway = GatewayProcess::start(8, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    for (request, reason) in [
        (
            json!({"type":"subscribe","requestId":"legacy","deviceIds":[1]}),
            "Invalid or oversized WebSocket frame",
        ),
        (
            json!({"type":"subscribe","request_id":"over-budget","device_ids":vec![1;129],"selection":{"kind":"all"}}),
            "Invalid device count",
        ),
    ] {
        let mut invalid = gateway
            .connect(
                &gateway.ticket(&admin, "monitor").await?,
                "monitor",
                &gateway.origin,
            )
            .await?;
        send(&mut invalid, request).await?;
        let response = time::timeout(Duration::from_secs(4), invalid.next())
            .await?
            .ok_or("monitor closed before reporting the input error")??;
        let Message::Text(response) = response else {
            return Err("monitor did not report a text input error".into());
        };
        let response: Value = serde_json::from_str(&response)?;
        assert_eq!(response["type"], "error");
        assert_eq!(response["code"], "invalid_stream_request");
        assert!(field(&response, "message")?.contains(reason));
        closed(&mut invalid).await?;
    }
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
    time::sleep(Duration::from_secs(5)).await;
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
    fs::set_permissions(directory.path(), Permissions::from_mode(0o700))?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let config = directory.path().join("gateway.toml");
    fs::write(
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
    let mut gateway = GatewayProcess::new(directory, config, port, Duration::from_secs(2))?;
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
    let logs = fs::read_to_string(gateway.directory.path().join("gateway.log"))?;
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
        .get(format!("{}/health/ready", gateway.origin))
        .send()
        .await
        .is_err());
    gateway.child = None;
    let database = gateway.directory.path().join("data/ng-gateway.db");
    let canonical_database = database.canonicalize()?;
    assert!(canonical_database.starts_with(gateway.directory.path().canonicalize()?));
    let original_database = database.metadata()?;
    assert!(original_database.is_file() && original_database.len() > 0);
    let marker = gateway
        .directory
        .path()
        .join("data/ng-gateway.db.identity/installation.json");
    let original_installation = fs::read(&marker)?;
    assert!(!original_installation.is_empty());
    fs::rename(
        gateway.directory.path().join("gateway.log"),
        gateway.directory.path().join("gateway-failed-ui.log"),
    )?;
    let configuration = fs::read_to_string(&gateway.config)?;
    assert_eq!(configuration.matches("enabled = true").count(), 1);
    fs::write(
        &gateway.config,
        configuration.replacen("enabled = true", "enabled = false", 1),
    )?;
    gateway.spawn().await?;
    assert_eq!(database.canonicalize()?, canonical_database);
    #[cfg(unix)]
    {
        let reopened = database.metadata()?;
        assert_eq!(
            (reopened.dev(), reopened.ino()),
            (original_database.dev(), original_database.ino())
        );
    }
    assert_eq!(fs::read(marker)?, original_installation);
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test]
async fn real_original_startup_deadline_never_publishes_ready() -> TestResult {
    let directory = TempDir::new()?;
    #[cfg(unix)]
    fs::set_permissions(directory.path(), Permissions::from_mode(0o700))?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let config = directory.path().join("gateway.toml");
    fs::write(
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
    let mut gateway = GatewayProcess::new(directory, config, port, Duration::from_secs(2))?;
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
    let logs = fs::read_to_string(gateway.directory.path().join("gateway.log"))?;
    assert!(
        status.code() == Some(Expired::Startup.exit_code()) || logs.contains("Deadline"),
        "original startup deadline was lost: {status}"
    );
    assert!(!logs.contains("All process service owners activated"));
    assert!(gateway
        .client
        .get(format!("{}/health/ready", gateway.origin))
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
    let head = format!("POST /api/control/operations HTTP/1.1\r\nHost: localhost\r\nX-Gateway-Contract: boot\r\nAuthorization: Bearer {admin}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{");
    AsyncWriteExt::write_all(&mut stream, head.as_bytes()).await?;
    let mut response = Vec::new();
    time::timeout(
        Duration::from_secs(3),
        AsyncReadExt::read_to_end(&mut stream, &mut response),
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
    let configuration = fs::read_to_string(&gateway.config)?;
    assert!(configuration.contains("workers = 2"));
    fs::write(
        &gateway.config,
        configuration.replace("workers = 2", "workers = 1"),
    )?;
    let tools = gateway.directory.path().join("native-tools");
    fs::create_dir(&tools)?;
    let program = tools.join("networksetup");
    fs::write(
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
    fs::set_permissions(&program, Permissions::from_mode(0o700))?;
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
        let deadline = Instant::now() + Duration::from_secs(10);
        let pid = loop {
            if let Ok(text) = fs::read_to_string(&entered) {
                if let Ok(pid) = text.parse::<u32>() {
                    break pid;
                }
            }
            if Instant::now() >= deadline {
                return Err("ordinary native read did not publish its child identity".into());
            }
            time::sleep(Duration::from_millis(10)).await;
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
                .get(format!("{}/health/ready", gateway.origin))
                .timeout(Duration::from_secs(2))
                .send()
                .await;
            // Release before any assertion so a failed pre-fix diagnostic cannot strand its tool.
            fs::write(tools.join("release"), b"ready")?;
            assert_eq!(pending.await??.status(), StatusCode::OK);
            assert_eq!(
                health?.status(),
                StatusCode::OK,
                "the only HTTP worker was blocked"
            );
            fs::remove_file(tools.join("release"))?;
            fs::remove_file(tools.join("entered"))?;
            fs::remove_file(tools.join("ended"))?;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reject_duplicate_role_codes() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let alpha = json!({"name":"Original role A","code":"FD002_ROLE_ALPHA","type":1});
    let beta = json!({"name":"Original role B","code":"FD002_ROLE_BETA","type":1});
    let (anonymous, _) = gateway
        .request(Method::POST, "/role", None, Some(alpha.clone()))
        .await?;
    assert_eq!(anonymous, StatusCode::UNAUTHORIZED);

    let admin = gateway.bootstrap().await?;
    assert_eq!(
        gateway
            .ok(Method::POST, "/role", &admin, Some(alpha.clone()))
            .await?,
        true
    );
    assert_eq!(
        gateway
            .ok(Method::POST, "/role", &admin, Some(beta))
            .await?,
        true
    );
    let page_a = "/role/page?code=FD002_ROLE_ALPHA";
    let page_b = "/role/page?code=FD002_ROLE_BETA";
    let first_a = gateway.ok(Method::GET, page_a, &admin, None).await?;
    let first_b = gateway.ok(Method::GET, page_b, &admin, None).await?;
    assert_eq!(first_a["total"], "1");
    assert_eq!(first_b["total"], "1");
    let a_id = first_a["records"][0]["id"]
        .as_i64()
        .ok_or("persisted original role A is missing")?;
    let b_id = first_b["records"][0]["id"]
        .as_i64()
        .ok_or("persisted original role B is missing")?;

    assert_eq!(
        gateway
            .ok(
                Method::PUT,
                "/role",
                &admin,
                Some(json!({"id":a_id,"name":"Updated role A","code":"FD002_ROLE_ALPHA","type":1})),
            )
            .await?,
        true
    );
    let rejects = [
        (Method::POST, alpha),
        (
            Method::PUT,
            json!({"id":b_id,"name":"Must not persist","code":"FD002_ROLE_ALPHA","type":1}),
        ),
    ];
    for (method, candidate) in rejects {
        let (status, error) = gateway
            .request(method, "/role", Some(&admin), Some(candidate))
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            error,
            json!({"error":"Bad Request","message":"BadRequest: `duplicate entity for code`"})
        );
    }
    let after_a = gateway.ok(Method::GET, page_a, &admin, None).await?;
    let after_b = gateway.ok(Method::GET, page_b, &admin, None).await?;
    assert_eq!(after_a["total"], "1");
    assert_eq!(after_b["total"], "1");
    assert_eq!(after_a["records"][0]["id"], a_id);
    assert_eq!(after_a["records"][0]["name"], "Updated role A");
    assert_eq!(after_b["records"][0]["id"], b_id);
    assert_eq!(after_b["records"][0]["name"], "Original role B");
    let viewer_name = "role-duplicate-viewer";
    let initial_password = "Initial role test credential 123";
    let password = "Changed role test credential 456";
    gateway
        .ok(
            Method::POST,
            "/user",
            &admin,
            Some(json!({
                "username": viewer_name, "password": initial_password, "nickname": "Role observer"
            })),
        )
        .await?;
    let users = gateway.ok(Method::GET, "/user/list", &admin, None).await?;
    let viewer_id = users
        .as_array()
        .ok_or("user list is missing")?
        .iter()
        .find(|row| row["username"] == viewer_name)
        .and_then(|row| row["id"].as_i64())
        .ok_or("role observer is missing")?;
    gateway
        .ok(
            Method::PUT,
            &format!("/user/{viewer_id}/roles"),
            &admin,
            Some(json!([a_id])),
        )
        .await?;
    let login = gateway
        .login(viewer_name, initial_password, Uuid::new_v4())
        .await?;
    gateway
        .ok(
            Method::PUT,
            "/auth/password",
            field(&login, "token")?,
            Some(json!({
                "old_password": initial_password, "new_password": password
            })),
        )
        .await?;
    let login = gateway.login(viewer_name, password, Uuid::new_v4()).await?;
    let viewer = field(&login, "token")?;
    for (method, conflict) in [
        (
            Method::POST,
            json!({"name":"Unprivileged create","code":"FD002_ROLE_ALPHA","type":1}),
        ),
        (
            Method::PUT,
            json!({"id":b_id,"name":"Unprivileged update","code":"FD002_ROLE_ALPHA","type":1}),
        ),
    ] {
        let (status, _) = gateway
            .request(method, "/role", Some(viewer), Some(conflict))
            .await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    let built_in = gateway
        .ok(Method::GET, "/role/page?code=SYSTEM_ADMIN", &admin, None)
        .await?;
    let built_in_id = built_in["records"][0]["id"]
        .as_i64()
        .ok_or("persisted built-in role is missing")?;
    let missing_id = i64::from(i32::MAX);
    for (id, expected_without_duplicate) in [
        (built_in_id, StatusCode::FORBIDDEN),
        (missing_id, StatusCode::BAD_REQUEST),
    ] {
        let (status, error) = gateway
            .request(
                Method::PUT,
                "/role",
                Some(&admin),
                Some(json!({"id":id,"name":"Must not persist","code":"FD002_ROLE_ALPHA","type":1})),
            )
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            error,
            json!({"error":"Bad Request","message":"BadRequest: `duplicate entity for code`"})
        );
        let (status, error) = gateway
            .request(
                Method::PUT,
                "/role",
                Some(&admin),
                Some(
                    json!({"id":id,"name":"Must not persist","code":"FD002_ROLE_UNUSED","type":1}),
                ),
            )
            .await?;
        assert_eq!(status, expected_without_duplicate);
        if id == missing_id {
            assert_eq!(
                error,
                json!({"error":"Bad Request","message":"BadRequest: `Invalid authentication request`"})
            );
        }
    }

    assert_eq!(
        gateway
            .ok(
                Method::PUT,
                "/role/change-status",
                &admin,
                Some(json!({"id":b_id,"status":1}))
            )
            .await?,
        true
    );
    let (status, error) = gateway
        .request(
            Method::POST,
            "/role",
            Some(&admin),
            Some(json!({"name":"Must not persist","code":"FD002_ROLE_BETA","type":1})),
        )
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error,
        json!({"error":"Bad Request","message":"BadRequest: `duplicate entity for code`"})
    );
    let disabled = gateway.ok(Method::GET, page_b, &admin, None).await?;
    assert_eq!(disabled["total"], "1");
    assert_eq!(disabled["records"][0]["id"], b_id);
    assert_eq!(disabled["records"][0]["status"], 1);
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}
