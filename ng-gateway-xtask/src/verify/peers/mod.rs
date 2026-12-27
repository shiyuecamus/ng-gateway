//! Keep real protocol fixtures alive until their consumer has produced a terminal.
use super::{
    broker::Broker,
    cases,
    evidence::read_json,
    execution::{CommandSpec, ProcessOutcome, RunContext, ServiceExit},
    peer::Peer,
    receipts, terminal,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    fs::{self, DirBuilder},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
    thread,
    time::Duration,
};

pub(super) mod modbus;
mod native;
pub(super) mod prepare;
pub(super) mod runtime;
pub(super) mod source;

/// This set is closed. Historical vector generators are data inputs, never live peers.
#[derive(
    Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Deserialize, serde::Serialize,
)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Reference {
    Cjt188,
    Dlt645,
    Mc,
    OpcuaServer,
    OpcuaControl,
    OpcuaTime,
    Mms,
    Kafka,
    Pulsar,
}

impl Reference {
    pub(super) fn script(self) -> &'static str {
        match self {
            Self::Cjt188 => "ng-gateway-southward/cjt188/tests/fixtures/manual_peer.py",
            Self::Dlt645 => "ng-gateway-southward/dlt645/tests/fixtures/manual_peer.py",
            Self::Mc => "ng-gateway-southward/mc/tests/fixtures/vendor_peer.py",
            Self::Mms => "ng-gateway-protocols/iec61850/tests/fixtures/run_named_type_proxy.py",
            Self::OpcuaServer => {
                "ng-gateway-ui/apps/web-antd/tests/e2e/fixtures/opcua_subscription_peer.py"
            }
            Self::OpcuaControl | Self::OpcuaTime => {
                "ng-gateway-ui/apps/web-antd/tests/e2e/fixtures/opcua_time_probe.py"
            }
            Self::Kafka | Self::Pulsar => {
                "ng-gateway-ui/apps/web-antd/tests/e2e/fixtures/broker_time_probe.py"
            }
        }
    }

    /// Frozen pre-commissioning inputs. The original revision remains independently
    /// addressable for review. It cannot be presented as a current observer.
    fn historical_source(self) -> &'static str {
        match self {
            Self::Cjt188 => "accf4c10cde7a2d8dbfdd3ff224f963d9fffa0f6b49cd208efff69b80c69be34",
            Self::Dlt645 => "b8a96c9afaa2b231bda6a7109218cab8a61a959a0900e5d0289c2731f31356fc",
            Self::Mc => "ff2b0235502faf15097481f99c944fba62c08fff6a2f123e12eb987bc8055d5a",
            Self::Mms => "865e3a4805e1dba18123c8b9c939a828526fd6374d7397e22e8347ef98fde3e4",
            Self::OpcuaServer => "f26dfa75f564eb753db14e5caf1a1b9c19c69e86da631bf59496b814b4e3309b",
            Self::OpcuaControl | Self::OpcuaTime => {
                "72ebbce05da4e27f80a568151ae9c7402f3e402a44f8d6be87463f56da9ed40f"
            }
            Self::Kafka | Self::Pulsar => {
                "7da53c371d9662760b3f2961bc846b87c4f42ecef92d2ec17d789ca8d3237aae"
            }
        }
    }

    /// Approved observers pin actual service evidence separately from browser cases.
    /// The corresponding protocol changes are recorded in independent-protocol-peers.md.
    pub(super) fn source(self) -> &'static str {
        match self {
            Self::OpcuaServer => "13fa45a162d189f29ed453297a72c819aa5e07b638500ea959519cf33dc5fb3e",
            Self::OpcuaControl | Self::OpcuaTime => {
                "6edebc9077590b871aea3ec15a373bf6bb3dbb4af6486f8e1f9efb44dec388a7"
            }
            Self::Kafka | Self::Pulsar => {
                "9ebd691b82567fb3b8d919413a7b07b726c0f0e193b513fa50eab01b79d338c9"
            }
            Self::Cjt188 | Self::Dlt645 | Self::Mc | Self::Mms => self.historical_source(),
        }
    }

    pub(super) fn interpreter(self) -> &'static str {
        match self {
            Self::Cjt188 | Self::Dlt645 => "NG_GATEWAY_MANUAL_PYTHON",
            Self::Mc => "NG_MC_REFERENCE_PYTHON",
            Self::Mms => "NG_IEC61850_NAMED_TYPE_PYTHON",
            Self::OpcuaServer => "NG_A4_OPCUA_PYTHON",
            Self::OpcuaControl => "NG_CONTROL_OPCUA_PYTHON",
            Self::OpcuaTime => "NG_TIME_OPCUA_PYTHON",
            Self::Kafka | Self::Pulsar => "NG_TIME_BROKER_PYTHON",
        }
    }

    fn script_path_variable(self) -> Option<&'static str> {
        match self {
            Self::Cjt188 => Some("NG_CJT188_REFERENCE_PEER"),
            Self::Dlt645 => Some("NG_DLT645_REFERENCE_PEER"),
            Self::Mc => Some("NG_MC_REFERENCE_PEER"),
            Self::Mms
            | Self::OpcuaServer
            | Self::OpcuaControl
            | Self::OpcuaTime
            | Self::Kafka
            | Self::Pulsar => None,
        }
    }

    fn distribution(self) -> Option<&'static str> {
        match self {
            Self::Cjt188 | Self::Dlt645 | Self::Mc => None,
            Self::Mms => Some("pyasn1"),
            Self::OpcuaServer | Self::OpcuaControl | Self::OpcuaTime => Some("asyncua"),
            Self::Kafka => Some("kafka-python"),
            Self::Pulsar => Some("pulsar-client"),
        }
    }
}

