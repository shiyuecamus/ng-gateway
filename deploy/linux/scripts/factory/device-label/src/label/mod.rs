//! Validate the independent installation and access-point bindings without logging their contents.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt::Write as _, net::Ipv4Addr, num::NonZeroU16};
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

pub(super) struct Request<'a> {
    pub(super) serial: &'a str,
    pub(super) port: NonZeroU16,
    pub(super) ap: &'a str,
    pub(super) host: &'a str,
    pub(super) installation: &'a str,
    pub(super) admin: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    installation_id: Uuid,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Credential {
    #[serde(skip_serializing)]
    installation_id: Uuid,
    username: String,
    password: String,
}

impl Drop for Credential {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

#[derive(Serialize)]
struct Binding<'a> {
    serial: &'a str,
    installation_id: Uuid,
    ssid: &'a str,
}

#[derive(Serialize)]
struct Label<'a> {
    #[serde(flatten)]
    binding: Binding<'a>,
    wifi_qr: &'a str,
    management_url: String,
    bootstrap_admin: Credential,
}

/// Keep private bytes separate from the single public line. Neither object implements Debug.
pub(super) struct Record {
    pub(super) private: Zeroizing<String>,
    pub(super) public: String,
}

const INVALID: &str = "Invalid commissioning material";

fn fields<'a>(body: &'a str, wanted: &[&str]) -> Result<BTreeMap<&'a str, &'a str>, &'static str> {
    let mut result = BTreeMap::new();
    for line in body.lines() {
        let Some((key, raw)) = line.split_once('=') else {
            continue;
        };
        if !wanted.contains(&key) {
            continue;
        }
        let value = raw
            .strip_prefix('"')
            .and_then(|part| part.strip_suffix('"'))
            .unwrap_or(raw);
        if value.is_empty()
            || value.chars().any(char::is_control)
            || result.insert(key, value).is_some()
        {
            return Err(INVALID);
        }
    }
    if result.len() != wanted.len() {
        return Err(INVALID);
    }
    Ok(result)
}

fn qr(value: &str) -> Zeroizing<String> {
    let mut output = Zeroizing::new(String::with_capacity(value.len() * 2));
    for c in value.chars() {
        if matches!(c, '\\' | ';' | ',' | '"' | ':') {
            output.push('\\');
        }
        output.push(c);
    }
    output
}

pub(super) fn valid_serial(serial: &str) -> bool {
    let mut bytes = serial.bytes();
    serial.len() <= 64
        && bytes.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && bytes.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

/// Parse literal assignments only. No shell expansion or device-directed network requests.
pub(super) fn issue(request: Request<'_>) -> Result<Record, &'static str> {
    if !valid_serial(request.serial) {
        return Err("Invalid serial");
    }
    let ap = fields(request.ap, &["AP_IFACE", "AP_IP"])?;
    let host = fields(
        request.host,
        &["interface", "ssid", "wpa_passphrase", "ap_isolate"],
    )?;
    if host["interface"] != ap["AP_IFACE"] || host["ap_isolate"] != "1" {
        return Err(INVALID);
    }
    let address: Ipv4Addr = ap["AP_IP"].parse().map_err(|_| INVALID)?;
    let password = host["wpa_passphrase"];
    let ssid = host["ssid"];
    if ssid.len() > 32
        || password.len() != 48
        || !password
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
    {
        return Err(INVALID);
    }
    let marker: Marker = serde_json::from_str(request.installation).map_err(|_| INVALID)?;
    let credential: Credential = serde_json::from_str(request.admin).map_err(|_| INVALID)?;
    if marker.installation_id.is_nil()
        || credential.installation_id != marker.installation_id
        || credential.username.is_empty()
        || credential.password.is_empty()
    {
        return Err(INVALID);
    }
    let mut payload = Zeroizing::new(String::with_capacity(160));
    write!(
        &mut payload,
        "WIFI:T:WPA;S:{};P:{};;",
        qr(ssid).as_str(),
        qr(password).as_str()
    )
    .map_err(|_| INVALID)?;
    let binding = Binding {
        serial: request.serial,
        installation_id: marker.installation_id,
        ssid,
    };
    let public = serde_json::to_string(&binding).map_err(|_| INVALID)?;
    let label = Label {
        binding,
        wifi_qr: &payload,
        management_url: format!("http://{address}:{}/", request.port),
        bootstrap_admin: credential,
    };
    let mut private = Zeroizing::new(serde_json::to_string_pretty(&label).map_err(|_| INVALID)?);
    private.push('\n');
    Ok(Record { private, public })
}

#[cfg(test)]
#[path = "../../tests/unit/label_material.rs"]
mod tests;
