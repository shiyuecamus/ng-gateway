//! The delivery pair has one ordinary and one deliberately delayed route
//! subscribed to the very same first device. Both routes exist on both sides.
use super::{accounting, api, clock, id, json_response, post, Artifact, Host, Prepared};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio::time::{sleep, timeout_at, Instant as TokioInstant};
use uuid::Uuid;

/// These destinations are installed once. An unavailable sample must never
/// move a trial to a replacement actor or count as an empty queue.
#[derive(Serialize)]
pub(super) struct Subscriber {
    pub(super) app: i32,
    device: i32,
    client: String,
    port: u16,
    queue_owner: Uuid,
    initial_unavailable: u8,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueIdentity<'a> {
    app_id: i32,
    configuration_revision: &'a str,
    owner_id: Uuid,
    accepting: bool,
    connected: bool,
}

pub(super) struct Reading {
    pub(super) body: Value,
    pub(super) unavailable: u8,
    owner: Uuid,
}

impl Reading {
    fn decode(
        app: i32,
        status: u16,
        mut envelope: Value,
        unavailable: u8,
    ) -> AnyhowResult<Option<Self>> {
        ensure!(
            status == 200 && envelope["code"] == 0,
            "Application {app} queue endpoint refused HTTP {status}"
        );
        let body = envelope
            .get_mut("data")
            .context("Missing queue payload field")?
            .take();
        if body.is_null() {
            return Ok(None);
        }
        let saved = QueueIdentity::deserialize(&body)?;
        ensure!(
            saved.app_id == app
                && saved.configuration_revision == "1"
                && !saved.owner_id.is_nil()
                && saved.accepting
                && saved.connected,
            "Inactive or unrelated queue for application {app}"
        );
        let owner = saved.owner_id;
        Ok(Some(Self {
            body,
            unavailable,
            owner,
        }))
    }

    /// The gateway's ledger uses try_lock. Retry only an explicit absence
    /// from this exact GET, without resubmitting work or extending the drain.
    async fn read(host: &Host, app: i32) -> AnyhowResult<Self> {
        let path = format!("/api/system/resource-quotas/apps/{app}/delivery-queue");
        for (attempt, delay) in [0, 5, 10, 20, 40].into_iter().enumerate() {
            if delay > 0 {
                sleep(Duration::from_millis(delay)).await;
            }
            let response = host
                .get(&path)
                .send()
                .await
                .map_err(|error| error.without_url())?;
            let (status, envelope) = json_response(response).await?;
            if let Some(sample) = Self::decode(app, status, envelope, u8::try_from(attempt)?)? {
                return Ok(sample);
            }
        }
        anyhow::bail!("Application {app} queue was unavailable in five consecutive reads")
    }
}

impl Subscriber {
    pub(super) async fn sample(&self, host: &Host) -> AnyhowResult<Reading> {
        let snapshot = Reading::read(host, self.app).await?;
        ensure!(
            snapshot.owner == self.queue_owner,
            "Queue owner changed for application {}",
            self.app
        );
        Ok(snapshot)
    }
}

#[derive(Deserialize)]
struct Pending {
    progress: Progress,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    has_pending_work: bool,
}

#[derive(Deserialize)]
struct DrainPoll {
    queues: [Pending; 2],
    queue_unavailable: [u8; 2],
}

impl DrainPoll {
    fn idle(&self) -> bool {
        self.queue_unavailable == [0, 0]
            && self.queues.iter().all(|row| !row.progress.has_pending_work)
    }
}

