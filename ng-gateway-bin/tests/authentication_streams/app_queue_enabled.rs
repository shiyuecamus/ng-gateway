//! An enabled app applies its exact quota receipt through the real Gateway.

use super::{field, GatewayProcess, TestResult};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{northward::model::QueuePolicy, retry::RetryPolicy, sdk::SDK_VERSION};
use opcua_client::ClientBuilder;
use opcua_types::{ContextOwned, MessageSecurityMode};
use reqwest::{header::CONTENT_TYPE, Method, StatusCode};
use serde_json::{json, Value};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{Error as IoError, Read},
    net::TcpListener,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

const IMAGE: &str = "NG_PHASE01_APP_QUEUE_OPCUA_IMAGE";
const IMAGE_SHA: &str = "NG_PHASE01_APP_QUEUE_OPCUA_SHA256";
const PROOF: &str = "NG_PHASE01_APP_QUEUE_ENABLED_PROOF";
const PLUGIN: &str = "opcua-server";
const APPLICATION_URI: &str = "urn:ng-gateway:phase01:enabled-queue";
const OPERATOR: &str = "scoped_queue_operator";
const ROLE: &str = "SCOPED_QUEUE_OPERATOR";
const INITIAL: &str = "Initial isolated queue operator 123";
const CURRENT: &str = "Current isolated queue operator 456";

