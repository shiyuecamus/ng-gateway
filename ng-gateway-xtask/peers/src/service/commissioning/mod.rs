//! Exercise the public commissioning API inside one owned, disposable installation.
//! The only optional control target is the registered, non-actuating loopback peer.
use control::Station;
use delivery::{Routes, Subscriber};
mod control;
mod delivery;
pub(crate) mod events;
mod polling;
pub(crate) mod stability;
use super::{
    host::{api, json_response, Host},
    local, multipart,
};
use crate::storage::{installation::Installation, request};
use anyhow::{ensure, Context, Result as AnyhowResult};
use reqwest::header::CONTENT_TYPE;
use rustix::time::{clock_gettime, ClockId};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    env::consts,
    fs::{self, File},
    io::{Read, Write},
    path::Path,
    time::{Duration, Instant},
};
use tokio::{runtime::Builder, time::sleep};
use uuid::Uuid;

const DRAFTS: &str = "/api/commissioning/drafts";
const CHANGES: &str = "/api/commissioning/changes";
const WIDTH: u32 = 1000;
const LANES: usize = 10;

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Off,
    Observe,
    Compare,
    Publish,
    Control,
    Slow,
    Polling,
    Mixed,
}

impl Mode {
    fn event_count(self) -> usize {
        match self {
            Self::Mixed => LANES / 2,
            Self::Polling => 0,
            _ => LANES,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    device: u64,
    inode: u64,
    owner: String,
    ports: [u16; LANES],
    period_ms: u32,
    mode: Mode,
    profile: Mode,
    polling_sha256: Option<String>,
    routes: Option<Routes>,
    driver_sha256: String,
}

fn clock() -> u64 {
    let t = clock_gettime(ClockId::Monotonic);
    (t.tv_sec as u64) * 1_000_000_000 + t.tv_nsec as u64
}

fn id(row: &Value, key: &str) -> AnyhowResult<i32> {
    row[key]
        .as_i64()
        .and_then(|v| i32::try_from(v).ok())
        .filter(|v| *v > 0)
        .context("Missing host ID")
}

fn identity(row: &Value, key: &str) -> AnyhowResult<Uuid> {
    Ok(Uuid::parse_str(row[key].as_str().context("Missing UUID")?)?)
}

async fn post(host: &Host, path: &str, input: Value) -> AnyhowResult<Value> {
    let mut request = host.auth(host.web.post(format!("{}{path}", host.origin)));
    if !input.is_null() {
        request = request.json(&input);
    }
    let reply = request.send().await.map_err(|error| error.without_url())?;
    let (status, mut body) = json_response(reply)
        .await
        .with_context(|| format!("POST {path}"))?;
    ensure!(
        status == 200 && body["code"] == 0,
        "POST {path} status {status}: {body}"
    );
    Ok(body["data"].take())
}

enum Artifact {
    Station,
    Opcua,
    Iec61850,
    Modbus,
    ThingsBoard,
}

async fn install(host: &Host, artifact: Artifact, expected: &str) -> AnyhowResult<i32> {
    let (library, owner, field, protocol) = match artifact {
        Artifact::Station => ("ng_driver_iec104", "driver", "driverType", "iec104"),
        Artifact::Opcua => ("ng_driver_opcua", "driver", "driverType", "opcua"),
        Artifact::Iec61850 => ("ng_driver_iec61850", "driver", "driverType", "iec61850"),
        Artifact::Modbus => ("ng_driver_modbus", "driver", "driverType", "modbus"),
        Artifact::ThingsBoard => (
            "ng_plugin_thingsboard",
            "plugin",
            "pluginType",
            "thingsboard",
        ),
    };
    let name = format!("lib{library}{}", consts::DLL_SUFFIX);
    let payload = local(&name, 64 * 1024 * 1024)?;
    ensure!(
        hex::encode(Sha256::digest(&payload)) == expected,
        "Native fixture changed"
    );
    let (kind, body) = multipart(&name, &payload);
    let installed = api(host
        .auth(
            host.web
                .post(format!("{}/api/{owner}/install", host.origin)),
        )
        .header(CONTENT_TYPE, kind)
        .body(body))
    .await
    .with_context(|| format!("Installing {owner} artifact"))?;
    ensure!(installed == true, "Fixture did not install");
    let drivers = api(host.get(&format!("/api/{owner}/list")))
        .await
        .with_context(|| format!("Read installed {owner} registry"))?;
    let mut matched = drivers
        .as_array()
        .context("Missing installed artifacts")?
        .iter()
        .filter(|row| row[field] == protocol);
    let row = matched.next().context("No installed reference artifact")?;
    ensure!(
        matched.next().is_none() && row["checksum"] == expected,
        "Ambiguous or replaced measurement artifact"
    );
    id(row, "id")
}

struct Prepared {
    channel: i32,
    device: i32,
    change: Uuid,
    work: Value,
}

fn point(c: usize, d: u32, n: u32) -> Value {
    json!({"name":format!("Signal_{c}_{d}_{n}"),"key":format!("p_{c}_{d}_{n}"),
           "data_type":3,"device":(100+d).to_string(),"driver_config":{"ioa":n,"typeId":11}})
}

async fn project(host: &Host, root: &str, rows: Vec<Value>) -> AnyhowResult<Uuid> {
    let data = serde_json::to_string(&json!({"protocol":"iec104","points":rows}))?;
    post(
        host,
        &format!("{root}/sources"),
        json!({"expected_draft_rev":"1","label":"Local station","project":data}),
    )
    .await?;
    let draft = api(host.get(root)).await?;
    ensure!(draft["draft_rev"] == "2", "Source not installed");
    identity(&draft["sources"][0], "source_id")
}

async fn choose(host: &Host, root: &str, source: Uuid, device: u32) -> AnyhowResult<()> {
    let response = post(
        host,
        &format!("{root}/selections"),
        json!({
            "expected_draft_rev":(2+device).to_string(),"source_id":source,
            "filter":{"purpose":"point","parent":(100+device).to_string()},"intent":"add",
            "choice":{"device_ref":format!("rtu_{device}")}
        }),
    )
    .await?;
    let expected = (3 + device).to_string();
    ensure!(
        response["draft_rev"].as_str() == Some(expected.as_str()),
        "Selection drift"
    );
    Ok(())
}

enum Goal {
    Disabled,
    Active,
    Extend {
        channel: i32,
        device: i32,
        source: Uuid,
    },
}

async fn publish(host: &Host, review: &Value, goal: Goal) -> AnyhowResult<(Uuid, Value)> {
    let change = Uuid::new_v4();
    let request = json!({
        "change_id":change, "draft_id":review["draft_id"], "draft_rev":review["draft_rev"],
        "preview_id":review["preview_id"], "preview_digest":review["preview_digest"],
        "confirmed_reconnect_channels":review["reconnect_channels"],
    });
    let status = match goal {
        Goal::Disabled => "disabled",
        Goal::Active => "active",
        Goal::Extend {
            channel,
            device,
            source,
        } => {
            ensure!(
                review["activation"] == "in_session"
                    && review["desired"] == "1"
                    && review["applied"] == "1"
                    && review["draft_rev"] == "3"
                    && review["reconnect_channels"] == json!([]),
                "Reviewed a different activation scope"
            );
            // Persist independent intent before sending a byte. A substituted HTTP
            // response must never get to select the expected installed change.
            let mut file = File::create_new("requested-change.json")?;
            serde_json::to_writer(
                &mut file,
                &json!({
                    "request":request, "channel":channel, "device":device, "source":source,
                    "recorded_ns":clock(),
                }),
            )?;
            file.sync_all()?;
            "active"
        }
    };
    let reply = post(host, CHANGES, request).await?;
    ensure!(
        identity(&reply, "change_id")? == change
            && identity(&reply, "draft_id")? == identity(review, "draft_id")?
            && reply["draft_rev"] == review["draft_rev"]
            && reply["channels"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1),
        "Mismatched publication receipt"
    );
    let state = &reply["channels"][0];
    ensure!(
        state["state"] == status
            && state["applied"] == state["desired"]
            && state["desired"] == state["target_revision"],
        "Activation failed: {state}"
    );
    Ok((change, reply))
}

async fn lifecycle(host: &Host) -> AnyhowResult<Value> {
    let data = api(host.get("/api/system/lifecycle")).await?;
    let mut usage = json!({});
    for key in [
        "managed_bytes_used",
        "managed_bytes_limit",
        "runtime_bytes_used",
        "runtime_bytes_limit",
        "driver_model_bytes_used",
        "driver_model_bytes_limit",
    ] {
        ensure!(
            data[key].is_number() || data[key].is_string(),
            "Missing process accounting: {key}"
        );
        usage[key] = data[key].clone();
    }
    Ok(usage)
}

/// Read the real resource owners outside the registered service interval.
/// Keep one snapshot at each boundary. Never add snapshots as event totals.
async fn accounting(host: &Host, subscribers: Option<&[Subscriber; 2]>) -> AnyhowResult<Value> {
    let started = clock();
    let mut meters = api(host.get("/api/system/resource-quotas")).await?;
    let mut queues = Vec::new();
    let mut unavailable = Vec::new();
    if let Some(destinations) = subscribers {
        for subscriber in destinations {
            let sample = subscriber.sample(host).await?;
            queues.push(sample.body);
            unavailable.push(sample.unavailable);
        }
    }
    Ok(json!({"start":started,
       "bus":meters["northwardEventQueue"].take(),
       "admission":meters["northwardEvents"].take(),
       "operations":meters["controlAdmission"].take(),
       "engineering":meters["engineeringAdmission"].take(),
       "configuration":meters["southwardConfiguration"].take(),
       "materials":meters["southwardMaterials"].take(),
       "native":meters["nativeLibraries"].take(),
       "southward":meters["southwardRetainedState"].take(),
       "queues":queues, "queue_unavailable":unavailable,
       "memory":lifecycle(host).await?,"end":clock()}))
}

async fn deploy(
    host: &Host,
    driver: i32,
    c: usize,
    port: u16,
    devices: u32,
    control: bool,
) -> AnyhowResult<Prepared> {
    let before = lifecycle(host).await?;
    let start = Instant::now();
    let stations = (0..devices)
        .map(|d| {
            json!({"local_ref":format!("rtu_{d}"),"name":format!("RTU_{c}_{d}"),
        "device_type":"RTU","driver_config":{"ca":100+d}})
        })
        .collect::<Vec<_>>();
    let draft=post(host,DRAFTS,json!({
        "request_id":Uuid::new_v4(),"protocol":"iec104","devices":stations,
        "channel":{"name":format!("C_{c}"),"driver_id":driver,"status":0,
        "collection_type":0,"report_type":0,"connection_policy":{"connect_timeout_ms":"3000","read_timeout_ms":"5000","write_timeout_ms":"3000"},
        "driver_config":{"host":"127.0.0.1","port":port,"autoStartupGeneralInterrogation":false,"autoStartupCounterInterrogation":false}}
    })).await?;
    let root = format!("{DRAFTS}/{}", identity(&draft, "draft_id")?);
    let rows = (0..devices)
        .flat_map(|d| (1..=WIDTH).map(move |n| point(c, d, n)))
        .collect();
    let source = project(host, &root, rows).await?;
    let attached = start.elapsed();
    for d in 0..devices {
        choose(host, &root, source, d).await?;
    }
    let mut version = 2 + devices;
    if control {
        ensure!(c == 0, "Unexpected controlled station");
        control::choose(host, &root, source, version).await?;
        version += 1;
    }
    let selected = start.elapsed();
    let review = post(
        host,
        &format!("{root}/preview"),
        json!({"expected_draft_rev":version.to_string()}),
    )
    .await?;
    let reviewed = start.elapsed();
    ensure!(
        review["new_devices"] == devices
            && review["new_points"] == devices * WIDTH
            && review["control_targets"] == u32::from(control)
            && review["can_publish"] == true
            && review["reconnect_channels"] == json!([]),
        "Unexpected commissioning review: {review}"
    );
    let (change, receipt) = publish(host, &review, Goal::Active).await?;
    let activated = start.elapsed();
    let channel = id(&receipt["channels"][0], "channel_id")?;
    let devices = api(host.get(&format!("/api/channel/{channel}/sub-devices"))).await?;
    let first = devices
        .as_array()
        .and_then(|list| list.iter().find(|row| row["driver_config"]["ca"] == 100))
        .context("Missing device 100")?;
    let after = lifecycle(host).await?;
    Ok(Prepared {
        channel,
        device: id(first, "id")?,
        change,
        work: json!({
            "before":before,"after":after,
            "create_import_us":attached.as_micros(),"select_us":(selected-attached).as_micros(),
            "review_us":(reviewed-selected).as_micros(),"publish_activate_us":(activated-reviewed).as_micros()
        }),
    })
}

async fn existing(host: &Host, scope: &Prepared) -> AnyhowResult<String> {
    let draft=post(host,DRAFTS,json!({"request_id":Uuid::new_v4(),"protocol":"iec104","channel_id":scope.channel,
        "device_id":scope.device,"devices":[{"local_ref":"rtu_0","device_id":scope.device,"name":"RTU_0_0","device_type":"RTU","driver_config":{"ca":100}}]})).await?;
    Ok(format!("{DRAFTS}/{}", identity(&draft, "draft_id")?))
}

async fn observe(host: &Host, scope: &Prepared) -> AnyhowResult<String> {
    let root = existing(host, scope).await?;
    let start = post(
        host,
        &format!("{root}/tasks"),
        json!({"expected_draft_rev":"1","mode":"observe","duration_secs":60}),
    )
    .await?;
    let path = format!("/api/commissioning/tasks/{}", identity(&start, "task_id")?);
    progress(host, &path, "observing").await?;
    Ok(path)
}

async fn progress(host: &Host, path: &str, expected: &str) -> AnyhowResult<Value> {
    let started = Instant::now();
    loop {
        let state = api(host.get(path)).await?;
        if state["phase"] == expected {
            return Ok(state);
        }
        ensure!(
            started.elapsed() < Duration::from_secs(12) && state["phase"] != "failed",
            "Unexpected observation: {state}"
        );
        sleep(Duration::from_millis(40)).await;
    }
}

async fn during(host: &Host, mode: Mode, first: &Prepared) -> AnyhowResult<Value> {
    let started = clock();
    let root = existing(host, first).await?;
    let rows = if mode == Mode::Compare {
        (1..=100000).map(|n| point(0, 0, n)).collect()
    } else {
        vec![point(0, 0, 1001)]
    };
    let source = project(host, &root, rows).await?;
    let imported = clock();
    let mut confirmation = None;
    let result = if mode == Mode::Compare {
        let summary = post(
            host,
            &format!("{root}/inventory"),
            json!({"source_id":source,"device_ref":"rtu_0","expected_draft_rev":"2"}),
        )
        .await?;
        ensure!(
            summary["counts"]["new"] == 99000,
            "Unexpected inventory: {summary}"
        );
        summary
    } else {
        choose(host, &root, source, 0).await?;
        let review = post(
            host,
            &format!("{root}/preview"),
            json!({"expected_draft_rev":"3"}),
        )
        .await?;
        ensure!(
            review["new_points"] == 1
                && review["can_publish"] == true
                && review["reconnect_channels"] == json!([]),
            "Cannot extend in session"
        );
        confirmation = Some(clock());
        publish(
            host,
            &review,
            Goal::Extend {
                channel: first.channel,
                device: first.device,
                source,
            },
        )
        .await?
        .1
    };
    Ok(
        json!({"start_ns":started,"imported_ns":imported,"confirmation_ns":confirmation,"end_ns":clock(),"result":result}),
    )
}

async fn exercise(input: Input) -> AnyhowResult<Value> {
    let devices = match input.period_ms {
        1000 => 10,
        100 => 1,
        _ => anyhow::bail!("Unregistered cadence"),
    };
    ensure!(
        input.ports.into_iter().collect::<BTreeSet<_>>().len() == LANES
            && !input.ports.contains(&0),
        "Invalid local stations"
    );
    let events = input.profile.event_count();
    ensure!(
        (input.mode == input.profile || input.mode == Mode::Off)
            && input.polling_sha256.is_some() == (events < LANES)
            && input.routes.is_some() == (input.profile == Mode::Slow),
        "Wrong registered source profile"
    );
    let control_port = (input.profile == Mode::Control).then_some(input.ports[0]);
    let db = Installation::open(input.device, input.inode, &input.owner)?;
    let host = Host::connect(true).await?;
    let mut scope = Vec::with_capacity(LANES);
    if events > 0 {
        let driver = install(&host, Artifact::Station, &input.driver_sha256).await?;
        for (c, &port) in input.ports[..events].iter().enumerate() {
            let prepared =
                match deploy(&host, driver, c, port, devices, control_port == Some(port)).await {
                    Ok(row) => row,
                    Err(cause) => {
                        let state = lifecycle(&host).await;
                        return Err(cause)
                            .with_context(|| format!("Commissioning station {c}: {state:?}"));
                    }
                };
            scope.push(prepared);
        }
    }
    if let Some(expected) = input.polling_sha256.as_deref() {
        let driver = install(&host, Artifact::Modbus, expected).await?;
        for (lane, &port) in input.ports.iter().enumerate().skip(events) {
            scope.push(
                polling::stage(&host, driver, lane, port, input.period_ms, devices)
                    .await
                    .with_context(|| format!("Review polling channel {lane}"))?,
            );
        }
        let spacing = u64::from(input.period_ms) * 1_000_000;
        let separation = spacing + spacing / (LANES - events) as u64;
        let activation = clock();
        for (n, station) in scope[events..].iter_mut().enumerate() {
            let planned = activation + n as u64 * separation;
            sleep(Duration::from_nanos(planned.saturating_sub(clock()))).await;
            station.work["activation_target_ns"] = json!(planned);
            station.work["activation_start_ns"] = json!(clock());
            polling::enable(&host, station)
                .await
                .with_context(|| format!("Activate poll channel {}", station.channel))?;
        }
    }
    let total = WIDTH * devices * LANES as u32;
    let writable = db.commissioning_coordinates(
        total,
        Path::new("coordinates.tsv"),
        control_port,
        &input.ports[events..],
    )?;
    let first = scope.first().context("No channels")?;
    let controller = match (control_port, writable) {
        (Some(port), Some(point)) => Some(Station::prepare(&host, first, point, port).await?),
        (None, None) => None,
        _ => anyhow::bail!("Invalid control owner"),
    };
    let subscribers = match (input.mode, input.routes) {
        (Mode::Off | Mode::Slow, Some(routes)) if input.profile == Mode::Slow => {
            Some(routes.install(&host, first).await?)
        }
        (Mode::Slow, _) | (_, Some(_)) => anyhow::bail!("Wrong subscriber workload"),
        (_, None) => None,
    };
    let opening = accounting(&host, subscribers.as_ref()).await?;
    let observing = if matches!(input.mode, Mode::Observe | Mode::Slow | Mode::Mixed) {
        Some(observe(&host, first).await?)
    } else {
        None
    };
    let start = if events == LANES {
        clock() + 1_000_000_000
    } else {
        polling::origin(input.period_ms, (LANES - events) * devices as usize * 10).await?
    };
    {
        let mut schedule = File::create_new("cadence-intent")?;
        writeln!(schedule, "{start}")?;
        schedule.sync_all()?;
    }
    fs::rename("cadence-intent", "cadence-start")?;
    let controls = match (input.mode, controller.as_ref()) {
        (Mode::Control, Some(station)) => station.run(start, input.period_ms).await?,
        (Mode::Control, None) => anyhow::bail!("No verified station"),
        _ => Value::Null,
    };
    let mut interaction = if input.mode == Mode::Polling {
        polling::pages(&host, &scope, start).await?
    } else {
        Value::Null
    };
    if matches!(input.mode, Mode::Compare | Mode::Publish) {
        sleep(Duration::from_nanos(
            (start + 10_000_000_000).saturating_sub(clock()),
        ))
        .await;
        interaction = during(&host, input.mode, first).await?;
    }
    let horizon = if events < LANES {
        27_000_000_000
    } else {
        26_000_000_000
    };
    let acquisition_end = start
        .checked_add(horizon)
        .context("Acquisition deadline overflow")?;
    sleep(Duration::from_nanos(
        acquisition_end.saturating_sub(clock()),
    ))
    .await;
    let observation = if let Some(job) = observing {
        post(&host, &format!("{job}/stop"), Value::Null).await?;
        progress(&host, &job, "completed").await?
    } else {
        Value::Null
    };
    if input.mode == Mode::Publish {
        let requested: Value =
            serde_json::from_reader(File::open("requested-change.json")?.take(4097))?;
        let change = identity(&requested["request"], "change_id")?;
        interaction["installed"] = serde_json::to_value(db.extension(change)?)?;
    }
    let closing = accounting(&host, subscribers.as_ref()).await?;
    let drained = if let Some(apps) = subscribers.as_ref() {
        // Stopping observation and collecting meters spend the same
        // retirement budget as the polls themselves.
        delivery::drain(&host, apps, acquisition_end).await?
    } else {
        Value::Null
    };
    let final_target = db.commissioning_coordinates(
        total + u32::from(input.mode == Mode::Publish),
        Path::new("coordinates-after.tsv"),
        control_port,
        &input.ports[events..],
    )?;
    ensure!(
        final_target == writable,
        "The target changed during measurement"
    );
    let mut proofs = Vec::new();
    for installed in &scope {
        let read = api(host.get(&format!("{CHANGES}/{}", installed.change))).await?;
        ensure!(
            identity(&read, "change_id")? == installed.change
                && read["channels"]
                    .as_array()
                    .is_some_and(|rows| rows.len() == 1)
                && read["channels"][0]["channel_id"] == installed.channel,
            "Readback selected a different change or channel"
        );
        let proof = &read["channels"][0]["verification"];
        if !proof.is_null() {
            ensure!(
                identity(proof, "change_id")? == installed.change
                    && proof["channel_id"] == installed.channel
                    && proof["revision"] == read["channels"][0]["target_revision"],
                "First-sample proof belongs to a different revision"
            );
        }
        proofs.push(proof.clone());
    }
    Ok(
        json!({"origin_ns":start,"opening":opening,"closing":closing,"drained":drained,"provision":scope.into_iter().map(|i|i.work).collect::<Vec<_>>(),
        "observation":observation,"interaction":interaction,"verification":proofs,"writable":writable,"controls":controls,"subscribers":subscribers}),
    )
}

/// Accept bounded input only after verifying the owned directory and database.
pub(crate) fn run() -> AnyhowResult<()> {
    let input: Input = request()?;
    let runtime = Builder::new_current_thread().enable_all().build()?;
    println!("{}", runtime.block_on(exercise(input))?);
    Ok(())
}
