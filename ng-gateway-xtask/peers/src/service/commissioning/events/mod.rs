//! Real public setup, observation, and recovery against independent publishers.
//! The caller validates the original server transcripts and host trace after exit.
mod mms;
mod relay;
mod station;
mod subscription;

use self::station::Station;
use super::{
    accounting, api, clock, id, identity, install, json_response, local, multipart, post, progress,
    publish, request, Artifact, Goal, Host, Installation, CHANGES, DRAFTS,
};
use crate::storage::installation::events::Protocol;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    path::Path,
    time::{Duration, Instant},
};
use tokio::{
    net::UnixDatagram,
    runtime::Builder,
    task,
    time::{sleep, timeout},
};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    owner: String,
    device: u64,
    inode: u64,
    protocol: Protocol,
    points: usize,
    observe: bool,
    station_sha256: String,
    driver_sha256: String,
}

struct Staged {
    root: String,
    revision: usize,
    devices: usize,
    origin: Value,
}

#[derive(Serialize)]
struct Installed {
    channel: i32,
    first_device: i32,
    port: u16,
    change: Uuid,
    run: Uuid,
    qualified: usize,
    origin: Value,
    opened_ns: u64,
    staged_ns: u64,
    previewed_ns: u64,
    activated_ns: u64,
    verified_ns: u64,
}

fn coordinate(protocol: Protocol, total: usize) -> AnyhowResult<(usize, usize)> {
    Ok(match (protocol, total) {
        (_, 1000) => (1, 1000),
        (_, 10000) => (10, 1000),
        (Protocol::Opcua, 100000) => (10, 10000),
        (Protocol::Iec61850, 100000) => (25, 4000),
        _ => anyhow::bail!("Unregistered event population"),
    })
}

async fn enroll(
    host: &Host,
    driver: i32,
    protocol: Protocol,
    lane: usize,
    width: usize,
    station: &mut Station,
) -> AnyhowResult<Installed> {
    let opened_ns = clock();
    let port = station.port;
    let staged = match protocol {
        Protocol::Opcua => subscription::stage(host, driver, lane, width, port).await?,
        Protocol::Iec61850 => mms::stage(host, driver, lane, width, port).await?,
    };
    let staged_ns = clock();
    let preview = post(
        host,
        &format!("{}/preview", staged.root),
        json!({"expected_draft_rev":staged.revision.to_string()}),
    )
    .await?;
    ensure!(
        preview["can_publish"] == true
            && preview["new_points"] == width
            && preview["new_devices"] == staged.devices
            && preview["control_targets"] == 0
            && preview["reconnect_channels"] == json!([]),
        "Unexpected preview for new station"
    );
    station.milestone().await?;
    let previewed_ns = clock();
    let (change, publication) = publish(host, &preview, Goal::Active).await?;
    let activated_ns = clock();
    station.record();
    ensure!(
        identity(&publication, "change_id")? == change
            && publication["channels"][0]["applied"] == "1",
        "Wrong event installation head"
    );
    let channel = id(&publication["channels"][0], "channel_id")?;
    let devices = api(host.get(&format!("/api/channel/{channel}/sub-devices"))).await?;
    let devices = devices.as_array().context("Missing event devices")?;
    let device_name = match protocol {
        Protocol::Opcua => format!("Source_{lane}_0"),
        Protocol::Iec61850 => format!("Bench{lane}LD0"),
    };
    ensure!(devices.len() == staged.devices, "Unexpected device count");
    let first_device = id(
        devices
            .iter()
            .find(|d| d["device_name"] == device_name)
            .context("Missing event device")?,
        "id",
    )?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let run = loop {
        let result = api(host.get(&format!("{CHANGES}/{change}"))).await?;
        let verification = &result["channels"][0]["verification"];
        if verification["state"] == "complete" {
            ensure!(
                verification["expected"] == width
                    && verification["observed"] == width
                    && verification["qualified"] == width
                    && verification["gaps"] == "0"
                    && verification["activated"] == true
                    && verification["revision"] == "1",
                "First observation proof differs from installed station"
            );
            break identity(verification, "run_id")?;
        }
        ensure!(
            Instant::now() < deadline,
            "No complete first observations: {verification}"
        );
        sleep(Duration::from_millis(20)).await;
    };
    Ok(Installed {
        channel,
        first_device,
        port,
        change,
        run,
        qualified: width,
        origin: staged.origin,
        opened_ns,
        staged_ns,
        previewed_ns,
        activated_ns,
        verified_ns: clock(),
    })
}

