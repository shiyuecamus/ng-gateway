//! The live ExtensionStore limit and file-backed journal share one authorized edit.

use super::{field, GatewayProcess, TestResult};
use ng_gateway_test_support::peer;
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::{os::unix::fs::MetadataExt, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time,
};
use uuid::Uuid;

const QUOTAS: &str = "/system/resource-quotas";
const CATALOG: &str = "/system/resource-quotas/catalog";
const PREVIEWS: &str = "/system/resource-quotas/previews";
const CHANGES: &str = "/system/resource-quotas/changes";
const VIEWER: &str = "quota_journal_observer";
const INITIAL: &str = "Initial quota observer credential 123";
const CURRENT: &str = "Current quota observer credential 456";

impl GatewayProcess {
    async fn quota_files(&self) -> TestResult<Value> {
        let root = self.directory.path();
        let database = root.join("data/ng-gateway.db").symlink_metadata()?;
        assert_eq!(self.config, root.join("gateway.toml"));
        let source = self.config.symlink_metadata()?;
        let request = serde_json::to_vec(&json!({
            "database":{"device":database.dev(),"inode":database.ino()},
            "source":{"device":source.dev(),"inode":source.ino()},
        }))?;
        let mut child = Command::new(peer::executable()?)
            .arg("quota-journal")
            .current_dir(root)
            .env_clear()
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut response = Vec::new();
        let mut diagnostic = Vec::new();
        let observation = time::timeout(Duration::from_secs(5), async {
            let mut input = child.stdin.take().ok_or("Missing quota request pipe")?;
            input.write_all(&request).await?;
            drop(input);
            let mut out = child
                .stdout
                .take()
                .ok_or("Missing quota response pipe")?
                .take(65_537);
            let mut err = child
                .stderr
                .take()
                .ok_or("Missing quota diagnostic pipe")?
                .take(4097);
            let (status, _, _) = tokio::try_join!(
                child.wait(),
                out.read_to_end(&mut response),
                err.read_to_end(&mut diagnostic)
            )?;
            TestResult::Ok(status)
        })
        .await;
        let status = match observation
            .map_err(|e| -> Box<dyn std::error::Error> {
                format!("Quota journal deadline: {e}").into()
            })
            .and_then(|result| result)
        {
            Ok(status) => status,
            Err(error) => {
                if child.try_wait()?.is_none() {
                    child.kill().await?;
                }
                return Err(error);
            }
        };
        if !status.success() || !diagnostic.is_empty() || response.len() > 65_536 {
            return Err(format!(
                "Reading the owned SQLite journal failed ({status}): {}",
                String::from_utf8_lossy(&diagnostic)
            )
            .into());
        }
        Ok(serde_json::from_slice(&response)?)
    }

    async fn quota_viewer(&self, admin: &str) -> TestResult<String> {
        self.ok(
            Method::POST,
            "/user",
            admin,
            Some(json!({"username": VIEWER, "password": INITIAL, "nickname": "Quota observer"})),
        )
        .await?;
        let bootstrap = self.login(VIEWER, INITIAL, Uuid::new_v4()).await?;
        self.ok(
            Method::PUT,
            "/auth/password",
            field(&bootstrap, "token")?,
            Some(json!({"old_password": INITIAL, "new_password": CURRENT})),
        )
        .await?;
        let login = self.login(VIEWER, CURRENT, Uuid::new_v4()).await?;
        assert_eq!(login["must_change_password"], false);
        let token = field(&login, "token")?;
        let user = self.ok(Method::GET, "/user/userinfo", token, None).await?;
        assert_eq!(user["username"], VIEWER);
        Ok(token.into())
    }

    async fn extension_quota(&self, admin: &str) -> TestResult<Value> {
        let view = self.ok(Method::GET, QUOTAS, admin, None).await?;
        Ok(view["extensionStore"].clone())
    }
}

fn pending_field(catalog: &Value) -> TestResult<&Value> {
    catalog["fields"]
        .as_array()
        .and_then(|fields| fields.iter().find(|field| field["key"] == "max_pending"))
        .ok_or_else(|| "ExtensionStore max_pending is missing from the actual catalog".into())
}

