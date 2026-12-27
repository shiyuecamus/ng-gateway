//! Historical ThingsBoard telemetry is read independently of the MQTT broker.
//! No live widgets, aggregated values or arbitrary user-supplied URLs are accepted.

use ng_gateway_sdk::{
    capability::Context,
    delivery::readback::{unavailable, Locator, Observation, Request},
    error::NorthwardResult,
};
use reqwest::{header::HeaderValue, redirect::Policy, Certificate, Client, StatusCode, Url};
use serde::Deserialize;
use serde_json::{value::RawValue, Value};
use std::{collections::BTreeMap, time::Instant};
use tokio::{
    runtime::{Handle, RuntimeFlavor},
    sync::Semaphore,
    task,
};
use zeroize::Zeroizing;

static READERS: Semaphore = Semaphore::const_new(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials<'a> {
    api_key: &'a str,
    trusted_ca_pem: Option<String>,
}

#[derive(Deserialize)]
struct Row<'a> {
    ts: i64,
    #[serde(borrow)]
    value: &'a RawValue,
}

fn history(body: &[u8], key: &str, time: i64) -> NorthwardResult<Observation> {
    let mut groups: BTreeMap<String, Vec<Row<'_>>> =
        serde_json::from_slice(body).map_err(|_| unavailable())?;
    let Some((recorded_key, rows)) = groups.remove_entry(key) else {
        return Ok(Observation::Absent);
    };
    if !groups.is_empty() || rows.len() > 4 {
        return Ok(Observation::Ambiguous);
    }
    let mut matches = rows.into_iter().filter(|row| row.ts == time);
    let Some(row) = matches.next() else {
        return Ok(Observation::Absent);
    };
    if matches.next().is_some() {
        return Ok(Observation::Ambiguous);
    }
    let value: Value = serde_json::from_str(row.value.get()).map_err(|_| unavailable())?;
    let value = if let Some(encoded) = value.as_str() {
        serde_json::from_str(encoded).map_err(|_| unavailable())?
    } else {
        value
    };
    Ok(Observation::Telemetry {
        key: recorded_key,
        time: row.ts,
        value,
    })
}

pub(super) async fn read(query: Request, context: &Context) -> NorthwardResult<Observation> {
    context.check()?;
    let _permit = READERS.try_acquire().map_err(|_| unavailable())?;
    let reader = query.reader;
    let maximum = reader.max_bytes as usize;
    let _memory = context
        .allocation_budget()
        .reserve(1024 * 1024 + maximum * 16)
        .ok_or_else(unavailable)?;
    let Locator::ThingsBoard { key, ts } = query.locator else {
        return Err(unavailable());
    };
    let id = reader.entity.ok_or_else(unavailable)?;
    let mut url = Url::parse(&reader.endpoint).map_err(|_| unavailable())?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || key.is_empty()
        || key.len() > 256
        || key.contains(',')
        || Handle::current().runtime_flavor() != RuntimeFlavor::MultiThread
    {
        return Err(unavailable());
    }
    url.set_path(&format!(
        "/api/plugins/telemetry/DEVICE/{id}/values/timeseries"
    ));
    let (authorization, anchor) = task::block_in_place(|| {
        let secret = Zeroizing::new(reader.credential()?.ok_or_else(unavailable)?);
        let credentials: Credentials<'_> =
            serde_json::from_slice(&secret).map_err(|_| unavailable())?;
        let key = credentials.api_key;
        let anchor = credentials
            .trusted_ca_pem
            .map(|pem| Certificate::from_pem(pem.as_bytes()))
            .transpose()
            .map_err(|_| unavailable())?;
        if key.is_empty() || key.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(unavailable());
        }
        let encoded = Zeroizing::new(format!("ApiKey {key}"));
        let mut header = HeaderValue::from_str(&encoded).map_err(|_| unavailable())?;
        header.set_sensitive(true);
        Ok::<_, ng_gateway_sdk::error::NorthwardError>((header, anchor))
    })?;
    let client = Client::builder()
        .no_proxy()
        .https_only(true)
        .redirect(Policy::none());
    let client = match anchor {
        Some(ca) => client.tls_certs_only([ca]),
        None => client,
    }
    .timeout(context.deadline().saturating_duration_since(Instant::now()))
    .build()
    .map_err(|_| unavailable())?;
    url.query_pairs_mut()
        .append_pair("keys", &key)
        .append_pair("agg", "NONE")
        .append_pair("limit", "4")
        .append_pair("orderBy", "ASC")
        .append_pair("startTs", &ts.saturating_sub(1).to_string())
        .append_pair("endTs", &ts.saturating_add(1).to_string());
    let request = client.get(url).header("X-Authorization", authorization);
    context.check()?;
    let mut response = request.send().await.map_err(|_| unavailable())?;
    match response.status() {
        StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => return Ok(Observation::Forbidden),
        StatusCode::NOT_FOUND => return Ok(Observation::Absent),
        StatusCode::OK => {}
        _ => return Err(unavailable()),
    }
    if response
        .content_length()
        .is_some_and(|n| n > maximum as u64)
    {
        return Err(unavailable());
    }
    let mut data = Vec::with_capacity(maximum);
    while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
        context.check()?;
        if data.len() + chunk.len() > maximum {
            return Err(unavailable());
        }
        data.extend_from_slice(&chunk);
    }
    history(&data, &key, ts)
}
