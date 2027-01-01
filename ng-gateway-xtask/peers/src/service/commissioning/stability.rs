//! A single disposable Modbus channel driven exclusively by a verified local station.
//! A relay removes the TCP path once. The gateway and its applications stay up.
use super::{
    super::host::response,
    accounting, api, clock,
    delivery::{self, Routes, Subscriber},
    id, identity, install, post, publish, Artifact, Goal, Host, Installation, Prepared,
};
use crate::storage::request;
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::Write,
    net::Ipv4Addr,
    path::Path,
    str,
    time::Duration,
};
use tokio::{
    io::copy_bidirectional,
    net::{TcpSocket, TcpStream},
    runtime::Builder,
    task::JoinHandle,
    time::{self, sleep, Instant},
};
use uuid::Uuid;

const QUOTAS: &str = "/api/system/resource-quotas";
const OPERATIONS: &str = "/api/control/operations";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    owner: String,
    device: u64,
    inode: u64,
    station: u16,
    seconds: u64,
    driver: String,
    routes: Routes,
}

/// No requests are generated or changed here. Dropping the only pipe also
/// closes any accepted stream before we reopen this same listener.
struct Link {
    port: u16,
    worker: JoinHandle<AnyhowResult<()>>,
}

impl Link {
    fn open(port: u16, upstream: u16) -> AnyhowResult<Self> {
        let socket = TcpSocket::new_v4()?;
        socket.set_reuseaddr(true)?;
        socket.bind((Ipv4Addr::LOCALHOST, port).into())?;
        let listener = socket.listen(2)?;
        let port = listener.local_addr()?.port();
        let worker = tokio::spawn(async move {
            loop {
                let (mut client, addr) = listener.accept().await?;
                ensure!(addr.ip().is_loopback(), "Unexpected field connection");
                let mut server = TcpStream::connect((Ipv4Addr::LOCALHOST, upstream)).await?;
                copy_bidirectional(&mut client, &mut server).await?;
            }
        });
        Ok(Self { port, worker })
    }