/// A verification job must never enable unrelated reference programs.
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Audience {
    Browser,
    Collection,
    Delivery,
}

impl Audience {
    pub(super) fn roles(self) -> &'static [Reference] {
        match self {
            Self::Browser => &[
                Reference::Cjt188,
                Reference::Dlt645,
                Reference::Mc,
                Reference::Mms,
                Reference::OpcuaControl,
                Reference::OpcuaServer,
                Reference::OpcuaTime,
                Reference::Kafka,
                Reference::Pulsar,
            ],
            Self::Collection => &[
                Reference::Cjt188,
                Reference::Dlt645,
                Reference::Mc,
                Reference::OpcuaServer,
            ],
            Self::Delivery => &[Reference::OpcuaTime, Reference::Kafka, Reference::Pulsar],
        }
    }
}

/// Offline historical encoders are never launchable through a live audience.
pub(super) const ENCODERS: [(&str, &str); 2] = [
    (
        "ng-gateway-protocols/iec61850/tests/fixtures/generate_association_vectors.py",
        "c0a809962af2843d0ce1a8075314293ef152641e05c2ae8ec8c19e9e3fd132f3",
    ),
    (
        "ng-gateway-protocols/iec61850/tests/fixtures/generate_named_type_vectors.py",
        "df8b48cb4fda8895bd3357e45d36bb774ad9c4806fcb18859e6f658471ac20ab",
    ),
];

pub(crate) const NATIVE_BROKER: &str =
    "eclipse-mosquitto@sha256:49175e3b4f7609389193c86525f3f235b236b0843cae27960a62fad6649eeebf";
const MATERIAL: &str = "retain_signed_fixture_through_native_material_verification";

pub(super) fn await_file(run: &RunContext, path: &Path, wait: Duration) -> AnyhowResult<Value> {
    let budget = run.bounded(wait)?;
    while !path.try_exists()? {
        budget
            .check_active()
            .with_context(|| format!("No observed readiness at {}", path.display()))?;
        thread::sleep(Duration::from_millis(10));
    }
    run.check_active()?;
    read_json(path)
}