/// Source, acquisition drain and five process samples keep their fixed windows.
/// Only two consecutive, directly observed idle polls prove quiescence.
pub(super) async fn drain(
    host: &Host,
    subscribers: &[Subscriber; 2],
    acquisition_end_ns: u64,
) -> AnyhowResult<Value> {
    let now = TokioInstant::now();
    let elapsed = clock()
        .checked_sub(acquisition_end_ns)
        .context("Reversed acquisition clock")?;
    let remaining = Duration::from_secs(30)
        .checked_sub(Duration::from_nanos(elapsed))
        .context("MQTT retirement window already expired")?;
    let deadline = now + remaining;
    let mut previous = None;
    let mut idle = false;
    let mut unavailable = Vec::new();
    loop {
        let current = timeout_at(deadline, async {
            sleep(Duration::from_millis(200)).await;
            accounting(host, Some(subscribers)).await
        }).await.with_context(|| format!("Missing consecutive idle queue readings after {} polls, unavailable={unavailable:?}",unavailable.len()))??;
        let poll = DrainPoll::deserialize(&current)?;
        // A ready future can win a timeout race. Check the actual sample end.
        ensure!(
            current["end"]
                .as_u64()
                .and_then(|end| end.checked_sub(acquisition_end_ns))
                .is_some_and(|ns| ns <= 30_000_000_000),
            "MQTT retirement sample outside the original 30 second window"
        );
        unavailable.push(poll.queue_unavailable);
        let drained = poll.idle();
        if drained && idle {
            return Ok(
                json!({"acquisition_end_ns":acquisition_end_ns,"polls":unavailable.len(),"unavailable":unavailable,"prior":previous,"terminal":current}),
            );
        }
        idle = drained;
        previous = Some(current);
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Routes {
    ports: [u16; 2],
    client_prefix: String,
    plugin_sha256: String,
}

impl Routes {
    pub(super) async fn install(
        self,
        host: &Host,
        first: &Prepared,
    ) -> AnyhowResult<[Subscriber; 2]> {
        ensure!(
            self.ports[0] != self.ports[1]
                && !self.ports.contains(&0)
                && self
                    .client_prefix
                    .strip_prefix("foundation")
                    .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())),
            "Unexpected station subscriber"
        );
        let plugin = super::install(host, Artifact::ThingsBoard, &self.plugin_sha256).await?;
        let mut samples = Vec::new();
        for (index, port) in self.ports.iter().enumerate() {
            let name = format!("{}-{index}", self.client_prefix);
            post(host,"/api/northward-app",json!({
                "pluginId":plugin,"name":name,
                "config":{
                    "connection":{"mode":"none","client_id":name,"host":"127.0.0.1","port":port},
                    "communication":{"qos":1,"clean_session":true,"max_payload_bytes":61440}
                },
                "queuePolicy":{"latestCapacity":4096,"latestMaxBytes":8388608,
                    "deliveryMaxInFlight":if index==0{16}else{2},
                    "deliveryMaxPayloadBytes":65536,"deliveryTimeoutMs":10000,"deliveryRetryMs":1000},
                "retryPolicy":{}
            })).await.with_context(||format!("Install delivery lane {index}"))?;
            let apps = api(host.get("/api/northward-app/list"))
                .await
                .context("Observe installed MQTT destinations")?;
            let row = apps
                .as_array()
                .and_then(|a| a.iter().find(|v| v["name"] == name))
                .context("No provisioning identity")?;
            let app = id(row, "id")?;
            post(
                host,
                "/api/northward-sub",
                json!({
                    "app_id":app,"all_devices":false,"device_ids":[first.device],"priority":0
                }),
            )
            .await?;
            samples.push((name, *port, app));
        }
        let start = Instant::now();
        loop {
            let apps = api(host.get("/api/northward-app/list"))
                .await
                .context("Observe installed MQTT destinations")?;
            if apps.as_array().is_some_and(|list| {
                list.len() == 2
                    && list.iter().all(|app| {
                        app["connection_state"]["phase"] == "Connected"
                            && app["desired_revision"] == "1"
                            && samples.iter().any(|(name, _, id)| {
                                app["id"] == *id && app["name"] == name.as_str()
                            })
                    })
            }) {
                let mut registered = Vec::with_capacity(2);
                for (client, port, app) in samples {
                    let initial = Reading::read(host, app).await?;
                    registered.push(Subscriber {
                        app,
                        device: first.device,
                        client,
                        port,
                        queue_owner: initial.owner,
                        initial_unavailable: initial.unavailable,
                    });
                }
                let bound: [Subscriber; 2] = registered
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("Expected two queue owners"))?;
                ensure!(
                    bound[0].queue_owner != bound[1].queue_owner && bound[0].app != bound[1].app,
                    "Shared MQTT queue owner"
                );
                return Ok(bound);
            }
            ensure!(
                start.elapsed() < Duration::from_secs(20),
                "Private subscribers were not ready"
            );
            sleep(Duration::from_millis(25)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_null_is_transient_and_it_cannot_certify_idle() -> AnyhowResult<()> {
        let reply = |body| json!({"code":0,"data":body});
        assert!(Reading::decode(7, 200, reply(Value::Null), 0)?.is_none());
        assert!(Reading::decode(7, 200, json!({"code":0}), 0).is_err());
        assert!(Reading::decode(7, 503, reply(Value::Null), 0).is_err());
        assert!(Reading::decode(7, 200, json!({"code":4,"data":null}), 0).is_err());
        let owner = Uuid::new_v4();
        let value = json!({"appId":7,"ownerId":owner,"configurationRevision":"1","accepting":true,
            "connected":true,"progress":{"hasPendingWork":false}});
        let current =
            Reading::decode(7, 200, reply(value.clone()), 1)?.context("Missing measured queue")?;
        assert_eq!(current.owner, owner);
        assert_eq!(current.unavailable, 1);
        for (key, invalid) in [
            ("ownerId", json!(Uuid::nil())),
            ("appId", json!(8)),
            ("configurationRevision", json!("2")),
            ("connected", json!(false)),
            ("accepting", json!(false)),
        ] {
            let mut bad = value.clone();
            bad[key] = invalid;
            assert!(Reading::decode(7, 200, reply(bad), 0).is_err());
        }
        let mut sampled = json!({"queues":[value,value],"queue_unavailable":[0,0]});
        assert!(DrainPoll::deserialize(&sampled)?.idle());
        sampled["queue_unavailable"][0] = json!(1);
        assert!(!DrainPoll::deserialize(&sampled)?.idle());
        sampled["queue_unavailable"][0] = json!(0);
        sampled["queues"][1]["progress"]["hasPendingWork"] = json!(true);
        assert!(!DrainPoll::deserialize(&sampled)?.idle());
        sampled["queues"][1] = Value::Null;
        assert!(DrainPoll::deserialize(&sampled).is_err());
        Ok(())
    }
}
