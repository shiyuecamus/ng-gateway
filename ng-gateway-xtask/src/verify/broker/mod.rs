//! A single owned loopback Mosquitto instance on the local Docker engine.
use super::{
    evidence::decode,
    execution::{CommandSpec, RunContext},
};
use crate::build_artifacts::is_sha256;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::Value;
use std::{
    cell::Cell,
    collections::BTreeSet,
    fs::{self, File},
    io::Write,
    net::SocketAddrV4,
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};
use uuid::Uuid;

pub(super) mod browser;
pub(super) mod observer;
pub(super) mod routing;

/// Each independent SDK read starts a fresh subscriber and consumes this many envelopes.
pub(crate) const SDK_SAMPLE: u64 = 12;

/// A label and an exact image identity survive a client-side cancellation during creation.
pub(crate) struct Broker {
    endpoint: String,
    work: PathBuf,
    image: String,
    image_id: String,
    name: String,
    sequence: Cell<u32>,
    tls: bool,
}

/// Only the container returned by this run may supply MQTT observations.
pub(crate) struct Session<'a> {
    owner: &'a Broker,
    id: String,
    pub(crate) address: SocketAddrV4,
}

impl Broker {
    /// Inspect before spending time on consumer builds. No pulls or remote daemon access.
    pub(crate) fn inspect(work: &Path, image: &str, run: &RunContext) -> AnyhowResult<Self> {
        ensure!(
            image
                .split_once("@sha256:")
                .is_some_and(|(repo, sha)| !repo.is_empty() && is_sha256(sha)),
            "Unpinned broker image"
        );
        fs::create_dir(work)?;
        let mut command = CommandSpec::tool("docker", work, Duration::from_secs(10))?;
        command.inherit(&["HOME", "DOCKER_CONFIG", "DOCKER_CONTEXT"]);
        command.command().args([
            "context",
            "inspect",
            "--format",
            "{{.Endpoints.docker.Host}}",
        ]);
        let result = command.run(run, &work.join("context"), &[])?;
        result.require_success()?;
        let endpoint = fs::read_to_string(result.log.context("Missing Docker context")?.path)?
            .trim()
            .to_owned();
        let socket = Path::new(
            endpoint
                .strip_prefix("unix://")
                .context("A local Docker socket is required")?,
        );
        ensure!(
            socket.is_absolute() && socket.metadata()?.file_type().is_socket(),
            "Invalid Docker socket"
        );
        let mut local = Self {
            endpoint,
            work: work.into(),
            image: image.into(),
            image_id: String::new(),
            name: format!("ng-sdk-{}", Uuid::new_v4().simple()),
            sequence: Cell::new(0),
            tls: false,
        };
        let (raw, _) = local.command(run, &["image", "inspect", image], 15)?;
        let [info]: [Value; 1] = decode(raw.as_bytes())?;
        let digest = info["Id"].as_str().context("Missing local broker image")?;
        ensure!(
            digest.strip_prefix("sha256:").is_some_and(is_sha256)
                && info["RepoDigests"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|name| name == image)),
            "Local broker image does not match its immutable reference"
        );
        local.image_id = digest.to_owned();
        Ok(local)
    }

    fn command(
        &self,
        run: &RunContext,
        args: &[&str],
        seconds: u64,
    ) -> AnyhowResult<(String, String)> {
        let next = self
            .sequence
            .get()
            .checked_add(1)
            .context("Broker command overflow")?;
        self.sequence.set(next);
        let mut spec = CommandSpec::tool("docker", &self.work, Duration::from_secs(seconds))?;
        spec.command()
            .env("HOME", &self.work)
            .args(["--host", &self.endpoint])
            .args(args);
        let raw = spec.run(run, &self.work.join(format!("container-{next}")), &[])?;
        raw.require_success()?;
        Ok((
            fs::read_to_string(raw.log.context("Missing broker response")?.path)?,
            fs::read_to_string(raw.stderr.context("Missing broker stderr")?.path)?,
        ))
    }

    fn owned(&self, run: &RunContext) -> AnyhowResult<Option<String>> {
        let filter = format!("label=ng-gateway.verification={}", self.name);
        let (found, _) = self.command(
            run,
            &[
                "container",
                "ls",
                "--all",
                "--no-trunc",
                "--quiet",
                "--filter",
                &filter,
            ],
            10,
        )?;
        if found.is_empty() {
            return Ok(None);
        }
        let id = found.trim();
        ensure!(is_sha256(id), "Ambiguous broker container identity");
        let (raw, _) = self.command(run, &["container", "inspect", id], 10)?;
        let [instance]: [Value; 1] = decode(raw.as_bytes())?;
        ensure!(
            instance["Id"] == id
                && instance["Image"] == self.image_id
                && instance["Name"] == format!("/{}", self.name)
                && instance["Config"]["Labels"]["ng-gateway.verification"] == self.name,
            "Refusing unrelated broker container"
        );
        Ok(Some(id.to_owned()))
    }

    fn retire(&self) -> AnyhowResult<()> {
        let run = RunContext::teardown();
        if let Some(id) = self.owned(&run)? {
            let stopped = self.command(&run, &["stop", "--timeout", "5", &id], 12);
            let removed = self.command(&run, &["rm", "--volumes", "--force", &id], 15);
            let remaining = self.owned(&run)?;
            ensure!(
                remaining.is_none(),
                "Broker container survived teardown: {id}"
            );
            removed?;
            stopped?;
        }
        Ok(())
    }

    /// Retire by immutable ID, even when the initial Docker client didn't produce one.
    pub(crate) fn serve<T>(
        &self,
        run: &RunContext,
        client: impl FnOnce(&Session<'_>) -> AnyhowResult<T>,
    ) -> AnyhowResult<T> {
        let config = self.work.join("mosquitto.conf");
        let (port, publish, settings) = if self.tls {
            // Official clients inside the container use loopback. Only the TLS listener is published.
            ("8883/tcp", "127.0.0.1::8883", "listener 1883 127.0.0.1\nlistener 8883 0.0.0.0\ncertfile /mosquitto/config/server.pem\nkeyfile /mosquitto/config/server-key.pem\nallow_anonymous true\npersistence false\nlog_type all\n")
        } else {
            (
                "1883/tcp",
                "127.0.0.1::1883",
                "listener 1883 0.0.0.0\nallow_anonymous true\npersistence false\nlog_type all\n",
            )
        };
        File::create_new(&config)?.write_all(settings.as_bytes())?;
        let result = (|| {
            let mount = format!(
                "type=bind,src={},dst=/mosquitto/config/mosquitto.conf,readonly",
                config.display()
            );
            let label = format!("ng-gateway.verification={}", self.name);
            let (raw, _) = self.command(
                run,
                &[
                    "container",
                    "create",
                    "--name",
                    &self.name,
                    "--label",
                    &label,
                    "--pull",
                    "never",
                    "--publish",
                    publish,
                    "--mount",
                    &mount,
                    &self.image,
                ],
                30,
            )?;
            let id = raw.trim().to_owned();
            ensure!(
                is_sha256(&id) && self.owned(run)?.as_ref() == Some(&id),
                "Unowned MQTT container"
            );
            if self.tls {
                for member in ["server.pem", "server-key.pem"] {
                    let path = self.work.join(member);
                    ensure!(
                        path.canonicalize()? == path && path.is_file(),
                        "Invalid ephemeral TLS material"
                    );
                    self.command(
                        run,
                        &[
                            "cp",
                            path.to_str().context("Invalid TLS file path")?,
                            &format!("{id}:/mosquitto/config/{member}"),
                        ],
                        15,
                    )?;
                }
            }
            self.command(run, &["container", "start", &id], 30)?;
            let (port, _) = self.command(run, &["port", &id, port], 10)?;
            let address = port.trim().parse::<SocketAddrV4>()?;
            ensure!(
                address.ip().is_loopback() && address.port() > 0,
                "Unexpected MQTT endpoint"
            );
            client(&Session {
                owner: self,
                id,
                address,
            })
        })();
        match (result, self.retire()) {
            (result, Ok(())) => result,
            (Err(error), Err(cleanup)) => {
                Err(error).context(format!("Broker teardown failed: {cleanup:#}"))
            }
            (_, Err(error)) => Err(error),
        }
    }
}

