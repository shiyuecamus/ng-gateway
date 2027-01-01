//! Import a fixed register schedule through the real management workflow.
//! All channels start disabled. Only a separate reviewed activation permits
//! collection. The client cannot issue Modbus reads, writes or commissioning scans.
use super::{
    api, clock, id, json_response, lifecycle, multipart, post, publish, Goal, Host, Prepared,
};
use crate::commissioning_sheet;
use anyhow::{ensure, Context, Result as AnyhowResult};
use reqwest::header::CONTENT_TYPE;
use serde_json::{json, Value};
use std::{
    path::Path,
    str,
    time::{Duration, Instant},
};
use tokio::time::sleep;
use uuid::Uuid;

pub(super) async fn stage(
    host: &Host,
    driver: i32,
    lane: usize,
    port: u16,
    period: u32,
    units: u32,
) -> AnyhowResult<Prepared> {
    let before = lifecycle(host).await?;
    let begin = Instant::now();
    let path = format!("/api/channel?expected=new&request_id={}", Uuid::new_v4());
    let review=post(host,&path,json!({
        "name":format!("C_{lane}"),"driver_id":driver,"collection_type":1,"period":period,"status":1,
        "report_type":0,"connection_policy":{},
        "driver_config":{"connection":{"kind":"tcp","host":"127.0.0.1","port":port},
        "byteOrder":0,"wordOrder":0,"maxBatchRegisters":100,"maxGapRegisters":0,"maxGapBits":0,
        "maxPendingOperations":32,"maxPendingBytes":33554432}
    })).await?;
    let (_, initial) = publish(host, &review, Goal::Disabled).await?;
    let row = &initial["channels"][0];
    let channel = id(row, "channel_id")?;
    ensure!(row["desired"] == "1", "Not a new polling channel");
    let document = commissioning_sheet::polling(lane, units)?;
    let (kind, payload) = multipart("holding.xlsx", &document);
    let url = format!(
        "{}/api/channel/{channel}/import-device-points-review?request_id={}&expected={channel}@1",
        host.origin,
        Uuid::new_v4()
    );
    let result = host
        .auth(host.web.post(url))
        .header(CONTENT_TYPE, kind)
        .body(payload)
        .send()
        .await
        .map_err(|e| e.without_url())?;
    let (status, envelope) = json_response(result)
        .await
        .context("Modbus reviewed workbook")?;
    ensure!(
        status == 200 && envelope["code"] == 0,
        "Workbook refused HTTP {status}, reason {}",
        envelope["message"]
    );
    let review = &envelope["data"];
    let target = &review["channels"][0];
    ensure!(
        target["channel_id"] == channel
            && target["expected"] == "1"
            && target["target"] == "2"
            && target["points"]["added"] == units * 1000
            && target["devices"]["added"] == units
            && target["activation"] == "disabled"
            && review["reconnect_channels"] == json!([]),
        "Inconsistent polling preview {target}"
    );
    let imported = begin.elapsed();
    let (change, result) = publish(host, review, Goal::Disabled).await?;
    ensure!(
        result["channels"][0]["desired"] == "2",
        "Unexpected installed input"
    );
    let devices = api(host.get(&format!("/api/channel/{channel}/sub-devices"))).await?;
    let station = devices
        .as_array()
        .filter(|d| d.len() == units as usize)
        .and_then(|d| d.iter().find(|row| row["driver_config"]["slaveId"] == 1))
        .context("No first poll destination")?;
    Ok(Prepared {
        channel,
        device: id(station, "id")?,
        change,
        work: json!({"before":before,"bytes":document.len(),"import_review_us":imported.as_micros(),
            "publish_us":(begin.elapsed()-imported).as_micros()}),
    })
}

pub(super) async fn enable(host: &Host, station: &mut Prepared) -> AnyhowResult<()> {
    let started = Instant::now();
    let path = format!(
        "/api/channel/change-status?request_id={}&expected={}@2",
        Uuid::new_v4(),
        station.channel
    );
    let reply = host
        .auth(host.web.put(format!("{}{path}", host.origin)))
        .json(&json!({
            "id":station.channel,"status":0
        }))
        .send()
        .await
        .map_err(|e| e.without_url())?;
    let (status, review) = json_response(reply).await?;
    ensure!(
        status == 200
            && review["code"] == 0
            && review["data"]["channels"][0]["activation"] == "start",
        "Polling channel could not start: {status} {review}"
    );
    let (change, activated) = publish(host, &review["data"], Goal::Active).await?;
    let current = &activated["channels"][0];
    ensure!(
        current["channel_id"] == station.channel && current["applied"] == "3",
        "Mismatched polling activation"
    );
    station.change = change;
    station.work["activation_us"] = json!(started.elapsed().as_micros());
    station.work["after"] = lifecycle(host).await?;
    Ok(())
}

/// Freeze a common clock between actual polling phases before warm-up.
/// Use the second request of each block to exclude each connection's first
/// scan. The station retains the raw requests for independent replay.
pub(super) async fn origin(period_ms: u32, blocks: usize) -> AnyhowResult<u64> {
    let period = u64::from(period_ms) * 1_000_000;
    let limit = Instant::now() + Duration::from_secs(8);
    while !Path::new("poll-phases").try_exists()? {
        ensure!(Instant::now() < limit, "No completed calibration scans");
        sleep(Duration::from_millis(10)).await;
    }
    let bytes = super::local("poll-phases", 24_000)?;
    let mut phases = str::from_utf8(&bytes)?
        .lines()
        .map(|line| line.parse::<u64>().map(|at| at % period))
        .collect::<Result<Vec<_>, _>>()?;
    ensure!(phases.len() == blocks, "Incomplete calibration scans");
    phases.sort_unstable();
    phases.push(phases[0] + period);
    let gap = phases
        .windows(2)
        .max_by_key(|w| w[1] - w[0])
        .context("Empty phase space")?;
    let middle = (gap[0] + (gap[1] - gap[0]) / 2) % period;
    let earliest = clock() + 1_000_000_000;
    Ok(earliest + (period + middle - earliest % period) % period)
}

/// Apply a bounded management workload while ordinary register scans continue.
pub(super) async fn pages(host: &Host, devices: &[Prepared], start: u64) -> AnyhowResult<Value> {
    let mut sessions = Vec::with_capacity(100);
    for index in 0..100usize {
        let lane = index % devices.len();
        let page = 1 + ((index / devices.len()) % 10);
        let due = start + 5_000_000_000 + index as u64 * 200_000_000;
        sleep(Duration::from_nanos(due.saturating_sub(clock()))).await;
        let device = devices[lane].device;
        let path = format!("/api/point/page?page={page}&page_size=100&device_id={device}");
        let before = clock();
        let data = api(host.get(&path)).await?;
        let end = clock();
        let entries = data["records"]
            .as_array()
            .context("Missing paged poll selection")?;
        ensure!(
            data["page"] == page
                && data["page_size"] == 100
                && data["total"] == "1000"
                && data["pages"] == 10
                && entries.len() == 100
                && entries.iter().all(|s| s["device_id"] == device
                    && s["access_mode"] == 0
                    && s["data_type"] == 4),
            "Wrong page scope"
        );
        let keys = entries
            .iter()
            .map(|s| {
                json!({
                    "id":s["id"],"key":s["key"],"address":s["driver_config"]["address"]
                })
            })
            .collect::<Vec<_>>();
        sessions.push(json!({"channel":devices[lane].channel,"device":device,"page":page,"start_ns":before,"end_ns":end,"keys":keys}));
    }
    Ok(json!({"queries":sessions}))
}