    async fn stop(mut self) -> AnyhowResult<()> {
        self.worker.abort();
        match (&mut self.worker).await {
            Err(err) if err.is_cancelled() => Ok(()),
            Err(err) => Err(err.into()),
            Ok(ended) => ended.and_then(|_| anyhow::bail!("Relay exited before retirement")),
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

/// The terminal state event and the immutable driver-completion event have
/// different schemas. Both must describe the very same accepted register.
fn accepted_write(record: &Value, issued: Uuid) -> AnyhowResult<()> {
    let fingerprint = record["operation"]["completion_fingerprint"]
        .as_str()
        .filter(|f| !f.is_empty())
        .context("No completion identity")?;
    let events = record["events"].as_array().context("No control journal")?;
    let mut accepted = events.iter().filter(|r| r["state"] == "serviceAccepted");
    let transition = accepted.next().context("Missing acceptance")?;
    let completion = accepted.next().context("Missing driver completion")?;
    ensure!(
        accepted.next().is_none()
            && identity(transition, "operation_id")? == issued
            && identity(completion, "operation_id")? == issued
            && transition["completion_fingerprint"].is_null()
            && completion["completion_fingerprint"] == fingerprint,
        "Conflicting control journal"
    );
    let outcome = &completion["evidence"]["driverCompletion"];
    let expected = json!({"protocol":"modbus","acceptedRequests":1,"rejectedRequests":0,
        "indeterminateRequests":0,"notAttemptedRequests":0,"exception":null,
        "ordering":"encoded-request-prefix"});
    ensure!(
        outcome["kind"] == "serviceAccepted"
            && outcome["response"] == expected
            && transition["evidence"] == expected,
        "Unconfirmed register acknowledgement"
    );
    Ok(())
}

struct Station {
    installed: Prepared,
    revision: u64,
    signal: i32,
    setpoint: i32,
}

async fn change(
    host: &Host,
    station: Option<(i32, u64)>,
    method: Method,
    path: &str,
    body: Value,
    goal: Goal,
) -> AnyhowResult<(Uuid, i32)> {
    let expected = station.map_or_else(
        || "new".to_owned(),
        |(channel, rev)| format!("{channel}@{rev}"),
    );
    let url = format!(
        "{}{path}?request_id={}&expected={expected}",
        host.origin,
        Uuid::new_v4()
    );
    let call = host.web.request(method, url);
    let review = api(host.auth(call).json(&body))
        .await
        .with_context(|| format!("Review {path}"))?;
    let before = &review["channels"][0];
    let target = station.map_or(1, |(_, revision)| revision + 1).to_string();
    ensure!(
        before["target"] == target
            && match station {
                None => before.get("expected").is_some_and(Value::is_null),
                Some((channel, _)) =>
                    before["channel_id"] == channel
                        && before["expected"].as_str()
                            == expected.split_once('@').map(|(_, rev)| rev),
            },
        "The basis for {path} changed before review"
    );
    let (intent, receipt) = publish(host, &review, goal)
        .await
        .with_context(|| format!("Publish {path}"))?;
    let channel = id(&receipt["channels"][0], "channel_id")?;
    ensure!(
        station.is_none_or(|(current, _)| current == channel)
            && receipt["channels"][0]["applied"] == target,
        "Wrong installed revision for {path}"
    );
    Ok((intent, channel))
}

impl Station {
    async fn create(host: &Host, driver: i32, port: u16) -> AnyhowResult<Self> {
        let (_,channel)=change(host,None,Method::POST,"/api/channel",json!({
            "name":"Sustained register source","driver_id":driver,"collection_type":1,"status":1,
            "period":4000,"report_type":0,"connection_policy":{},
            "driver_config":{"connection":{"kind":"tcp","host":"127.0.0.1","port":port},
                "byteOrder":0,"wordOrder":0,"maxBatchRegisters":100,"maxGapRegisters":0}
        }),Goal::Disabled).await?;
        change(
            host,
            Some((channel, 1)),
            Method::POST,
            "/api/device",
            json!({
                "channel_id":channel,"device_name":"Continuity","device_type":"Local station",
                "driver_config":{"slaveId":1}
            }),
            Goal::Disabled,
        )
        .await?;
        let list = api(host.get(&format!("/api/channel/{channel}/sub-devices"))).await?;
        let device = id(&list[0], "id")?;
        let mut ids = [0; 2];
        let mut change_id = Uuid::nil();
        for (n, key) in ["counter", "setpoint"].into_iter().enumerate() {
            let (committed, _) = change(
                host,
                Some((channel, 2 + n as u64)),
                Method::POST,
                "/api/point",
                json!({
                    "device_id":device,"name":key,"key":key,"type":1,"data_type":4,
                    "access_mode":if n==0{0}else{2},"transform_negate":false,
                    "driver_config":{"functionCode":3,"address":n,"quantity":1}
                }),
                Goal::Disabled,
            )
            .await?;
            change_id = committed;
            let points = api(host.get("/api/point/list")).await?;
            let point = points
                .as_array()
                .and_then(|v| v.iter().find(|row| row["key"] == key))
                .context("Missing installed signal")?;
            ensure!(
                point["device_id"] == device && point["driver_config"]["address"] == n,
                "Changed station coordinate"
            );
            ids[n] = id(point, "id")?;
        }
        Ok(Self {
            installed: Prepared {
                channel,
                device,
                change: change_id,
                work: Value::Null,
            },
            revision: 4,
            signal: ids[0],
            setpoint: ids[1],
        })
    }

    async fn status(&mut self, host: &Host, enabled: bool) -> AnyhowResult<Uuid> {
        let channel = self.installed.channel;
        let (change, _) = change(
            host,
            Some((channel, self.revision)),
            Method::PUT,
            "/api/channel/change-status",
            json!({"id":channel,"status":u8::from(!enabled)}),
            if enabled {
                Goal::Active
            } else {
                Goal::Disabled
            },
        )
        .await?;
        self.revision += 1;
        Ok(change)
    }

    async fn authorize(&self, host: &Host, port: u16) -> AnyhowResult<()> {
        let authority = Uuid::new_v4();
        let created = post(
            host,
            "/api/control/authorities",
            json!({
                "authorityId":authority,"label":"Independent loopback registers"
            }),
        )
        .await?;
        let evidence = json!({"host":"127.0.0.1","port":port,"unitId":1,"register":1});
        post(host,&format!("/api/control/authorities/{authority}/verify"),
            json!({"expectedRevision":created["revision"],"reason":"Non-actuating station","evidence":evidence})).await?;
        let path = format!("/api/control/routes/{}", self.installed.device);
        let route = api(host
            .auth(host.web.put(format!("{}{path}", host.origin)))
            .json(&json!({
                "authorityId":authority,"channelId":self.installed.channel,"expectedRevision":null,
                "routeSnapshot":evidence,"reason":"Disposable physical route"
            })))
        .await?;
        post(
            host,
            &format!("{path}/verify"),
            json!({"expectedRevision":route["revision"],
            "reason":"Isolated unit 1 holding register 1","evidence":evidence}),
        )
        .await?;
        Ok(())
    }

    async fn control(&self, host: &Host, value: u16) -> AnyhowResult<Value> {
        let key = Uuid::new_v4();
        let command = json!({"operation":"point_write","target_id":self.setpoint,
            "expected_channel_id":self.installed.channel,"expected_device_id":self.installed.device,
            "expected_configuration_revision":self.revision.to_string(),
            "input":value,"idempotency_key":key,"timeout_ms":8000});
        let started = clock();
        let receipt = post(host, OPERATIONS, command.clone()).await?;
        let issued = identity(&receipt, "operation_id")?;
        let path = format!("{OPERATIONS}/{issued}");
        loop {
            let record = api(host.get(&path)).await?;
            let op = &record["operation"];
            if op["completion_fingerprint"].is_string() {
                // FC06 confirms the service echo. The independent physical write
                // and later production telemetry are verified separately.
                ensure!(
                    op["state"] == "serviceAccepted"
                        && identity(op, "operation_id")? == issued
                        && identity(op, "idempotency_key")? == key
                        && op["configuration_revision"]
                            == command["expected_configuration_revision"]
                        && op["device_id"] == self.installed.device
                        && op["channel_id"] == self.installed.channel,
                    "Unexpected control outcome for input {value}: {}",
                    op["state"]
                );
                accepted_write(&record, issued)?;
                let finished = clock();
                let repeated = post(host, OPERATIONS, command).await?;
                ensure!(
                    identity(&repeated, "operation_id")? == issued,
                    "Lost control idempotency"
                );
                return Ok(
                    json!({"id":issued,"key":key,"value":value,"started":started,
                    "finished":finished,"confirmation":op["state"],"fingerprint":op["completion_fingerprint"],"revision":self.revision}),
                );
            }
            ensure!(
                clock() - started < 9_000_000_000,
                "Control never reached a terminal"
            );
            sleep(Duration::from_millis(80)).await;
        }
    }
}

/// Only the delayed application is armed. One deliberately late receipt
/// must produce both transitions for the very same app owner and rule.
struct Alarm {
    path: String,
    rule: i32,
    revision: Value,
}

impl Alarm {
    async fn arm(host: &Host, app: i32) -> AnyhowResult<Self> {
        let scope = format!("resource=northward_app_queue&appId={app}");
        let url = format!("{QUOTAS}/alarm-rules?{scope}");
        let rules = api(host.get(&url)).await?;
        let row = rules
            .as_array()
            .and_then(|list| {
                list.iter()
                    .find(|r| r["metric"] == "app_queue_owner_progress_age")
            })
            .context("Missing progress rule")?;
        let rule = id(row, "id")?;
        let updated=api(host.auth(host.web.put(format!("{}{url}",host.origin))).json(&json!({
            "ruleId":rule,"expectedRevision":row["revision"],"enabled":true,
            "highThreshold":1200,"clearThreshold":800,"fireAfterMs":"1000","recoverAfterMs":"1000"
        }))).await?;
        Ok(Self {
            path: format!("{QUOTAS}/alarms?{scope}"),
            rule,
            revision: updated["revision"].clone(),
        })
    }

    async fn verify(&self, host: &Host) -> AnyhowResult<Value> {
        let start = Instant::now();
        let mut fired = None;
        let mut prior = None;
        loop {
            let state = api(host.get(&self.path)).await?;
            if let Some(row) = state["alarms"]
                .as_array()
                .and_then(|a| a.iter().find(|v| v["ruleId"] == self.rule))
            {
                let key = (identity(row, "id")?, identity(row, "ownerId")?);
                ensure!(
                    row["ruleRevision"] == self.revision,
                    "Replaced progress rule"
                );
                match row["phase"].as_str() {
                    Some("PENDING") => (),
                    Some("FIRING") => {
                        fired.get_or_insert((key, clock()));
                    }
                    Some("RECOVERED") => {
                        let (original, at) =
                            fired.context("Alarm recovery without observed firing")?;
                        ensure!(original == key, "Replaced active alarm");
                        return Ok(
                            json!({"id":key.0,"owner":key.1,"rule":self.rule,"firing_ns":at,
                            "recovery_ns":clock(),"handoffs":row["recoveredWithSuccessfulHandoffs"]}),
                        );
                    }
                    phase => anyhow::bail!("Unexpected alarm state {phase:?}"),
                }
                prior = Some(row["phase"].clone());
            }
            ensure!(
                start.elapsed() < Duration::from_secs(22),
                "Missing delayed-queue alarm transition: {prior:?}"
            );
            sleep(Duration::from_millis(250)).await;
        }
    }
}

#[derive(Serialize)]
struct Meter {
    at: u64,
    collector_tasks: u64,
    memory: Value,
    queues: [Value; 2],
    queue_unavailable: [u8; 2],
    queue_bytes: [Value; 2],
    latest_slots: [Value; 2],
    runtimes: Value,
    controls: Value,
    native: Value,
    jobs: Value,
    southward: Value,
}

// This registry contains one unlabelled integer gauge for registered channel
// tasks. Check the exact sample name, not a HELP line or a related series.
fn task_sample(text: &str) -> AnyhowResult<u64> {
    let mut values = text
        .lines()
        .filter_map(|row| row.strip_prefix("ng_gateway_collector_active_tasks "));
    let value = values
        .next()
        .context("Missing active collector task gauge")?
        .parse()?;
    ensure!(
        values.next().is_none(),
        "Duplicate collector task measurement"
    );
    Ok(value)
}

async fn collectors(host: &Host) -> AnyhowResult<u64> {
    let result = host
        .web
        .get(format!("{}/metrics", host.origin))
        .send()
        .await?;
    let (status, body) = response(result).await?;
    ensure!(
        status == 200,
        "Collector task measurement unavailable ({status})"
    );
    task_sample(str::from_utf8(&body)?)
}

async fn meter(host: &Host, apps: &[Subscriber; 2]) -> AnyhowResult<Meter> {
    let mut totals = accounting(host, Some(apps)).await?;
    let [mut normal, mut delayed]: [Value; 2] = serde_json::from_value(totals["queues"].take())?;
    Ok(Meter {
        collector_tasks: collectors(host).await?,
        at: clock(),
        memory: totals["memory"].take(),
        queues: [normal["progress"].take(), delayed["progress"].take()],
        queue_unavailable: serde_json::from_value(totals["queue_unavailable"].take())?,
        queue_bytes: [
            normal["retention"]["ordinaryBytes"].take(),
            delayed["retention"]["ordinaryBytes"].take(),
        ],
        latest_slots: [
            normal["retention"]["latestSlots"].take(),
            delayed["retention"]["latestSlots"].take(),
        ],
        runtimes: totals["native"]["runtimes"].take(),
        controls: totals["operations"]["pending"].take(),
        native: totals["native"]["images"].take(),
        jobs: totals["engineering"]["jobs"].take(),
        southward: totals["southward"]["retained"].take(),
    })
}

async fn connected(host: &Host, channel: i32) -> AnyhowResult<()> {
    let path = format!("/api/channel/detail/{channel}");
    let began = Instant::now();
    loop {
        let row = api(host.get(&path)).await?;
        if row["connection_state"]["phase"] == "Connected"
            && row["configuration"]["state"] == "active"
            && row["configuration"]["desired_revision"] == row["configuration"]["applied_revision"]
        {
            return Ok(());
        }
        ensure!(
            began.elapsed() < Duration::from_secs(25),
            "No verified connection after cutover"
        );
        sleep(Duration::from_millis(250)).await;
    }
}

async fn exercise(input: Input) -> AnyhowResult<Value> {
    let _installation = Installation::open(input.device, input.inode, &input.owner)?;
    ensure!(
        matches!(input.seconds, 90 | 1800 | 86400) && input.station != 0,
        "Unregistered stability scope"
    );
    let mut host = Host::connect(true).await?;
    let driver = install(&host, Artifact::Modbus, &input.driver).await?;
    let mut link = Link::open(0, input.station)?;
    let port = link.port;
    let mut station = Station::create(&host, driver, port).await?;
    let apps = input.routes.install(&host, &station.installed).await?;
    let slow = apps[1].app;
    let alarm = Alarm::arm(&host, slow).await?;
    let open = accounting(&host, Some(&apps)).await?;
    let dormant_tasks = collectors(&host).await?;
    let activated = station.status(&host, true).await?;
    let channel = station.installed.channel;
    connected(&host, channel).await?;
    station.authorize(&host, port).await?;
    let start = Instant::now();
    let origin = clock();
    {
        let mut marker = File::create_new("stability-intent")?;
        marker.write_all(origin.to_string().as_bytes())?;
    }
    fs::rename("stability-intent", "stability-start")?;
    let pulse = alarm.verify(&host).await?;
    let mut downtime = None;
    let mut revision = None;
    let mut commands = Vec::new();
    let mut meters = Vec::new();
    let mut next_control = Duration::from_secs(16);
    let snapshot_interval = if input.seconds == 90 { 5 } else { 30 };
    let command_period = Duration::from_secs(if input.seconds == 90 { 22 } else { 60 });
    let mut next_snapshot = Duration::ZERO;
    let mut renew = Duration::from_secs(300);
    let span = Duration::from_secs(input.seconds);
    while start.elapsed() < span {
        ensure!(
            !link.worker.is_finished(),
            "Loopback relay terminated early"
        );
        let elapsed = start.elapsed();
        if elapsed >= renew {
            host = Host::connect(false).await?;
            renew = elapsed + Duration::from_secs(300);
        }
        if downtime.is_none() && elapsed >= span / 3 {
            let loss = clock();
            link.stop().await?;
            sleep(Duration::from_secs(6)).await;
            let status = api(host.get(&format!("/api/channel/detail/{channel}"))).await?;
            ensure!(
                status["connection_state"]["phase"] != "Connected",
                "Disconnected relay still online"
            );
            link = Link::open(port, input.station)?;
            let restored = clock();
            connected(&host, channel).await?;
            downtime = Some(json!({"lost":loss,"listening":restored,"connected":clock()}));
        } else if revision.is_none() && elapsed >= span * 2 / 3 {
            let at = clock();
            let (change_id,_)=change(&host,Some((channel,station.revision)),Method::PUT,"/api/point",
                json!({"id":station.signal,"name":"Reviewed counter","key":"counter","type":1,
                    "device_id":station.installed.device,"data_type":4,"access_mode":0,"transform_negate":false,
                    "driver_config":{"functionCode":3,"address":0,"quantity":1}
                }),Goal::Active).await?;
            station.revision += 1;
            connected(&host, channel).await?;
            let point = api(host.get(&format!("/api/point/detail/{}", station.signal))).await?;
            ensure!(
                point["name"] == "Reviewed counter" && point["key"] == "counter",
                "Missing reviewed point update"
            );
            revision = Some(
                json!({"begin":at,"end":clock(),"change":change_id,"revision":station.revision}),
            );
        } else if elapsed >= next_control && elapsed + Duration::from_secs(10) < span {
            let value = u16::try_from(100 + commands.len())?;
            commands.push(station.control(&host, value).await?);
            next_control += command_period;
        }
        if start.elapsed() >= next_snapshot {
            meters.push(meter(&host, &apps).await?);
            // A real outage or a blocking measurement can span a slot. Only
            // record an actual poll, then return to the original phase.
            let next = start.elapsed().as_secs() / snapshot_interval + 1;
            next_snapshot = Duration::from_secs(next * snapshot_interval);
        }
        sleep(Duration::from_millis(100)).await;
    }
    let end = clock();
    let closing = accounting(&host, Some(&apps)).await?;
    let disabled = station.status(&host, false).await?;
    let acquisition_end = origin
        .checked_add(u64::try_from(span.as_nanos())?)
        .context("Stability deadline overflow")?;
    let drained = delivery::drain(&host, &apps, acquisition_end).await?;
    let retired_tasks = collectors(&host).await?;
    link.stop().await?;
    Ok(
        json!({"start":origin,"end":end,"channel":channel,"device":station.installed.device,
        "signal":station.signal,"target":station.setpoint,"activated":activated,"disabled":disabled,
        "outage":downtime,"change":revision,"alarm":pulse,"controls":commands,"resources":meters,
        "dormant_tasks":dormant_tasks,"retired_tasks":retired_tasks,
        "opening":open,"closing":closing,"drained":drained,"subscribers":apps}),
    )
}

#[cfg(test)]
#[test]
fn sample_must_be_one_unlabelled_active_task_gauge() -> AnyhowResult<()> {
    let line = "ng_gateway_collector_active_tasks 1";
    assert_eq!(
        task_sample(&format!(
            "# TYPE ng_gateway_collector_active_tasks gauge\n{line}\n"
        ))?,
        1
    );
    assert!(task_sample(&format!("{line}\n{line}")).is_err());
    assert!(task_sample("other_ng_gateway_collector_active_tasks 1").is_err());
    assert!(task_sample("ng_gateway_collector_active_tasks -1").is_err());
    Ok(())
}

pub(crate) fn run() -> AnyhowResult<()> {
    let input = request()?;
    Builder::new_current_thread().enable_all().build()?.block_on(async {
        let stop=async {
            while !Path::new("operator-retire").try_exists()?{sleep(Duration::from_millis(100)).await;}
            Ok::<_,AnyhowError>(())
        };
        tokio::pin!(stop);
        let value=tokio::select!{
            reply=exercise(input)=>reply?,
            cancelled=&mut stop=>{cancelled?;anyhow::bail!("Control owner retired before final drain")},
        };
        println!("{value}");
        File::create_new("operator-done")?;
        time::timeout(Duration::from_secs(20),stop).await??;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::{accepted_write, AnyhowResult, Uuid};
    use serde_json::json;

    #[test]
    fn completion_must_agree_with_the_same_operation_and_one_accepted_request() -> AnyhowResult<()>
    {
        let issued = Uuid::from_u128(1);
        let accepted = json!({"protocol":"modbus","acceptedRequests":1,"rejectedRequests":0,
            "indeterminateRequests":0,"notAttemptedRequests":0,"exception":null,
            "ordering":"encoded-request-prefix"});
        let record = json!({"operation":{"completion_fingerprint":"result-a"},"events":[
            {"operation_id":issued,"state":"serviceAccepted","evidence":accepted,"completion_fingerprint":null},
            {"operation_id":issued,"state":"serviceAccepted","completion_fingerprint":"result-a",
             "evidence":{"driverCompletion":{"kind":"serviceAccepted","response":accepted}}}
        ]});
        accepted_write(&record, issued)?;
        for (field, value) in [
            (
                "/events/1/evidence/driverCompletion/response/indeterminateRequests",
                json!(1),
            ),
            (
                "/events/1/evidence/driverCompletion/kind",
                json!("protocolSucceeded"),
            ),
            ("/events/1/operation_id", json!(Uuid::from_u128(2))),
            ("/events/0/evidence/acceptedRequests", json!(0)),
            ("/operation/completion_fingerprint", json!("other")),
        ] {
            let mut changed = record.clone();
            *changed
                .pointer_mut(field)
                .ok_or_else(|| anyhow::anyhow!("Missing {field}"))? = value;
            assert!(accepted_write(&changed, issued).is_err(), "{field}");
        }
        let mut altered = record;
        altered["events"][0]["evidence"]["acceptedRequests"] = json!(2);
        altered["events"][1]["evidence"]["driverCompletion"]["response"]["acceptedRequests"] =
            json!(2);
        assert!(accepted_write(&altered, issued).is_err());
        Ok(())
    }
}
