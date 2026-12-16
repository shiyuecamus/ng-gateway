//! Exercise the same public driver and plugin on a clean host and after a real restart.
use super::{
    api::Destination,
    api::{module, number, one, Api},
};
use crate::{
    sdk::qualification::Delivery,
    verify::{
        broker::{Session, SDK_SAMPLE},
        evidence::read_json,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    os::unix::fs::MetadataExt,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Identities established before the first host exits.
pub(super) struct Installed {
    pub(super) device: u64,
    pub(super) inode: u64,
    pub(super) point: Value,
    input: Value,
    channel: Value,
    plugin: Value,
    write: Value,
    pub(super) operation: Value,
    driver: Value,
    initial: Delivery,
    changed: Delivery,
}

impl Api<'_> {
    fn database(&self) -> AnyhowResult<(u64, u64)> {
        match self.destination {
            Destination::Host => {
                let file = self.work.join("data/ng-gateway.db");
                let meta = file.symlink_metadata()?;
                ensure!(
                    meta.is_file() && file.canonicalize()? == file,
                    "Redirected host database"
                );
                Ok((meta.dev(), meta.ino()))
            }
            Destination::Linux { host, .. } => host.database(),
        }
    }

    /// Read the queue through the same authenticated public resource API used by the UI.
    fn queue(&self, app: i64) -> AnyhowResult<(Uuid, u64, u64)> {
        let path = format!("/system/resource-quotas/apps/{app}/delivery-queue");
        let start = Instant::now();
        loop {
            let row = self.get(&path)?;
            ensure!(row["appId"] == app, "Wrong application delivery queue");
            if row["connected"] == true && row["accepting"] == true {
                let owner = Uuid::parse_str(
                    row["ownerId"]
                        .as_str()
                        .context("Missing delivery queue owner")?,
                )?;
                let quantity = |amount: &Value| -> AnyhowResult<u64> {
                    let s = amount.as_str().context("Missing delivery quantity")?;
                    let n = s.parse::<u64>()?;
                    ensure!(n.to_string() == s, "Noncanonical delivery quantity");
                    Ok(n)
                };
                return Ok((
                    owner,
                    quantity(&row["configurationRevision"])?,
                    quantity(&row["progress"]["completions"]["brokerAcknowledged"])?,
                ));
            }
            ensure!(
                start.elapsed() < Duration::from_secs(10),
                "No active SDK delivery queue"
            );
            thread::sleep(Duration::from_millis(120));
        }
    }

    fn receive(&self, broker: &Session<'_>, app: i64, expected: u16) -> AnyhowResult<Delivery> {
        let (owner, revision, before) = self.queue(app)?;
        let messages = broker.sample(self.run, self.destination.topic())?;
        let matched = messages
            .iter()
            .filter_map(|m| m.get("Telemetry")?.get("values")?.as_array())
            .flatten()
            .filter(|m| m["pointKey"] == self.destination.key() && m["value"] == expected)
            .count() as u64;
        ensure!(
            matched > 0,
            "Independent subscriber missed value {expected}"
        );
        let start = Instant::now();
        let after = loop {
            let (live, current, progress) = self.queue(app)?;
            ensure!(
                owner == live && revision == current && progress >= before,
                "SDK delivery queue changed during observation"
            );
            if progress - before >= SDK_SAMPLE {
                break progress;
            }
            ensure!(
                start.elapsed() < Duration::from_secs(5),
                "No matching progress on the SDK producer"
            );
            thread::sleep(Duration::from_millis(100));
        };
        Ok(Delivery {
            app,
            owner,
            revision,
            before,
            after,
            matched,
            value: expected,
            subscription_sha256: hex::encode(Sha256::digest(serde_json::to_vec(&messages)?)),
        })
    }

    pub(super) fn rotate(&self, password: &str) -> AnyhowResult<()> {
        let bootstrap: Value = read_json(
            &self
                .work
                .join("data/ng-gateway.db.identity/bootstrap-admin.json"),
        )?;
        let initial_password = bootstrap["password"]
            .as_str()
            .context("Missing disposable bootstrap password")?;
        self.login(initial_password)?;
        self.call(
            "PUT",
            "/auth/password",
            json!({"old_password":initial_password,"new_password":password}),
        )?;
        self.login(password)
    }

    pub(super) fn install(
        &self,
        port: u16,
        hashes: &[String; 2],
        broker: &Session<'_>,
    ) -> AnyhowResult<Installed> {
        for role in ["driver", "plugin"] {
            ensure!(
                !self
                    .call("POST", &format!("/{role}/probe"), self.destination.upload())?
                    .is_null(),
                "No {role} probe"
            );
            ensure!(
                self.call(
                    "POST",
                    &format!("/{role}/install"),
                    self.destination.upload()
                )? == true,
                "Failed to install public {role}"
            );
        }
        ensure!(
            self.http("POST", "/api/driver/install", self.destination.upload())?
                .0
                == 409,
            "Duplicate external driver was accepted"
        );
        let plugin = module(
            &self.get("/plugin/list")?,
            "pluginType",
            "foundation-reference-mqtt",
        )?;
        let driver = module(
            &self.get("/driver/list")?,
            "driverType",
            "foundation-reference-modbus",
        )?;
        ensure!(
            driver["checksum"] == hashes[0] && plugin["checksum"] == hashes[1],
            "Installed external modules differ from selected libraries"
        );
        let references = format!("/driver/referenced/{}", number(&driver["id"])?);
        ensure!(
            self.get(&references)? == false,
            "Unconfigured SDK driver is already referenced"
        );
        let proxy = self.destination.proxy();
        self.call(
            "POST",
            "/channel",
            json!({"name":"sdk-registry-sample","driver_id":driver["id"],"status":1,
            "collection_type":1,"report_type":1,"period":500,"connection_policy":{
            "connect_timeout_ms":"1000","read_timeout_ms":"1000","write_timeout_ms":"1000"},
            "driver_config":{"endpoint":format!("{proxy}:{port}")}}),
        )?;
        ensure!(
            self.get(&references)? == true,
            "Application did not reference the installed driver"
        );
        let channel = one(&self.get("/channel/list")?)?["id"].clone();
        let channel_id = number(&channel)?;
        self.call(
            "POST",
            "/device",
            json!({"channel_id":channel,"device_name":"sdk-independent-register",
            "device_type":"reference","driver_config":{"unit":1}}),
        )?;
        let device = one(&self.get(&format!("/channel/{channel_id}/sub-devices"))?)?["id"].clone();
        let device_id = number(&device)?;
        let mut input = json!({"device_id":device,"name":"Staged SDK value","key":self.destination.key(),"type":1,
            "data_type":4,"access_mode":2,"unit":"kPa","min_value":-13.25,"max_value":1024.5,"transform_data_type":null,
            "transform_scale":null,"transform_offset":null,"transform_negate":false,"driver_config":{"address":11}});
        if matches!(self.destination, Destination::Linux { .. }) {
            for key in ["unit", "min_value", "max_value"] {
                input[key] = Value::Null;
            }
        }
        let mut invalid = input.clone();
        invalid["minValue"] = json!(13);
        ensure!(
            self.http("POST", "/api/point", invalid)?.0 == 400
                && self.get("/point/list")? == json!([]),
            "Malformed point was accepted"
        );
        ensure!(
            self.call("POST", "/point", input.clone())? == true,
            "Cannot install staged point"
        );
        let point = self.point(&input)?;
        self.call("POST","/northward-app",json!({"pluginId":plugin["id"],"name":"staged-sdk-mqtt","description":"Independent SDK MQTT",
            "config":{"endpoint":format!("{proxy}:{}",broker.address.port()),"topic":self.destination.topic()},"retryPolicy":{},"queuePolicy":{"latestCapacity":20,
            "latestMaxBytes":1048576,"deliveryMaxInFlight":2,"replyMaxInFlight":1,"deliveryMaxPayloadBytes":16384,
            "deliveryTimeoutMs":3000,"deliveryRetryMs":500}}))?;
        let app = one(&self.get("/northward-app/list")?)?["id"].clone();
        self.call(
            "POST",
            "/northward-sub",
            json!({"app_id":app,"all_devices":true,"device_ids":null,"priority":0}),
        )?;
        self.call(
            "PUT",
            "/channel/change-status",
            json!({"id":channel,"status":0}),
        )?;
        let initial = self.receive(broker, number(&app)?, 11)?;
        ensure!(
            one(&self.get("/point/list")?)? == &point,
            "Activated point changed"
        );
        let detail = self.get(&format!("/channel/detail/{channel_id}"))?;
        let active = &detail["configuration"];
        ensure!(
            !active["applied_revision"].is_null()
                && active["desired_revision"] == active["applied_revision"]
                && active["state"] == "active",
            "The installed channel is not active"
        );
        let authority = Uuid::new_v4();
        let coords = json!({"host":proxy,"port":port,"unitId":1});
        let created = self.call(
            "POST",
            "/control/authorities",
            json!({"authorityId":authority,
            "label":"Independent Modbus register"}),
        )?;
        self.call("POST",&format!("/control/authorities/{authority}/verify"),
            json!({"expectedRevision":created["revision"],"reason":"The peer owns this disposable register","evidence":coords}))?;
        let route=self.call("PUT",&format!("/control/routes/{device_id}"),json!({"authorityId":authority,
            "channelId":channel,"expectedRevision":null,"reason":"Attach the typed native route","routeSnapshot":coords}))?;
        self.call("POST",&format!("/control/routes/{device_id}/verify"),json!({"expectedRevision":route["revision"],
            "reason":"Verify the local unit and holding register","evidence":{"unitId":1,"register":11}}))?;
        let write = json!({"expectedChannelId":channel,"expectedDeviceId":device,"expectedConfigurationRevision":active["applied_revision"],
            "pointId":point["id"],"value":542,"timeoutMs":8000,"idempotencyKey":Uuid::new_v4()});
        let operation = self.call("POST", "/point/write", write.clone())?["operation_id"].clone();
        let operation_id = Uuid::parse_str(operation.as_str().context("No operation identity")?)?;
        let start = Instant::now();
        while self.get(&format!("/control/operations/{operation_id}"))?["operation"]["state"]
            != "serviceAccepted"
        {
            ensure!(
                start.elapsed() < Duration::from_secs(25),
                "No physical write echo"
            );
            thread::sleep(Duration::from_millis(120));
        }
        let changed = self.receive(broker, number(&app)?, 542)?;
        let (device, inode) = self.database()?;
        Ok(Installed {
            device,
            inode,
            point,
            input,
            channel,
            plugin,
            write,
            operation,
            driver,
            initial,
            changed,
        })
    }

    pub(super) fn replay(
        &self,
        installed: &Installed,
        broker: &Session<'_>,
    ) -> AnyhowResult<[Delivery; 3]> {
        ensure!(
            self.database()? == (installed.device, installed.inode),
            "Restart opened a different database"
        );
        ensure!(
            self.point(&installed.input)? == installed.point,
            "Registered point differed after restart"
        );
        let plugin = module(
            &self.get("/plugin/list")?,
            "pluginType",
            "foundation-reference-mqtt",
        )?;
        ensure!(
            plugin["id"] == installed.plugin["id"]
                && plugin["checksum"] == installed.plugin["checksum"],
            "Replaced plugin identity"
        );
        let driver = module(
            &self.get("/driver/list")?,
            "driverType",
            "foundation-reference-modbus",
        )?;
        ensure!(
            driver["id"] == installed.driver["id"]
                && driver["checksum"] == installed.driver["checksum"],
            "Replaced driver identity"
        );
        let app = number(&one(&self.get("/northward-app/list")?)?["id"])?;
        let recovered = self.receive(broker, app, 542)?;
        ensure!(
            self.call("POST", "/point/write", installed.write.clone())?["operation_id"]
                == installed.operation,
            "Replayed write created a new operation"
        );
        self.call(
            "PUT",
            "/channel/change-status",
            json!({"id":installed.channel,"status":1}),
        )?;
        let id = installed
            .operation
            .as_str()
            .context("Missing operation ID")?;
        ensure!(
            self.get(&format!("/control/operations/{id}"))?["operation"]["state"]
                == "serviceAccepted",
            "The original physical operation did not survive restart"
        );
        let readback = [
            installed.initial.clone(),
            installed.changed.clone(),
            recovered,
        ];
        Delivery::verify(&readback, readback.each_ref().map(|s| s.matched))?;
        Ok(readback)
    }

    pub(super) fn attributes(
        &self,
        installed: &Installed,
        broker: &Session<'_>,
    ) -> AnyhowResult<BTreeMap<&'static str, u16>> {
        let scopes = [("client", 12u16), ("shared", 13), ("server", 14)];
        for (scope, address) in scopes {
            let mut input = installed.input.clone();
            input["name"] = json!(format!("SDK {scope}"));
            input["key"] = json!(format!("scope-{scope}"));
            input["type"] = json!(0);
            input["driver_config"] =
                json!({"address":address,"scope":format!("{scope}_attribute")});
            ensure!(
                self.call("POST", "/point", input)? == true,
                "Missing {scope} attribute installation"
            );
        }
        self.call(
            "PUT",
            "/channel/change-status",
            json!({"id":installed.channel,"status":0}),
        )?;
        let mut received = BTreeMap::new();
        let start = Instant::now();
        while received.len() < scopes.len() {
            ensure!(
                start.elapsed() < Duration::from_secs(45),
                "Missing independent MQTT attribute scopes"
            );
            for message in broker.sample(self.run, self.destination.topic())? {
                for (scope, value) in scopes {
                    let key = format!("{scope}_attributes");
                    if let Some(values) = message["Attributes"][key].as_array() {
                        for entry in values {
                            if entry["pointKey"]
                                .as_str()
                                .is_some_and(|name| name.starts_with("scope-"))
                            {
                                ensure!(
                                    entry["pointKey"] == format!("scope-{scope}")
                                        && entry["value"] == value,
                                    "Mismatched attribute source"
                                );
                                received.insert(scope, value);
                            }
                        }
                    }
                }
            }
        }
        Ok(received)
    }
}