/// The scope is one enrolled device. Other devices still have to satisfy their own traces.
struct Monitor {
    root: String,
    path: String,
    label: &'static str,
    entries: usize,
}

impl Monitor {
    async fn begin(
        host: &Host,
        protocol: Protocol,
        owner: &Installed,
        width: usize,
    ) -> AnyhowResult<Self> {
        let (name, config, label, entries) = match protocol {
            Protocol::Opcua => ("Source_0_0", json!({}), "Signal_0_0", 1000),
            Protocol::Iec61850 => (
                "Bench0LD0",
                json!({"logicalDevice":"Bench0LD0"}),
                "Measurement_0_0",
                width,
            ),
        };
        let live = api(host.get(&format!("/api/channel/{}/sub-devices", owner.channel))).await?;
        let device = live
            .as_array()
            .and_then(|rows| rows.iter().find(|d| d["id"] == owner.first_device))
            .context("Installed device disappeared")?;
        ensure!(
            device["device_name"] == name,
            "The observation would select another device"
        );
        let draft=post(host,DRAFTS,json!({
            "protocol":protocol,"request_id":Uuid::new_v4(),"channel_id":owner.channel,"device_id":owner.first_device,
            "devices":[{"device_id":owner.first_device,"name":name,"device_type":device["device_type"],
                "local_ref":"active","driver_config":config}]
        })).await?;
        let root = format!("{DRAFTS}/{}", identity(&draft, "draft_id")?);
        let task = post(
            host,
            &format!("{root}/tasks"),
            json!({"expected_draft_rev":"1","mode":"observe","duration_secs":45}),
        )
        .await?;
        let path = format!("/api/commissioning/tasks/{}", identity(&task, "task_id")?);
        progress(host, &path, "observing").await?;
        Ok(Self {
            root,
            path,
            label,
            entries,
        })
    }

    async fn freeze(&self, host: &Host) -> AnyhowResult<Value> {
        post(host, &format!("{}/stop", self.path), Value::Null).await?;
        let sealed = progress(host, &self.path, "completed").await?;
        ensure!(
            sealed["entries"] == self.entries && sealed["gaps"] == 0,
            "Incomplete observation coverage"
        );
        let source = identity(&sealed, "source_id")?;
        let revision = sealed["draft_rev"]
            .as_str()
            .context("No sealed revision")?
            .parse::<u64>()?;
        let query = format!(
            "{}/entries?source_id={source}&draft_rev={revision}&search={}&count=64",
            self.root, self.label
        );
        let page = api(host.get(&query)).await?;
        let first = page["entries"]
            .as_array()
            .and_then(|rows| rows.iter().find(|v| v["key"] == "p_0_0"))
            .context("No updated entry in sealed observation")?;
        Ok(
            json!({"source":source,"revision":revision,"entries":self.entries,"last":first["sample"]}),
        )
    }
}