/// Observe both actual startup quota aliases through the installed Web route.
#[tokio::test]
async fn web_quota_keeps_owners() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    assert_eq!(
        gateway.request(Method::GET, QUOTAS, None, None).await?.0,
        StatusCode::UNAUTHORIZED
    );

    let first = gateway.ok(Method::GET, QUOTAS, &admin, None).await?;
    let second = gateway.ok(Method::GET, QUOTAS, &admin, None).await?;
    let ingress = field(&first["httpIngress"], "ownerId")?.parse::<Uuid>()?;
    let management = field(&first["quotaManagement"], "ownerId")?.parse::<Uuid>()?;
    assert!(!ingress.is_nil() && !management.is_nil());
    assert_ne!(ingress, management);
    for key in ["httpIngress", "quotaManagement"] {
        assert_eq!(first[key]["ownerId"], second[key]["ownerId"]);
        assert_eq!(first[key]["policyRevision"], "1");
        assert_eq!(second[key]["policyRevision"], "1");
        assert_eq!(second[key]["accepting"], true);
    }
    assert_eq!(first["httpIngress"]["jsonBodyTimeoutMs"], "15000");

    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receipt_survives_gateway_restart() -> TestResult {
    let mut gateway = GatewayProcess::start(3600, 15000, 128).await?;
    let admin = gateway.bootstrap().await?;
    let viewer = gateway.quota_viewer(&admin).await?;
    let actor = gateway
        .ok(Method::GET, "/user/userinfo", &admin, None)
        .await?;
    let catalog = gateway.ok(Method::GET, CATALOG, &admin, None).await?;
    let before = gateway.extension_quota(&admin).await?;
    let empty = gateway.quota_files().await?;
    assert_eq!(empty["rows"], json!([]), "fresh installed journal");
    assert_eq!(empty["sourceHash"], catalog["sourceHash"]);
    assert_eq!(catalog["canConfigure"], true);
    assert_eq!(catalog["writerAvailability"], "AVAILABLE");
    assert_eq!(pending_field(&catalog)?["desired"], "128");
    assert_eq!(before["pending"]["limit"], "128");
    assert_eq!(before["accepting"], true);

    let request_id = Uuid::new_v4();
    let edit = json!({
        "expectedSourceHash": field(&catalog, "sourceHash")?,
        "expectedOwnerId": field(&before, "ownerId")?,
        "expectedPolicyRevision": field(&before, "policyRevision")?,
        "patch": {"max_pending": "129"},
    });
    let request = json!({"requestId": request_id, "edit": edit});
    let (denied, _) = gateway
        .request(Method::POST, CHANGES, Some(&viewer), Some(request.clone()))
        .await?;
    assert_eq!(denied, StatusCode::FORBIDDEN);
    assert_eq!(
        gateway.quota_files().await?,
        empty,
        "denied edit made durable changes"
    );

    let preview = gateway
        .ok(Method::POST, PREVIEWS, &admin, Some(edit.clone()))
        .await?;
    assert_eq!(
        preview["delta"],
        json!([{
            "key": "max_pending", "configured": "128", "effective": "128", "desired": "129",
            "effectMode": "HOT_ADMISSION",
        }])
    );
    assert_eq!(preview["running"]["ownerId"], before["ownerId"]);
    assert_eq!(
        preview["running"]["policyRevision"],
        before["policyRevision"]
    );
    assert_eq!(preview["wouldDrain"], false);
    assert_eq!(preview["requiresProcessRestart"], false);
    assert_eq!(
        gateway.quota_files().await?,
        empty,
        "preview made durable changes"
    );

    let receipt = gateway
        .ok(Method::POST, CHANGES, &admin, Some(request.clone()))
        .await?;
    let operation = field(&receipt, "operationId")?.parse::<Uuid>()?;
    assert!(!operation.is_nil());
    assert_eq!(receipt["phase"], "APPLIED");
    assert_eq!(receipt["sourceBefore"], empty["sourceHash"]);
    assert_ne!(receipt["sourceAfter"], receipt["sourceBefore"]);
    assert_eq!(receipt["patch"]["max_pending"], "129");
    let revision = field(&before, "policyRevision")?.parse::<u64>()? + 1;
    assert_eq!(
        receipt["applied"],
        json!({
            "ownerId": before["ownerId"],
            "policyRevision": revision.to_string(),
        })
    );
    let effective = gateway.extension_quota(&admin).await?;
    assert_eq!(effective["ownerId"], receipt["applied"]["ownerId"]);
    assert_eq!(
        effective["policyRevision"],
        receipt["applied"]["policyRevision"]
    );
    assert_eq!(effective["pending"]["limit"], "129");

    let applied = gateway.quota_files().await?;
    assert_eq!(applied["sourceHash"], receipt["sourceAfter"]);
    let rows = applied["rows"]
        .as_array()
        .ok_or("missing physical journal results")?;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["operation_id"], operation.to_string());
    assert_eq!(row["actor_id"], actor["id"]);
    assert_eq!(row["request_id"], request_id.to_string());
    assert_eq!(row["phase"], 3);
    assert_eq!(row["applied_owner"], receipt["applied"]["ownerId"]);
    assert_eq!(
        row["applied_revision"],
        receipt["applied"]["policyRevision"]
    );
    for (column, wire) in [
        ("created_at_ms", "createdAtMs"),
        ("updated_at_ms", "updatedAtMs"),
    ] {
        assert_eq!(
            row[column]
                .as_i64()
                .ok_or("missing journal time")?
                .to_string(),
            field(&receipt, wire)?
        );
    }
    let intent: Value = serde_json::from_str(field(row, "intent")?)?;
    assert_eq!(intent["resource"], "extension_store");
    assert_eq!(intent["source_after"], applied["sourceHash"]);
    assert_eq!(intent["previous"]["max_pending"], 128);
    assert_eq!(intent["desired"]["max_pending"], 129);
    assert_eq!(intent["edit"]["expectedSourceHash"], empty["sourceHash"]);
    assert_eq!(intent["edit"]["expectedOwnerId"], before["ownerId"]);
    assert_eq!(
        intent["edit"]["expectedPolicyRevision"],
        before["policyRevision"]
    );
    assert_eq!(intent["edit"]["patch"], receipt["patch"]);

    let by_id = format!("{CHANGES}/{operation}");
    let by_request = format!("{CHANGES}/by-request/{request_id}");
    assert_eq!(
        gateway.ok(Method::GET, &by_id, &admin, None).await?,
        receipt
    );
    assert_eq!(
        gateway.ok(Method::GET, &by_request, &admin, None).await?,
        receipt
    );
    assert_eq!(
        gateway
            .ok(Method::POST, CHANGES, &admin, Some(request.clone()))
            .await?,
        receipt
    );
    let mut conflict = request.clone();
    conflict["edit"]["patch"]["max_pending"] = json!("130");
    let (status, rejection) = gateway
        .request(Method::POST, CHANGES, Some(&admin), Some(conflict))
        .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        rejection,
        json!({
            "error": "Conflict",
        "message": "Conflict: `The idempotency key belongs to a different quota edit`",
        })
    );
    assert_eq!(
        gateway.quota_files().await?,
        applied,
        "replay or conflict rewrote durable state"
    );

    gateway.stop().await?;
    assert_eq!(
        gateway.quota_files().await?,
        applied,
        "shutdown changed the journal or file"
    );
    gateway.spawn().await?;
    let login = gateway
        .login(
            "system_admin",
            "Independent acceptance credential 123",
            Uuid::new_v4(),
        )
        .await?;
    let admin = field(&login, "token")?;
    let reopened = gateway.extension_quota(admin).await?;
    assert_ne!(reopened["ownerId"], before["ownerId"]);
    assert_eq!(reopened["pending"]["limit"], "129");
    let catalog = gateway.ok(Method::GET, CATALOG, admin, None).await?;
    assert_eq!(catalog["sourceHash"], applied["sourceHash"]);
    let field = pending_field(&catalog)?;
    assert_eq!(field["source"], "file");
    assert_eq!(field["persisted"], "129");
    assert_eq!(field["desired"], "129");
    assert_eq!(gateway.ok(Method::GET, &by_id, admin, None).await?, receipt);
    assert_eq!(
        gateway.ok(Method::GET, &by_request, admin, None).await?,
        receipt
    );
    assert_eq!(
        gateway
            .ok(Method::POST, CHANGES, admin, Some(request))
            .await?,
        receipt
    );
    assert_eq!(
        gateway.quota_files().await?,
        applied,
        "reopen changed historical receipt"
    );
    gateway.stop().await?;
    gateway.completed = true;
    Ok(())
}