/// Read the exact installed identity from the native plugin production API.
async fn install_plugin(gateway: &GatewayProcess, admin: &str, image: &Path) -> TestResult<i32> {
    let filename = image
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("invalid image filename")?;
    let mut file = File::open(image)?;
    let size = file.metadata()?.len();
    let maximum = 128 * 1024 * 1024;
    assert!(
        (1..=maximum).contains(&size),
        "fixture image exceeds native upload policy"
    );
    let boundary = format!("gateway-fixture-{}", Uuid::new_v4());
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    let tail = format!("\r\n--{boundary}--\r\n");
    let written = file.by_ref().take(size + 1).read_to_end(&mut body)?;
    assert_eq!(u64::try_from(written)?, size);
    body.extend_from_slice(tail.as_bytes());
    let reply = gateway
        .client
        .post(format!("{}/api/plugin/install", gateway.origin))
        .header("X-Gateway-Contract", "boot")
        .header("Origin", &gateway.origin)
        .header(
            CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .bearer_auth(admin)
        .body(body)
        .send()
        .await?;
    assert_eq!(
        reply.status(),
        StatusCode::OK,
        "owned native install failed"
    );
    assert_eq!(reply.json::<Value>().await?["data"], true);
    let plugins = gateway.ok(Method::GET, "/plugin/list", admin, None).await?;
    let checksum = env::var(IMAGE_SHA)?;
    let mut matches = plugins
        .as_array()
        .ok_or("missing plugin list")?
        .iter()
        .filter(|entry| entry["pluginType"] == PLUGIN && entry["checksum"] == checksum);
    let installed = matches
        .next()
        .ok_or("same-image active plugin was not registered")?;
    assert!(matches.next().is_none());
    assert_eq!(installed["sdkVersion"], SDK_VERSION);
    Ok(i32::try_from(
        installed["id"].as_i64().ok_or("missing plugin ID")?,
    )?)
}

/// Grant only the original app queue scopes to a separate real session.
async fn queue_operator(gateway: &GatewayProcess, admin: &str) -> TestResult<(i64, String)> {
    gateway
        .ok(
            Method::POST,
            "/role",
            admin,
            Some(json!({
                "name":"Scoped queue operator", "code":ROLE, "type":1
            })),
        )
        .await?;
    gateway
        .ok(
            Method::POST,
            "/user",
            admin,
            Some(json!({
                "username":OPERATOR, "password":INITIAL, "nickname":"Scoped queue operator"
            })),
        )
        .await?;
    let roles = gateway.ok(Method::GET, "/role/list", admin, None).await?;
    let users = gateway.ok(Method::GET, "/user/list", admin, None).await?;
    let role = fixture_id(&roles, "code", ROLE)?;
    let actor = fixture_id(&users, "username", OPERATOR)?;
    gateway
        .ok(
            Method::PUT,
            &format!("/user/{actor}/roles"),
            admin,
            Some(json!([role])),
        )
        .await?;
    let scopes = [
        "resource-quota:read",
        "resource-quota:configure",
        "resource-quota:apply-scope",
        "northward-app:read",
        "northward-app:write",
    ]
    .map(|resource| json!({"kind":"scope", "resource":resource, "operation":"access"}));
    gateway
        .ok(
            Method::PUT,
            &format!("/role/{role}/permissions"),
            admin,
            Some(json!(scopes)),
        )
        .await?;
    let initial = gateway.login(OPERATOR, INITIAL, Uuid::new_v4()).await?;
    gateway
        .ok(
            Method::PUT,
            "/auth/password",
            field(&initial, "token")?,
            Some(json!({
                "old_password": INITIAL, "new_password": CURRENT
            })),
        )
        .await?;
    let authorised = gateway.login(OPERATOR, CURRENT, Uuid::new_v4()).await?;
    Ok((actor, field(&authorised, "token")?.into()))
}

fn fixture_id(rows: &Value, field: &str, expected: &str) -> TestResult<i64> {
    rows.as_array()
        .ok_or("missing fixture rows")?
        .iter()
        .find(|row| row[field] == expected)
        .and_then(|row| row["id"].as_i64())
        .ok_or_else(|| "fixture identity is missing".into())
}

/// Consult the actual live actor projection until its independently connected state is visible.
async fn live_queue(gateway: &GatewayProcess, scope: &str, token: &str) -> TestResult<Value> {
    timeout(Duration::from_secs(10), async {
        loop {
            let sample = gateway.ok(Method::GET, scope, token, None).await?;
            if sample["accepting"] == true && sample["connected"] == true {
                return Ok(sample);
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await?
}

/// Confirm the owned local listener through an independent OPC UA GetEndpoints conversation.
async fn discover(endpoint: &str, pki: &Path) -> TestResult {
    let layout = ByteBudget::control_bytes()?;
    let total = layout
        .checked_add(ContextOwned::DEFAULT_ALLOCATION_BYTES)
        .ok_or("test peer budget overflow")?;
    let client = ClientBuilder::new(pki, ByteBudget::try_new(total)?)
        .application_name("Independent app queue discovery")
        .application_uri("urn:ng-gateway:phase01:queue-observer")
        .product_uri("urn:ng-gateway:phase01:queue-observer")
        .create_sample_keypair(false)
        .trust_server_certs(false)
        .verify_server_certs(true)
        .session_retry_limit(0)
        .client()
        .map_err(|errors| IoError::other(format!("Discovery client: {errors:?}")))?;
    let endpoints = timeout(
        Duration::from_secs(10),
        client.get_server_endpoints_from_url(endpoint),
    )
    .await??;
    assert!(endpoints.iter().any(|item| {
        item.endpoint_url == endpoint
            && item.server.application_uri == APPLICATION_URI
            && item.security_mode == MessageSecurityMode::SignAndEncrypt
    }));
    Ok(())
}

/// Apply a scoped CAS through the original authorisation, journal, actor and receipt routes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the same-source OPC UA Server image and a private qualification directory"]
async fn enabled_quota_replaces_actor() -> TestResult {
    exercise_enabled_queue(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the same-source OPC UA Server image and a private qualification directory"]
async fn reopen_enabled_queue() -> TestResult {
    exercise_enabled_queue(true).await
}

async fn exercise_enabled_queue(reopen: bool) -> TestResult {
    let image = PathBuf::from(env::var_os(IMAGE).ok_or("missing same-source OPC UA image")?);
    let proof_dir = PathBuf::from(env::var_os(PROOF).ok_or("missing private result directory")?);
    assert!(image.is_absolute() && image.canonicalize()? == image && image.is_file());
    assert!(
        proof_dir.is_absolute()
            && proof_dir.canonicalize()? == proof_dir
            && proof_dir.is_dir()
            && fs::read_dir(&proof_dir)?.next().is_none()
    );

    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let pid = gateway.child.as_ref().ok_or("missing fixture child")?.id();
    let admin = gateway.bootstrap().await?;
    let db_path = gateway.directory.path().join("data/ng-gateway.db");
    let original_db = fs::metadata(&db_path)?;
    let plugin_id = install_plugin(&gateway, &admin, &image).await?;
    let (actor, operator) = queue_operator(&gateway, &admin).await?;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?.to_string();
    let endpoint = format!("opc.tcp://{address}/");
    let peer = TempDir::new_in(gateway.directory.path())?;
    let policy = QueuePolicy::default();
    let app_name = format!("Enabled quota witness {}", Uuid::new_v4());
    drop(listener);
    gateway
        .ok(
            Method::POST,
            "/northward-app",
            &admin,
            Some(json!({
                "pluginId": plugin_id,
                "name": app_name,
                "config": {
                    "bind_addr": address,
                    "advertised_endpoints": [endpoint],
                    "application_uri": APPLICATION_URI,
                    "product_uri": "urn:ng-gateway:phase01",
                    "namespace_uri": "urn:ng-gateway:phase01:enabled-queue:points",
                    "allow_no_security_endpoint": true
                },
                "retryPolicy": RetryPolicy::default(),
                "queuePolicy": policy
            })),
        )
        .await?;
    let apps = gateway
        .ok(Method::GET, "/northward-app/list", &admin, None)
        .await?;
    let app_id = fixture_id(&apps, "name", &app_name)?;
    let app = apps
        .as_array()
        .ok_or("missing app list")?
        .iter()
        .find(|entry| entry["id"] == app_id)
        .ok_or("missing enabled app")?;
    assert_eq!(app["plugin_type"], PLUGIN);
    assert_eq!(app["status"], 0);
    assert_eq!(app["configuration_state"], "active");

    let scope = format!("/system/resource-quotas/apps/{app_id}/delivery-queue");
    let catalog = format!("{scope}/catalog");
    let previews = format!("{scope}/previews");
    let changes = format!("{scope}/changes");
    let before = gateway.ok(Method::GET, &catalog, &operator, None).await?;
    let revision = field(&before, "desiredRevision")?;
    assert_eq!(before["configurationState"], "active");
    assert_eq!(before["appliedRevision"], revision);
    assert_eq!(before["canPreview"], true);
    assert_eq!(before["canChange"], true);

    let old_queue = live_queue(&gateway, &scope, &operator).await?;
    let old_owner = Uuid::parse_str(field(&old_queue, "ownerId")?)?;
    assert!(!old_owner.is_nil());
    assert_eq!(old_queue["configurationRevision"], revision);
    assert_eq!(
        old_queue["retention"]["latestSlots"]["limit"],
        policy.latest_capacity.to_string()
    );
    discover(&endpoint, peer.path()).await?;

    let request_id = Uuid::new_v4();
    let desired = policy
        .latest_capacity
        .checked_add(1)
        .ok_or("fixture limit overflow")?
        .to_string();
    let next_revision = revision
        .parse::<u64>()?
        .checked_add(1)
        .ok_or("fixture revision overflow")?
        .to_string();
    let edit = json!({"expected_revision": revision, "patch": {"latest_capacity": desired}});
    let preview = gateway
        .ok(Method::POST, &previews, &operator, Some(edit.clone()))
        .await?;
    assert_eq!(preview["effect"], "RESTART_SCOPE");
    assert_eq!(preview["expectedRevision"], revision);
    assert_eq!(preview["runtime"]["ownerId"], old_owner.to_string());
    assert_eq!(preview["desired"]["latestCapacity"], desired);
    assert_eq!(
        gateway.ok(Method::GET, &catalog, &operator, None).await?,
        before
    );

    let request = json!({"request_id":request_id, "edit":edit});
    let response = gateway
        .ok(Method::POST, &changes, &operator, Some(request.clone()))
        .await?;
    let receipt = &response["receipt"];
    let operation = field(receipt, "operation_id")?.parse::<Uuid>()?;
    assert!(!operation.is_nil());
    assert_eq!(receipt["request_id"], request_id.to_string());
    assert_eq!(receipt["app_id"], app_id);
    assert_eq!(receipt["phase"], "APPLIED");
    assert_eq!(receipt["desired_revision"], next_revision);
    assert_eq!(receipt["edit"], edit_with_defaults(&request["edit"]));

    let new_queue = live_queue(&gateway, &scope, &operator).await?;
    let new_owner = Uuid::parse_str(field(&new_queue, "ownerId")?)?;
    assert!(!new_owner.is_nil());
    assert_ne!(new_owner, old_owner);
    assert_eq!(new_queue["configurationRevision"], next_revision);
    assert_eq!(new_queue["retention"]["latestSlots"]["limit"], desired);
    assert_eq!(receipt["applied_owner_id"], new_owner.to_string());
    assert_eq!(
        response["running"],
        json!({"owner_id":new_owner,"policy_revision":next_revision})
    );
    discover(&endpoint, peer.path()).await?;

    let applied = gateway.ok(Method::GET, &catalog, &operator, None).await?;
    assert_eq!(applied["configurationState"], "active");
    assert_eq!(applied["desiredRevision"], next_revision);
    assert_eq!(applied["appliedRevision"], next_revision);
    assert_eq!(applied["configured"]["latestCapacity"], desired);
    let by_request = format!("{changes}/by-request/{request_id}");
    let by_operation = format!("{changes}/{operation}");
    assert_eq!(
        gateway
            .ok(Method::GET, &by_request, &operator, None)
            .await?,
        response
    );
    assert_eq!(
        gateway
            .ok(Method::GET, &by_operation, &operator, None)
            .await?,
        response
    );

    // The administrator is authorised for the route and remains outside this actor's receipt scope.
    assert_eq!(
        gateway.ok(Method::GET, &catalog, &admin, None).await?["desiredRevision"],
        next_revision
    );
    assert_eq!(
        gateway.ok(Method::GET, &by_request, &admin, None).await?,
        Value::Null
    );
    assert_eq!(
        gateway
            .request(Method::GET, &by_operation, Some(&admin), None)
            .await?
            .0,
        StatusCode::NOT_FOUND
    );

    assert_eq!(
        gateway
            .ok(Method::POST, &changes, &operator, Some(request.clone()))
            .await?,
        response
    );
    let stale_id = Uuid::new_v4();
    let stale = json!({"request_id":stale_id,"edit":edit});
    assert_eq!(
        gateway
            .request(Method::POST, &changes, Some(&operator), Some(stale))
            .await?
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        gateway
            .ok(
                Method::GET,
                &format!("{changes}/by-request/{stale_id}"),
                &operator,
                None
            )
            .await?,
        Value::Null
    );

    let replay_queue = live_queue(&gateway, &scope, &operator).await?;
    assert_eq!(replay_queue["ownerId"], new_owner.to_string());
    assert_eq!(replay_queue["configurationRevision"], next_revision);
    assert_eq!(replay_queue["retention"]["latestSlots"]["limit"], desired);
    assert_eq!(
        gateway
            .child
            .as_ref()
            .ok_or("lost original fixture child")?
            .id(),
        pid
    );
    let db = fs::metadata(&db_path)?;
    assert_eq!((db.dev(), db.ino()), (original_db.dev(), original_db.ino()));
    gateway.stop().await?;
    let restart = if reopen {
        let stopped_db = fs::metadata(&db_path)?;
        assert_eq!((stopped_db.dev(), stopped_db.ino()), (db.dev(), db.ino()));
        gateway.spawn().await?;
        let reopened_pid = gateway.child.as_ref().ok_or("missing reopened child")?.id();
        assert_ne!(pid, reopened_pid);
        let reopened_db = fs::metadata(&db_path)?;
        assert_eq!((reopened_db.dev(), reopened_db.ino()), (db.dev(), db.ino()));

        let login = gateway.login(OPERATOR, CURRENT, Uuid::new_v4()).await?;
        let reopened_operator = field(&login, "token")?;
        let identity = gateway
            .ok(Method::GET, "/user/userinfo", reopened_operator, None)
            .await?;
        assert_eq!(identity["id"], actor);
        assert_eq!(identity["username"], OPERATOR);

        let reopened_queue = live_queue(&gateway, &scope, reopened_operator).await?;
        let reopened_owner = Uuid::parse_str(field(&reopened_queue, "ownerId")?)?;
        assert!(!reopened_owner.is_nil());
        assert_ne!(reopened_owner, old_owner);
        assert_ne!(reopened_owner, new_owner);
        assert_eq!(reopened_queue["configurationRevision"], next_revision);
        assert_eq!(reopened_queue["retention"]["latestSlots"]["limit"], desired);
        discover(&endpoint, peer.path()).await?;

        let reopened_catalog = gateway
            .ok(Method::GET, &catalog, reopened_operator, None)
            .await?;
        assert_eq!(reopened_catalog, applied);
        // The receipt keeps its original issuing owner. The live projection uses the reopened actor.
        let expected = json!({
            "receipt": receipt,
            "running": {"owner_id": reopened_owner, "policy_revision": next_revision}
        });
        let found_by_request = gateway
            .ok(Method::GET, &by_request, reopened_operator, None)
            .await?;
        assert_eq!(found_by_request, expected);
        let found_by_operation = gateway
            .ok(Method::GET, &by_operation, reopened_operator, None)
            .await?;
        assert_eq!(found_by_operation, expected);
        let repeated = gateway
            .ok(Method::POST, &changes, reopened_operator, Some(request))
            .await?;
        assert_eq!(repeated, expected);
        let replayed_queue = live_queue(&gateway, &scope, reopened_operator).await?;
        assert_eq!(replayed_queue["ownerId"], reopened_owner.to_string());
        assert_eq!(replayed_queue["configurationRevision"], next_revision);
        assert_eq!(replayed_queue["retention"]["latestSlots"]["limit"], desired);
        assert_eq!(
            gateway
                .ok(Method::GET, &catalog, reopened_operator, None)
                .await?,
            reopened_catalog
        );
        assert_eq!(
            gateway.child.as_ref().ok_or("lost reopened child")?.id(),
            reopened_pid
        );
        gateway.stop().await?;
        let final_db = fs::metadata(&db_path)?;
        assert_eq!((final_db.dev(), final_db.ino()), (db.dev(), db.ino()));

        Some(json!({
            "gateway_pid": reopened_pid,
            "gateway_exit": 0,
            "sqlite_after_first_exit": {"device": stopped_db.dev(), "inode": stopped_db.ino()},
            "sqlite_after_reopen": {"device": reopened_db.dev(), "inode": reopened_db.ino()},
            "sqlite_after_second_exit": {"device": final_db.dev(), "inode": final_db.ino()},
            "actor_id": actor,
            "independent_discovery": true,
            "catalog": reopened_catalog,
            "live_queue": reopened_queue,
            "by_request": found_by_request,
            "by_operation": found_by_operation,
            "same_key_replay": repeated,
            "queue_after_replay": replayed_queue
        }))
    } else {
        None
    };

    let proof_file = if reopen {
        "reopened-enabled-queue.json"
    } else {
        "enabled-queue.json"
    };
    let output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(proof_dir.join(proof_file))?;
    let mut proof = json!({
            "gateway_pid":pid,
            "gateway_binary":env!("CARGO_BIN_EXE_ng-gateway-bin"),
            "gateway_exit":0,
            "sqlite": {"device":db.dev(),"inode":db.ino(),"process_restart_performed":false},
            "plugin": {"id":plugin_id,"kind":PLUGIN,"uploaded_sha256":env::var(IMAGE_SHA)?},
            "endpoint":endpoint,
            "two_independent_discoveries":true,
            "scoped_actor_id":actor,
            "app_id":app_id,
            "before":{"owner_id":old_owner,"revision":revision,"snapshot":old_queue},
            "preview":preview,
            "after":{"owner_id":new_owner,"revision":next_revision,"snapshot":new_queue},
            "receipt":response,
            "reads":{"scoped_original_request":200,"scoped_original_operation":200,
                "administrator_request":200,"administrator_operation":404},
            "replay":{"same_receipt":true,"owner_id":new_owner,"snapshot":replay_queue},
            "stale_cas":{"status":409,"receipt":null}
    });
    if let Some(restart) = restart {
        proof["sqlite"]["process_restart_performed"] = true.into();
        proof["restart"] = restart;
    }
    serde_json::to_writer_pretty(output, &proof)?;
    gateway.completed = true;
    Ok(())
}

/// Readback materialises the original optional fields in the wire projection.
fn edit_with_defaults(request: &Value) -> Value {
    let mut patch = json!({
        "capacity":null, "drop_policy":null, "block_duration":null, "buffer_enabled":null,
        "buffer_capacity":null, "buffer_expire_ms":null, "latest_capacity":null,
        "latest_max_bytes":null, "delivery_max_in_flight":null,
        "delivery_max_payload_bytes":null,"delivery_timeout_ms":null,"delivery_retry_ms":null,
        "reply_capacity":null,"reply_max_bytes":null,"reply_max_in_flight":null
    });
    patch["latest_capacity"] = request["patch"]["latest_capacity"].clone();
    json!({"expected_revision":request["expected_revision"],"patch":patch})
}