async fn wait_for(file: &str, seconds: u64) -> AnyhowResult<()> {
    let end = Instant::now() + Duration::from_secs(seconds);
    while !Path::new(file).try_exists()? {
        ensure!(Instant::now() < end, "Timeout waiting for {file}");
        sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

async fn checkpoint(host: &Host, stage: &str) -> AnyhowResult<Value> {
    let readings = accounting(host, None).await?;
    File::create_new(format!("sample-{stage}"))?;
    wait_for(&format!("sampled-{stage}"), 15).await?;
    Ok(readings)
}

const BURSTS: [(u8, u64); 6] = [
    (b's', 800),
    (b'b', 900),
    (b'a', 3200),
    (b'q', 900),
    (b'r', 900),
    (b'o', 1000),
];

/// A private datagram from the supervisor releases a pending MMS burst.
/// Arm before publishing the marker, so an early datagram is queued. The
/// parent owns the socket name for the lifetime of this isolated trial.
async fn report_checkpoint(host: &Host) -> AnyhowResult<Value> {
    let mut readings = accounting(host, None).await?;
    let socket = UnixDatagram::bind("../report-start")?;
    File::create_new("sample-from")?;
    let mut bytes = [0_u8; 9];
    let count = timeout(Duration::from_secs(15), socket.recv(&mut bytes))
        .await
        .context("Report probe did not finish")??;
    let origin = u64::from_le_bytes(
        bytes[..count]
            .try_into()
            .context("Wrong report release size")?,
    );
    ensure!(
        origin > 0 && origin <= clock(),
        "Invalid independent sampling clock"
    );
    readings["sample_complete_ns"] = json!(origin);
    Ok(readings)
}

// A spontaneous UA issue falls at a different point in the publisher
// cycle in each trial. Always target the next common clock boundary.
async fn await_publication_boundary() -> AnyhowResult<()> {
    const INTERVAL_NS: u64 = 100_000_000;
    let now = clock();
    let target = now
        .checked_add(INTERVAL_NS - now % INTERVAL_NS)
        .context("Event clock exhausted")?;
    while let Some(remaining) = target.checked_sub(clock()).filter(|t| *t != 0) {
        let pause = if remaining > 4_000_000 {
            remaining / 2
        } else {
            remaining
        };
        sleep(Duration::from_nanos(pause)).await;
    }
    Ok(())
}

/// The sender and verifier use the same platform monotonic clock. Consecutive
/// reads may tie at its native resolution. A boundary requires a real tick,
/// never a fabricated increment or a relaxation of the receiving check.
async fn next_boundary(previous: u64, now: impl Fn() -> u64) -> AnyhowResult<u64> {
    for attempt in 0..=2 {
        let observed = now();
        ensure!(observed >= previous, "Monotonic event clock went backwards");
        if observed > previous {
            return Ok(observed);
        }
        match attempt {
            0 => task::yield_now().await,
            1 => sleep(Duration::from_millis(1)).await,
            _ => break,
        }
    }
    anyhow::bail!("Event clock did not advance beyond {previous}")
}

async fn exercise(input: Input) -> AnyhowResult<Value> {
    let (lanes, width) = coordinate(input.protocol, input.points)?;
    let db = Installation::open(input.device, input.inode, &input.owner)?;
    let host = Host::connect(true).await?;
    let program = Path::new("event-issuer").canonicalize()?;
    let verified = || -> AnyhowResult<()> {
        ensure!(
            hex::encode(Sha256::digest(local("event-issuer", 64 * 1024 * 1024)?))
                == input.station_sha256,
            "Independent event executable changed"
        );
        Ok(())
    };
    verified()?;
    let artifact = match input.protocol {
        Protocol::Opcua => Artifact::Opcua,
        Protocol::Iec61850 => Artifact::Iec61850,
    };
    let driver = install(&host, artifact, &input.driver_sha256).await?;
    let start = checkpoint(&host, "start").await?;
    let mut channels = Vec::with_capacity(lanes);
    let mut stations = Vec::with_capacity(lanes);
    for lane in 0..lanes {
        let mut station = Station::start(&program, input.protocol, lane, width, None).await?;
        let enrolled = enroll(&host, driver, input.protocol, lane, width, &mut station)
            .await
            .with_context(|| format!("Enrollment of station {lane}"))?;
        stations.push(station);
        channels.push(enrolled);
    }
    sleep(Duration::from_millis(650)).await;
    let installed = checkpoint(&host, "installed").await?;
    for station in &mut stations {
        station.milestone().await?;
    }
    let first = &channels[0];
    let monitor = if input.observe {
        Some(Monitor::begin(&host, input.protocol, first, width).await?)
    } else {
        None
    };
    let quiet = clock();
    sleep(Duration::from_millis(850)).await;
    if let Some(task) = &monitor {
        let state = progress(&host, &task.path, "observing").await?;
        ensure!(
            state["entries"] == 0 && state["gaps"] == 0,
            "A silent station produced discovery evidence"
        );
    }
    let mut samples = vec![start, installed];
    let mut cursor = quiet;
    let mut bursts = Vec::with_capacity(BURSTS.len());
    for (event, millis) in BURSTS {
        if event == b'a' {
            match input.protocol {
                Protocol::Iec61850 => samples.push(report_checkpoint(&host).await?),
                Protocol::Opcua => {
                    samples.push(checkpoint(&host, "from").await?);
                    await_publication_boundary().await?;
                }
            }
        }
        let begin = next_boundary(cursor, clock).await?;
        for station in &mut stations {
            station.issue(event)?;
        }
        for station in &mut stations {
            station.applied(event).await?;
        }
        sleep(Duration::from_millis(millis)).await;
        cursor = clock();
        bursts.push((char::from(event), begin, cursor));
        if event == b'a' {
            if input.protocol == Protocol::Iec61850 {
                for station in &mut stations {
                    station.confirm_full_report()?;
                }
            }
            samples.push(checkpoint(&host, "until").await?);
        }
        if let Some(task) = &monitor {
            let state = progress(&host, &task.path, "observing").await?;
            ensure!(state["gaps"] == 0, "Passive observation lost data");
        }
    }
    let snapshot = match &monitor {
        Some(task) => task.freeze(&host).await?,
        None => Value::Null,
    };
    for station in &mut stations {
        station.milestone().await?;
    }
    for station in &stations {
        station.seal().await?;
    }
    let sealed = clock();
    let prior = stations.remove(0);
    let port = prior.port;
    prior.retire().await?;
    let mut reopened = Station::start(&program, input.protocol, 0, width, Some(port)).await?;
    ensure!(reopened.port == port, "Recovery changed original endpoint");
    reopened.wait_for_recovery().await?;
    sleep(Duration::from_millis(2500)).await;
    reopened.milestone().await?;
    stations.insert(0, reopened);
    let data = api(host.get(&format!("/api/channel/detail/{}", first.channel))).await?;
    ensure!(
        data["connection_state"]["phase"] == "Connected"
            && data["configuration"]["desired_revision"] == "1"
            && data["configuration"]["applied_revision"] == "1",
        "Recovery changed the active version"
    );
    if let Some(task) = &monitor {
        let status = progress(&host, &task.path, "completed").await?;
        ensure!(
            status["source_id"] == snapshot["source"] && status["entries"] == task.entries,
            "Passive source changed after sealing"
        );
    }
    samples.push(checkpoint(&host, "closing").await?);
    File::create_new("events-complete")?;
    wait_for("retire-events", 45).await?;
    for station in stations {
        station.retire().await?;
    }
    verified()?;
    let targets = channels
        .iter()
        .map(|c| (c.channel, c.port))
        .collect::<Vec<_>>();
    db.event_coordinates(input.protocol, &targets, width)?;
    Ok(
        json!({"protocol":input.protocol, "points":input.points, "observe":input.observe,
        "channels":channels,"quiet_ns":quiet,"bursts":bursts,"sealed_ns":sealed,
        "snapshot":snapshot,"accounting":samples}),
    )
}

pub(crate) fn run() -> AnyhowResult<()> {
    let input = request()?;
    let runtime = Builder::new_current_thread().enable_all().build()?;
    println!("{}", runtime.block_on(exercise(input))?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{next_boundary, AnyhowResult};
    use std::cell::Cell;

    #[tokio::test]
    async fn require_an_observed_tick_at_adjacent_event_boundaries() -> AnyhowResult<()> {
        let previous = 7_123_595_938_071_000;
        let reads = Cell::new(0);
        let next = next_boundary(previous, || {
            let i = reads.get();
            reads.set(i + 1);
            if i < 2 {
                previous
            } else {
                previous + 1_000
            }
        })
        .await?;
        assert_eq!((next, reads.get()), (previous + 1_000, 3));
        assert!(next_boundary(previous, || previous).await.is_err());
        assert!(next_boundary(previous, || previous - 1).await.is_err());
        assert_eq!(
            next_boundary(previous, || previous + 1).await?,
            previous + 1
        );
        Ok(())
    }
}
