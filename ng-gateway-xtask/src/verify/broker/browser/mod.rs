//! Give each MQTT journey an isolated Mosquitto listener and the image's official clients.
use super::{
    observer::{self, Reader},
    routing::{message, Subject},
    Broker, Session,
};
use crate::{
    build_artifacts,
    verify::{
        abi::digest,
        evidence::{self, decode, valid_hash},
        execution::{CommandSpec, RunContext},
        iec61850,
        peers::{Audience, NATIVE_BROKER},
        terminal::TerminalState,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

mod traffic;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(variant_identifier, rename_all = "kebab-case")]
pub(in crate::verify) enum Purpose {
    Modbus,
    Iec104,
    DeviceRpc,
    GatewayRpc,
}

impl Serialize for Purpose {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl From<Purpose> for Subject {
    fn from(role: Purpose) -> Self {
        match role {
            Purpose::DeviceRpc => Self::DeviceRpc,
            Purpose::GatewayRpc => Self::GatewayRpc,
            Purpose::Modbus | Purpose::Iec104 => Self::Telemetry,
        }
    }
}

impl Purpose {
    fn name(self) -> &'static str {
        match self {
            Self::Modbus => "modbus",
            Self::Iec104 => "iec104",
            Self::DeviceRpc => "device-rpc",
            Self::GatewayRpc => "gateway-rpc",
        }
    }
}

/// Only the server leaf and key enter this disposable container. The application receives the CA.
fn credentials(dir: &Path, run: &RunContext) -> AnyhowResult<PathBuf> {
    let (openssl, _) = iec61850::openssl(dir, run)?;
    let sha = digest(&openssl)?;
    let invoke = |stem: &str, args: &[&str]| -> AnyhowResult<()> {
        let mut cmd = CommandSpec::new(&openssl, dir, Duration::from_secs(15))?;
        cmd.command().args(args);
        cmd.run(run, &dir.join(stem), &[])?.require_success()
    };
    invoke(
        "ca",
        &[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-noenc",
            "-sha256",
            "-keyout",
            "root-key.pem",
            "-out",
            "root.pem",
            "-days",
            "2",
            "-subj",
            "/CN=Isolated MQTT reference",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
        ],
    )?;
    invoke(
        "request",
        &[
            "req",
            "-new",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-noenc",
            "-keyout",
            "server-key.pem",
            "-out",
            "request.pem",
            "-subj",
            "/CN=ied.example.test",
        ],
    )?;
    fs::write(dir.join("server.ext"),"basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:ied.example.test\n")?;
    invoke(
        "leaf",
        &[
            "x509",
            "-req",
            "-in",
            "request.pem",
            "-CA",
            "root.pem",
            "-CAkey",
            "root-key.pem",
            "-CAcreateserial",
            "-days",
            "1",
            "-sha256",
            "-extfile",
            "server.ext",
            "-out",
            "server.pem",
        ],
    )?;
    invoke(
        "check",
        &[
            "verify",
            "-CAfile",
            "root.pem",
            "-purpose",
            "sslserver",
            "-verify_hostname",
            "ied.example.test",
            "server.pem",
        ],
    )?;
    for name in ["root-key.pem", "server-key.pem"] {
        ensure!(
            dir.join(name).metadata()?.permissions().mode() & 0o077 == 0,
            "Unprotected temporary broker key"
        );
    }
    ensure!(digest(&openssl)? == sha, "Changed OpenSSL");
    fs::remove_file(dir.join("root-key.pem"))?;
    Ok(dir.join("root.pem"))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::verify) struct Binding {
    id: String,
    owner: String,
    image_id: String,
    port: u16,
    ca: Option<PathBuf>,
    stream: PathBuf,
}

type Services = BTreeMap<Purpose, Binding>;

pub(in crate::verify) fn bind(
    command: &mut Command,
    services: &Services,
    dir: &Path,
) -> AnyhowResult<()> {
    command
        .env("NG_GATEWAY_MQTT_SERVICES", serde_json::to_string(services)?)
        .env(
            "NG_GATEWAY_MQTT_OBSERVATIONS",
            dir.join("mqtt-observations"),
        );
    Ok(())
}

fn listener(session: &Session<'_>, run: &RunContext, ca: Option<PathBuf>) -> AnyhowResult<Binding> {
    let (details, _) = session
        .owner
        .command(run, &["container", "inspect", &session.id], 15)?;
    let [actual]: [Value; 1] = decode(details.as_bytes())?;
    let port = session.address.port();
    let published = if ca.is_some() { "8883/tcp" } else { "1883/tcp" };
    let ports = &actual["NetworkSettings"]["Ports"];
    ensure!(
        session.owner.owned(run)?.as_ref() == Some(&session.id)
            && actual["Config"]["Image"] == NATIVE_BROKER
            && actual["State"]["Running"] == true
            && actual["HostConfig"]["Privileged"] == false
            && actual["HostConfig"]["NetworkMode"] != "host"
            && ports[published] == json!([{"HostIp":"127.0.0.1","HostPort":port.to_string()}])
            && ports
                .as_object()
                .is_some_and(|map| map.iter().all(|(name, v)| name == published || v.is_null())),
        "Unexpected broker listener or image"
    );
    Ok(Binding {
        id: session.id.clone(),
        owner: session.owner.name.clone(),
        image_id: session.owner.image_id.clone(),
        port,
        ca,
        stream: session
            .owner
            .work
            .join(Reader::Browser.name())
            .with_extension("stdout"),
    })
}

fn next<T, F>(
    root: &Path,
    run: &RunContext,
    roles: &[Purpose],
    services: &mut Services,
    client: F,
) -> AnyhowResult<(T, BTreeMap<Purpose, Value>)>
where
    F: FnOnce(&Services, &str) -> AnyhowResult<T>,
{
    let (&role, remaining) = roles.split_first().context("No registered MQTT role")?;
    let dir = root.join(format!("mqtt-{}", role.name()));
    let mut owner = Broker::inspect(&dir, NATIVE_BROKER, run)?;
    owner.tls = role == Purpose::DeviceRpc;
    let ca = owner.tls.then(|| credentials(&dir, run)).transpose()?;
    owner.serve(run, |session| {
        session.ready(run)?;
        let binding = listener(session, run, ca.clone())?;
        ensure!(
            services
                .values()
                .all(|value| value.id != binding.id && value.port != binding.port)
                && services.insert(role, binding).is_none(),
            "Duplicate MQTT owner"
        );
        let (((result,mut terminals),ui),subscriber)=observer::with_client(&dir,session,role.into(),Reader::Audit,run,||{
            observer::with_client(&dir,session,role.into(),Reader::Browser,run,||{
                if remaining.is_empty(){
                    Ok((client(services,&owner.endpoint)?,BTreeMap::new()))
                } else {
                    next(root,run,remaining,services,client)
                }
            })
        })?;
        let after = listener(session, run, ca.clone())?;
        ensure!(
            after.id == services[&role].id && after.port == services[&role].port,
            "Changed MQTT listener"
        );
        let logs = session.logs(run)?;
        let facts = review_logs(role, &logs)?;
        let observed=root.join("mqtt-observations").join(format!("{}.json",role.name()));
        let controls=if role==Purpose::GatewayRpc {
            evidence::read_json::<Value>(&root.join("mqtt-observations/control-effects.json"))?
        } else {Value::Null};
        let payloads=traffic::review(role,&logs,&subscriber.log.as_ref().context("No audit stream")?.path,
            &ui.log.as_ref().context("No UI stream")?.path,&observed,&after.id,&controls)?;
        terminals.insert(
            role,
            json!({"image":NATIVE_BROKER,"identity":after,"traffic":facts,"subscriber":subscriber,"browser_subscriber":ui,"observations":payloads,"control":controls}),
        );
        Ok((result, terminals))
    })
}

pub(in crate::verify) fn serve<T>(
    dir: &Path,
    run: &RunContext,
    roles: &[Purpose],
    client: impl FnOnce(&Services, &str) -> AnyhowResult<T>,
) -> AnyhowResult<(T, BTreeMap<Purpose, Value>)> {
    let out = dir.join("mqtt-observations");
    fs::create_dir(&out)?;
    let result = next(dir, run, roles, &mut Services::new(), client)?;
    ensure!(
        fs::read_dir(&out)?.count()
            == roles.len() + usize::from(roles.contains(&Purpose::GatewayRpc)),
        "Unexpected MQTT browser evidence"
    );
    Ok(result)
}

/// Match each event to an actual broker-side QoS 1 packet, including the self-delivered RPC response.
fn review_logs(role: Purpose, logs: &str) -> AnyhowResult<Value> {
    let (client, topic) = match role {
        Purpose::Modbus | Purpose::Iec104 => ("time-output", "v1/gateway/telemetry"),
        Purpose::DeviceRpc => ("app-trust", "v1/devices/me/rpc/response/"),
        Purpose::GatewayRpc => ("tb-iec-e2e", "v1/gateway/rpc"),
    };
    let rows = logs
        .lines()
        .map(|line| {
            if let Some((stamp, body)) = line.split_once(": ") {
                if stamp.parse::<u64>().is_ok() {
                    return body;
                }
            }
            line
        })
        .collect::<Vec<_>>();
    ensure!(
        rows.contains(&"mosquitto version 2.0.22 running"),
        "Unexpected MQTT Broker"
    );
    let connected = |name: &str| {
        rows.iter()
            .filter(|line| {
                line.starts_with("New client connected from ")
                    && line.contains(&format!(" as {name} ("))
            })
            .count()
    };
    let subscribed = |name: &str, filter: &str| {
        rows.iter()
            .any(|line| **line == format!("{name} 1 {filter}"))
    };
    ensure!(
        connected(client) > 0
            && subscribed(client, "v1/gateway/rpc")
            && subscribed(client, "v1/devices/me/rpc/request/+"),
        "Missing application subscriptions"
    );
    let mut sent = BTreeMap::new();
    let mut echoed = BTreeMap::new();
    let mut acked = Vec::new();
    let mut consumed = Vec::new();
    let mut received = Vec::new();
    let mut observed = BTreeMap::new();
    let mut triggered = Vec::new();
    let mut issued = BTreeMap::new();
    let mut tls_refusal = false;

    for &line in &rows {
        if line.contains("alert unknown ca")
            || line.contains("alert bad certificate")
            || line.contains("alert certificate unknown")
        {
            tls_refusal = true;
        }
        if let Some(packet) = line.strip_prefix(&format!("Received PUBLISH from {client} ")) {
            if packet.contains(&format!("'{topic}")) {
                let (id, size) = message(packet)?;
                ensure!(sent.insert(id, size).is_none(), "Repeated publisher packet");
            }
        }
        if let Some(packet) = line.strip_prefix(&format!("Sending PUBACK to {client} (m")) {
            let id = packet
                .strip_suffix(", rc0)")
                .context("MQTT publish was rejected")?
                .parse::<u16>()?;
            if let Some(size) = sent.remove(&id) {
                acked.push((id, size));
            }
        }
        if let Some(packet) = line.strip_prefix("Received PUBLISH from ng-request-") {
            let (request, frame) = packet.split_once(' ').context("Missing request client")?;
            let (id, size) = message(frame)?;
            ensure!(
                issued.insert((request, id), size).is_none(),
                "Duplicate original request"
            );
        }
        if let Some(packet) = line.strip_prefix("Sending PUBACK to ng-request-") {
            let (request, packet) = packet
                .split_once(" (m")
                .context("Missing request acknowledgement")?;
            let id = packet
                .strip_suffix(", rc0)")
                .context("Rejected request")?
                .parse::<u16>()?;
            let size = issued
                .remove(&(request, id))
                .context("Foreign request PUBACK")?;
            triggered.push((request.parse::<u32>()?, size));
        }
        if role == Purpose::GatewayRpc {
            if let Some(packet) = line.strip_prefix(&format!("Sending PUBLISH to {client} ")) {
                if packet.contains("'v1/gateway/rpc'") {
                    let (id, size) = message(packet)?;
                    ensure!(
                        echoed.insert(id, size).is_none(),
                        "Duplicate routed request or response"
                    );
                }
            }
            if let Some(packet) =
                line.strip_prefix(&format!("Received PUBACK from {client} (Mid: "))
            {
                let id = packet
                    .strip_suffix(", RC:0)")
                    .context("Application refused delivery")?
                    .parse::<u16>()?;
                if let Some(size) = echoed.remove(&id) {
                    received.push((id, size));
                }
            }
        }
        if let Some(packet) = line.strip_prefix("Sending PUBLISH to ng-observer ") {
            let (id, size) = message(packet)?;
            ensure!(
                observed.insert(id, size).is_none(),
                "Repeated observer delivery"
            );
        }
        if let Some(packet) = line.strip_prefix("Received PUBACK from ng-observer (Mid: ") {
            let id = packet
                .strip_suffix(", RC:0)")
                .context("Observer refused message")?
                .parse::<u16>()?;
            let size = observed
                .remove(&id)
                .context("Unknown observer acknowledgement")?;
            consumed.push((id, size));
        }
    }
    ensure!(
        sent.is_empty()
            && echoed.is_empty()
            && issued.is_empty()
            && !acked.is_empty()
            && !consumed.is_empty(),
        "Missing broker confirmation"
    );
    match role {
        Purpose::GatewayRpc => {
            ensure!(
                connected(client) == 1,
                "Wrong number of gateway RPC connections"
            );
            ensure!(
                triggered.iter().map(|(id, _)| *id).eq(traffic::GATEWAY_IDS),
                "Missing or reordered gateway RPC, including its pre-grant denial"
            );
            ensure!(
                acked.len() == triggered.len()
                    && observed.is_empty()
                    && consumed
                        .iter()
                        .map(|v| v.1)
                        .eq(received.iter().map(|v| v.1)),
                "Missing gateway RPC response, consumer PUBACK or application self-delivery"
            );
            let directions = triggered.iter().zip(&acked).flat_map(|(a, b)| [a.1, b.1]);
            ensure!(
                directions.eq(received.iter().map(|v| v.1)),
                "Wrong forwarded RPC frame"
            );
        }
        Purpose::DeviceRpc => ensure!(
            tls_refusal
                && connected("system-trust") == 0
                && connected(client) == 1
                && connected("installation-app-trust") == 1
                && subscribed("installation-app-trust", "v1/devices/me/rpc/request/+")
                && triggered.iter().map(|(id, _)| *id).eq([61, 62])
                && acked.len() == 2
                && consumed.len() == 2
                && observed.is_empty()
                && consumed.iter().map(|v| v.1).eq(acked.iter().map(|v| v.1)),
            "TLS isolation or device RPC missing"
        ),
        Purpose::Modbus | Purpose::Iec104 => ensure!(
            consumed.len() >= 2 && acked.len() >= consumed.len() && triggered.is_empty(),
            "Missing monitored telemetry"
        ),
    }
    Ok(
        json!({"client":client,"accepted":acked,"published":triggered,"application_received":received,
        "observer_received":consumed,"tls_refusal":tls_refusal}),
    )
}

/// Each consumer terminal has its own process and stdout. Do not infer one client's MID
/// from a different subscriber or the application publisher.
pub(in crate::verify) fn verify(data: &Value, audience: Audience) -> AnyhowResult<()> {
    let roles: &[Purpose] = match audience {
        Audience::Browser => &[
            Purpose::GatewayRpc,
            Purpose::DeviceRpc,
            Purpose::Modbus,
            Purpose::Iec104,
        ],
        Audience::Delivery => &[Purpose::Modbus],
        Audience::Collection => {
            ensure!(data.get("mqtt").is_none(), "Unexpected broker lease");
            return Ok(());
        }
    };
    let group = data["mqtt"].as_object().context("Missing MQTT observers")?;
    ensure!(group.len() == roles.len(), "Unexpected broker count");
    let mut leases = BTreeSet::new();
    let mut ports = BTreeSet::new();
    let mut streams = BTreeSet::new();
    for &role in roles {
        let proof = group.get(role.name()).context("No MQTT proof for role")?;
        let binding = Binding::deserialize(&proof["identity"])?;
        let observations = &proof["observations"];
        let journey = observations["journey"]
            .as_str()
            .context("Untied MQTT browser evidence")?;
        let row = &data["journeys"][journey];
        let expected = match role {
            Purpose::DeviceRpc => (
                "iec61850-thingsboard.spec.ts",
                "ThingsBoard loaded plugin isolates App and process trust",
            ),
            Purpose::GatewayRpc => (
                "iec61850-thingsboard.spec.ts",
                "ThingsBoard point RPC reaches IEC CO once per business intent",
            ),
            Purpose::Modbus => ("time-semantics.spec.ts", "native modbus "),
            Purpose::Iec104 => ("time-semantics.spec.ts", "native iec104 "),
        };
        ensure!(
            row["file"] == expected.0
                && row["title"]
                    .as_str()
                    .is_some_and(|t| t.starts_with(expected.1))
                && row["status"] == "passed"
                && row["retry"] == 0
                && proof["image"] == NATIVE_BROKER
                && binding.port > 0
                && ports.insert(binding.port)
                && binding.ca.is_some() == (role == Purpose::DeviceRpc)
                && binding.owner.starts_with("ng-sdk-")
                && build_artifacts::is_sha256(&binding.id)
                && leases.insert(binding.id.clone())
                && binding
                    .image_id
                    .strip_prefix("sha256:")
                    .is_some_and(build_artifacts::is_sha256),
            "Reused or unregistered MQTT service"
        );
        for (field, reader) in [
            ("subscriber", Reader::Audit),
            ("browser_subscriber", Reader::Browser),
        ] {
            let process = &proof[field];
            let argv = Vec::<String>::deserialize(&process["argv"])?;
            let expected = observer::arguments(role.into(), reader);
            ensure!(
                TerminalState::read_command(process)? == TerminalState::Passed
                    && argv.len() == expected.len() + 5
                    && Path::new(&argv[0]).ends_with("docker")
                    && argv[1] == "--host"
                    && argv[2].starts_with("unix:///")
                    && argv[3] == "exec"
                    && argv[4] == binding.id
                    && argv[5..] == expected
                    && valid_hash(&process["log"]["sha256"])
                    && streams.insert(
                        process["log"]["path"]
                            .as_str()
                            .context("Missing stream path")?
                    )
                    && process["log"]["bytes"]
                        .as_u64()
                        .is_some_and(|n| n > 0 && n <= observer::CLIENT_LOG_BYTES)
                    && (reader != Reader::Browser
                        || process["log"]["path"] == json!(binding.stream)),
                "Incomplete MQTT observer terminal"
            );
        }
        traffic::verify(
            role,
            &observations["routes"],
            &proof["traffic"],
            proof
                .get("control")
                .context("Missing broker control projection")?,
        )?;
    }
    Ok(())
}