impl Session<'_> {
    /// Compare the live service with the captured container identity before closing the run.
    pub(in crate::verify) fn identity(&self, run: &RunContext) -> AnyhowResult<Value> {
        ensure!(
            self.owner.owned(run)?.as_ref() == Some(&self.id),
            "Unowned MQTT service"
        );
        Ok(
            serde_json::json!({"image":self.owner.image,"image_id":self.owner.image_id,
            "container":self.id,"port":self.address.port()}),
        )
    }

    /// The real broker must acknowledge a QoS 1 publish before an observed client starts.
    pub(crate) fn ready(&self, run: &RunContext) -> AnyhowResult<()> {
        let budget = run.bounded(Duration::from_secs(5))?;
        loop {
            budget.check_active()?;
            let result = self.owner.command(
                &budget,
                &[
                    "exec",
                    &self.id,
                    "mosquitto_pub",
                    "-h",
                    "127.0.0.1",
                    "-q",
                    "1",
                    "-t",
                    "foundation-ready",
                    "-n",
                ],
                5,
            );
            match result {
                Ok(_) => return Ok(()),
                Err(error) if error.to_string().contains("Connection refused") => {
                    thread::sleep(Duration::from_millis(100))
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Preserve every message, including nontelemetry envelopes.
    pub(crate) fn sample(&self, run: &RunContext, topic: &str) -> AnyhowResult<Vec<Value>> {
        let (raw, _) = self.owner.command(
            run,
            &[
                "exec",
                &self.id,
                "mosquitto_sub",
                "-h",
                "127.0.0.1",
                "-t",
                topic,
                "-q",
                "1",
                "-F",
                "%q:%r:%m:%l:%t:%x",
                "-C",
                &SDK_SAMPLE.to_string(),
                "-W",
                "18",
            ],
            22,
        )?;
        sdk_packets(&raw, topic)
    }

    /// Check publication identities on this broker after the SDK host has stopped.
    pub(crate) fn sdk_confirmed(&self, run: &RunContext, topic: &str) -> AnyhowResult<u64> {
        let count = routing::sdk_acknowledgements(&self.logs(run)?, topic)?;
        ensure!(
            count >= 3 * SDK_SAMPLE,
            "Broker lacks the three independent SDK windows"
        );
        Ok(count)
    }

    /// Both streams belong to this exact container. Consumers decide which ACKs count.
    pub(crate) fn logs(&self, run: &RunContext) -> AnyhowResult<String> {
        let (out, err) = self.owner.command(run, &["logs", &self.id], 10)?;
        Ok(format!("{out}\n{err}"))
    }
}

/// Both pinned Mosquitto clients print stable scalar fields, even though their JSON
/// format encodes the retain flag differently. The payload remains lossless hex.
fn sdk_packets(raw: &str, topic: &str) -> AnyhowResult<Vec<Value>> {
    ensure!(
        raw.lines().count() as u64 == SDK_SAMPLE && raw.ends_with('\n'),
        "Incomplete independent subscriber sample"
    );
    let mut received = BTreeSet::new();
    raw.lines()
        .map(|line| {
            let mut parts = line.split(':');
            let (Some("1"), Some("0"), Some(mid), Some(bytes), Some(route), Some(body), None) = (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
            ) else {
                anyhow::bail!("Invalid SDK QoS 1 observation")
            };
            let packet = mid.parse::<u16>()?;
            let size = bytes.parse::<usize>()?;
            ensure!(
                packet > 0
                    && received.insert(packet)
                    && route == topic
                    && (1..=65536).contains(&size)
                    && body.len() == size * 2,
                "Unexpected independent SDK packet"
            );
            decode(hex::decode(body)?.as_slice())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{sdk_packets, SDK_SAMPLE};
    use anyhow::Result as AnyhowResult;

    #[test]
    fn supported_client_fields_require_fresh_qos_one_packets() -> AnyhowResult<()> {
        let topic = "foundation/reference/native-batch";
        let first = (1..=SDK_SAMPLE)
            .map(|n| format!("1:0:{n}:10:{topic}:7b2274657374223a327d\n"))
            .collect::<String>();
        assert!(sdk_packets(&first, topic)?.iter().all(|v| v["test"] == 2));
        for wrong in [
            first.replacen("1:0:1:", "0:0:1:", 1),
            first.replacen("1:0:1:", "1:1:1:", 1),
            first.replacen("1:0:1:", "1:0:2:", 1),
            first.replacen(":10:", ":9:", 1),
            first.replacen(topic, "foreign", 1),
            first.replacen("7b22", "zz22", 1),
            first.replacen("1:0:1:", "1:0:0:", 1),
            first.trim_end().to_owned(),
        ] {
            assert!(sdk_packets(&wrong, topic).is_err());
        }
        Ok(())
    }
}
