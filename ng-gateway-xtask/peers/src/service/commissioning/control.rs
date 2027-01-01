//! Concurrent governed intents only for the private cadence fixture. Neither
//! a remote endpoint nor an operation body can be provided to this command.
use super::{api, clock, identity, post, Host, Prepared};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::sleep;
use uuid::Uuid;

const CONTROL: &str = "/api/control/operations";
const KEY: &str = "p_0_0_1";

pub(super) async fn choose(
    host: &Host,
    root: &str,
    source: Uuid,
    version: u32,
) -> AnyhowResult<()> {
    let response=post(host,&format!("{root}/selections"),json!({
        "expected_draft_rev":version.to_string(),"source_id":source,"ordinals":[1],"intent":"add",
        "choice":{"device_ref":"rtu_0","access_mode":2,
                  "write_binding":{"ioa":65001,"typeId":49,"controlMode":"direct"},
                  "feedback":[{"point_key":KEY,"expected":{"kind":"written"},"require_change":true,"basis":"source_good",
                               "stable_ms":0,"timeout_ms":3000}]}
    })).await?;
    let expected = (version + 1).to_string();
    ensure!(
        response["draft_rev"].as_str() == Some(expected.as_str()),
        "Control choice did not advance the local fixture"
    );
    Ok(())
}

pub(super) struct Station<'a> {
    host: &'a Host,
    channel: i32,
    device: i32,
    target: i32,
}

impl<'a> Station<'a> {
    /// Called only after the verifier's private SQLite handle has independently
    /// checked the configured station, local endpoint and writable coordinate.
    pub(super) async fn prepare(
        host: &'a Host,
        installed: &Prepared,
        target: i32,
        port: u16,
    ) -> AnyhowResult<Self> {
        let authority = Uuid::new_v4();
        let created = post(
            host,
            "/api/control/authorities",
            json!({
                "authorityId":authority,"label":"Owned non-actuating laboratory station"
            }),
        )
        .await?;
        post(
            host,
            &format!("/api/control/authorities/{authority}/verify"),
            json!({
                "expectedRevision":created["revision"],"reason":"Single private synthetic station",
                "evidence":{"port":port,"channel":installed.channel}
            }),
        )
        .await?;
        let path = format!("/api/control/routes/{}", installed.device);
        let route = api(host
            .auth(host.web.put(format!("{}{path}", host.origin)))
            .json(&json!({
                "authorityId":authority,"channelId":installed.channel,"expectedRevision":null,
                "routeSnapshot":{"ca":100,"ioa":65001,"port":port},"reason":"Owned scaled setpoint"
            })))
        .await?;
        post(
            host,
            &format!("{path}/verify"),
            json!({
                "expectedRevision":route["revision"],"reason":"Verified local fixture identity",
                "evidence":{"port":port,"ca":100,"ioa":65001,"point":target}
            }),
        )
        .await?;
        Ok(Self {
            host,
            channel: installed.channel,
            device: installed.device,
            target,
        })
    }

    /// Receipts are timed at this independent HTTP client. A protocol terminal
    /// and a fresh feedback sample have separate clocks and predicates.
    async fn measure(&self, turn: u32, period: u64, origin: u64) -> AnyhowResult<Value> {
        let due = origin + u64::from(turn) * period + period / 2;
        sleep(Duration::from_nanos(due.saturating_sub(clock()))).await;
        let command = Uuid::new_v4();
        let before = (turn * 127) % 32749;
        let requested = ((turn + 1) * 127) % 32749;
        let start = clock();
        let response=post(self.host,CONTROL,json!({
            "operation":"point_write","expected_channel_id":self.channel,"expected_device_id":self.device,
            "target_id":self.target,"expected_configuration_revision":"1","input":requested,
            "idempotency_key":command,"timeout_ms":3000
        })).await?;
        let issued = clock();
        let operation = identity(&response, "operation_id")?;
        let path = format!("{CONTROL}/{operation}");
        let mut success = None;
        let mut polls = 0;
        loop {
            let record = api(self.host.get(&path)).await?;
            let seen = clock();
            polls += 1;
            let receipt = &record["operation"];
            ensure!(
                identity(receipt, "operation_id")? == operation
                    && identity(receipt, "idempotency_key")? == command
                    && receipt["channel_id"] == self.channel
                    && receipt["device_id"] == self.device
                    && receipt["configuration_revision"] == "1",
                "Wrong durable control target"
            );
            let terminal = receipt["completion_fingerprint"].as_str();
            if let Some(proof) = terminal {
                ensure!(
                    receipt["state"] == "protocolSucceeded" && !proof.is_empty(),
                    "Control {turn} failed: {}",
                    receipt["state"]
                );
                let success = *success.get_or_insert(seen);
                let evidence = &record["feedback"][0];
                if evidence["verdict"] == "satisfied" {
                    let baseline = &evidence["baseline"]["sample"];
                    let observed = &evidence["observation"]["reading"]["sample"];
                    ensure!(
                        record["feedback"].as_array().is_some_and(|r| r.len() == 1)
                            && evidence["observation"]["reason"]
                                == "new_matching_production_observation"
                            && baseline["pointId"] == self.target
                            && observed["pointId"] == self.target
                            && baseline["pointKey"] == KEY
                            && observed["pointKey"] == KEY
                            && baseline["value"] == before
                            && observed["value"] == requested
                            && observed["sourceQuality"]["validity"] == "good",
                        "Control {turn} did not bind the expected baseline and production sample"
                    );
                    return Ok(
                        json!({"turn":turn,"due_ns":due,"start_ns":start,"issued_ns":issued,
                        "terminal_ns":success,"feedback_ns":seen,"polls":polls,"before":before,
                        "input":requested,"operation":operation,"idempotency":command,"fingerprint":proof}),
                    );
                }
                ensure!(
                    matches!(evidence["verdict"].as_str(), Some("waiting" | "pending")),
                    "Control {turn} has invalid feedback: {}",
                    evidence["verdict"]
                );
            }
            ensure!(
                seen < due + 3_100_000_000 && polls < 200,
                "Control {turn} has no terminal evidence"
            );
            let next = due + period / 2;
            let wait = if success.is_some() {
                next.saturating_sub(seen).min(period)
            } else {
                0
            };
            sleep(Duration::from_nanos(wait.max(2_000_000))).await;
        }
    }

    pub(super) async fn run(&self, origin: u64, period_ms: u32) -> AnyhowResult<Value> {
        let period = u64::from(period_ms) * 1_000_000;
        let mut results = Vec::with_capacity(200);
        for turn in 5000 / period_ms..25000 / period_ms - 1 {
            results.push(
                self.measure(turn, period, origin)
                    .await
                    .with_context(|| format!("Local command on turn {turn}"))?,
            );
        }
        Ok(
            json!({"channel":self.channel,"device":self.device,"target":self.target,"records":results}),
        )
    }
}