/// The held marker must contain the original broker's wire identifier.
pub(super) fn held_puback(
    peer: &Peer,
    dir: &Path,
    run: &RunContext,
    mut client: CommandSpec,
) -> AnyhowResult<ProcessOutcome> {
    let broker = Broker::inspect(&dir.join("broker"), NATIVE_BROKER, run)?;
    broker.serve(run, |session| {
        session.ready(run)?;
        let relay = dir.join("ack");
        fs::create_dir(&relay)?;
        let mut command = peer.command(&relay, Duration::from_secs(135))?;
        command.command().arg("hold-puback");
        let port = session.address.port();
        let seen = relay.join("publish-seen");
        let release = relay.join("release-puback");
        let ((observed, pid), stopped) = command.with_service(
            run,
            &relay.join("relay"),
            &serde_json::to_vec(&json!({"broker_port":port}))?,
            ServiceExit::Success,
            |scope, pid| {
                let ready = await_file(scope, &relay.join("ready.json"), Duration::from_secs(5))?;
                let selected: u16 = serde_json::from_value(ready["port"].clone())?;
                ensure!(
                    selected != 0
                        && selected != port
                        && ready["pid"] == pid
                        && ready["broker_port"] == port,
                    "Unrelated MQTT relay endpoint"
                );
                client
                    .command()
                    .env("NG_TEST_THINGSBOARD_MQTT_PORT", selected.to_string())
                    .env("NG_TEST_MQTT_PUBLISH_SEEN", &seen)
                    .env("NG_TEST_MQTT_RELEASE_PUBACK", &release);
                let result = client.run(scope, &dir.join("command"), &[])?;
                result.require_success()?;
                Ok((result, pid))
            },
        )?;
        receipts::terminal(
            &relay.join("terminal.json"),
            &serde_json::to_value(&stopped)?,
        )?;
        let report: Value = read_json(&stopped.log.context("No relay terminal")?.path)?;
        ensure!(
            seen.symlink_metadata()?.is_file()
                && seen.metadata()?.len() == 2
                && release.symlink_metadata()?.is_file()
                && release.metadata()?.len() == 8
                && fs::read(&release)? == b"release\n",
            "Missing observed and released PUBACK"
        );
        let id = u16::from_be_bytes(fs::read(&seen)?.as_slice().try_into()?);
        ensure!(
            id > 0
                && report["packet"] == id
                && report["pid"] == pid
                && report["broker_port"] == port
                && report["active"] == 0
                && report["held"].as_u64().is_some_and(|n| n > 0)
                && report["forwarded"] == report["held"]
                && report["connection"]
                    .as_u64()
                    .zip(report["connections"].as_u64())
                    .is_some_and(|(generation, count)| generation > 0 && generation <= count),
            "Wrong broker acknowledgement generation or incomplete retirement"
        );
        Ok(observed)
    })
}

/// Only the discovered driver test can issue the signed policy. Wait for explicit key retirement.
pub(super) fn signed_material(
    root: &Path,
    dir: &Path,
    run: &RunContext,
    executable: &Path,
    mut client: CommandSpec,
) -> AnyhowResult<ProcessOutcome> {
    let folder = dir.join("signed");
    DirBuilder::new().mode(0o700).create(&folder)?;
    let mut listing = CommandSpec::new(executable, root, Duration::from_secs(10))?;
    listing
        .command()
        .args([MATERIAL, "--list", "--format", "terse"]);
    let list = listing.run(run, &folder.join("inventory"), &[])?;
    list.require_success()?;
    let names = terminal::log(&list.log.context("Missing material tests")?.path)?;
    let suffix = format!("::{MATERIAL}");
    let mut found = names
        .lines()
        .filter_map(|s| s.strip_suffix(": test"))
        .filter(|name| name.ends_with(&suffix));
    let case = found.next().context("No signed material producer")?;
    ensure!(found.next().is_none(), "Ambiguous material producer");
    let mut owner = CommandSpec::libtest(executable, root)?;
    owner.command().args([
        case,
        "--exact",
        "--ignored",
        "--show-output",
        "--test-threads=1",
    ]);
    for spec in [&mut owner, &mut client] {
        spec.command()
            .env("TMPDIR", &folder)
            .env("TEMP", &folder)
            .env("TMP", &folder)
            .env("NG_TEST_MMS_FIXTURE_ROOT", &folder);
    }
    let ((observed, key), retired) = owner.with_service(
        run,
        &folder.join("owner"),
        &[],
        ServiceExit::RetirementFile(&folder.join("retire"), Duration::from_secs(6)),
        |scope, _| {
            let policy = await_file(scope, &folder.join("policy.json"), Duration::from_secs(10))?;
            let key = Path::new(
                policy["privateKey"]["path"]
                    .as_str()
                    .context("Missing signed key location")?,
            )
            .to_owned();
            ensure!(
                key.starts_with(&folder)
                    && key.canonicalize()? == key
                    && key.is_file()
                    && key.metadata()?.permissions().mode() & 0o777 == 0o600,
                "Unowned or readable signed material key"
            );
            let result = client.run(scope, &dir.join("command"), &[])?;
            result.require_success()?;
            Ok((result, key))
        },
    )?;
    receipts::terminal(
        &folder.join("terminal.json"),
        &serde_json::to_value(&retired)?,
    )?;
    let raw = terminal::log(&retired.log.context("Missing material terminal")?.path)?;
    ensure!(
        !key.try_exists()?
            && !key.is_symlink()
            && cases::passed(&raw, case)
            && raw
                .lines()
                .any(|line| line.trim() == "OBSERVED_NATIVE_MMS_SIGNED_FIXTURE_RETIRED"),
        "Signed fixture did not retire after the real consumer"
    );
    Ok(observed)
}
