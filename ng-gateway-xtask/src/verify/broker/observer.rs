//! Record exact payloads with an independent subscriber until its client finishes.
use super::{
    routing::{Subject, GATEWAY, TELEMETRY},
    Session,
};
use crate::verify::{
    abi::digest,
    execution::{CommandSpec, ProcessOutcome, RunContext},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use std::{
    fs,
    path::Path,
    thread::{self, Builder as ThreadBuilder},
    time::Duration,
};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(in crate::verify) enum Reader {
    Audit,
    Browser,
    Measurement,
    Commissioning,
    Stability,
}

impl Reader {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Audit | Self::Measurement | Self::Commissioning | Self::Stability => "ng-audit",
            Self::Browser => "ng-observer",
        }
    }
}
/// Bound the original browser and audit subscriber streams independently of CI receipts.
pub(super) const CLIENT_LOG_BYTES: u64 = 20 * 1024 * 1024;
const TOOL: &str = "mosquitto_sub";

pub(in crate::verify) fn arguments(role: Subject, reader: Reader) -> Vec<&'static str> {
    let filter = match role {
        Subject::DeviceRpc if reader == Reader::Browser => "v1/devices/me/rpc/response/+",
        Subject::DeviceRpc => "v1/devices/me/rpc/#",
        Subject::GatewayRpc => GATEWAY,
        Subject::Telemetry => TELEMETRY,
    };
    vec![
        TOOL,
        "-h",
        "127.0.0.1",
        "-V",
        "mqttv311",
        "-i",
        reader.name(),
        "-q",
        "1",
        "-t",
        filter,
        "-W",
        if reader == Reader::Stability {
            "87000"
        } else {
            "3300"
        },
        "-F",
        "%j",
    ]
}

fn stop(session: &Session<'_>, role: Subject, reader: Reader) -> AnyhowResult<()> {
    let run = RunContext::teardown();
    let docker = |args: &[&str]| session.owner.command(&run, args, 10).map(|r| r.0);
    let id = &session.id;
    ensure!(
        session.owner.owned(&run)?.as_ref() == Some(id),
        "Lost MQTT service owner"
    );
    let args = arguments(role, reader);
    let line = args.join(" ");
    let processes = docker(&["exec", id, "ps", "-o", "pid,args"])?;
    let mut matches = processes
        .lines()
        .filter_map(|s| s.trim().split_once(' '))
        .filter(|(_, cmd)| cmd.trim() == line);
    let (pid, _) = matches.next().context("No active audit subscriber")?;
    ensure!(
        pid.parse::<u32>().is_ok_and(|n| n > 1) && matches.next().is_none(),
        "Ambiguous MQTT audit process"
    );
    let cmdline = docker(&["exec", id, "cat", &format!("/proc/{pid}/cmdline")])?;
    ensure!(
        cmdline == format!("{}\0", args.join("\0")),
        "Replaced MQTT audit process"
    );
    docker(&["exec", id, "kill", "-INT", pid])?;
    Ok(())
}

pub(in crate::verify) fn with_client<T>(
    dir: &Path,
    session: &Session<'_>,
    role: Subject,
    reader: Reader,
    run: &RunContext,
    client: impl FnOnce() -> AnyhowResult<T>,
) -> AnyhowResult<(T, ProcessOutcome)> {
    let lifetime = if reader == Reader::Stability {
        87030
    } else {
        3330
    };
    let mut command = CommandSpec::tool("docker", dir, Duration::from_secs(lifetime))?;
    command
        .command()
        .env("HOME", dir)
        .args(["--host", &session.owner.endpoint, "exec", &session.id])
        .args(arguments(role, reader));
    if matches!(reader, Reader::Commissioning | Reader::Stability) {
        ensure!(
            role == Subject::Telemetry,
            "Expected a telemetry subscriber"
        );
        command.observe_telemetry(&session.id, &arguments(role, reader))?;
    } else if reader != Reader::Measurement {
        command.limit_output(CLIENT_LOG_BYTES)?;
    } else {
        ensure!(
            role == Subject::Telemetry,
            "Unregistered performance observation"
        );
    }
    let output = dir.join(reader.name());
    thread::scope(|scope| {
        let process = ThreadBuilder::new()
            .name("mosquitto-observer".into())
            .spawn_scoped(scope, || command.run(run, &output, &[]))?;
        let marker = format!("Sending SUBACK to {}", reader.name());
        let result = (|| {
            let budget = run.bounded(Duration::from_secs(15))?;
            loop {
                budget.check_active()?;
                ensure!(!process.is_finished(), "Observer exited before SUBACK");
                if session.logs(&budget)?.lines().any(|s| s.ends_with(&marker)) {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            client()
        })();
        let closed = if process.is_finished() {
            Err(anyhow::anyhow!(
                "Independent MQTT observer exited before retirement"
            ))
        } else {
            stop(session, role, reader)
        };
        let fallback = if closed.is_err() {
            session.owner.retire()
        } else {
            Ok(())
        };
        let observer = process
            .join()
            .map_err(|_| anyhow::anyhow!("MQTT observer join failed"))?;
        let terminal = (|| {
            let observed = observer?;
            observed.require_success()?;
            fallback?;
            closed?;
            let log = observed.log.as_ref().context("Lost audit stdout")?;
            ensure!(
                log.path == output.with_extension("stdout")
                    && fs::metadata(&log.path)?.len() == log.bytes
                    && digest(&log.path)? == log.sha256,
                "Changed MQTT evidence"
            );
            Ok(observed)
        })();
        match (result, terminal) {
            (Ok(value), Ok(observed)) => Ok((value, observed)),
            (Err(error), Err(secondary)) => {
                Err(error).context(format!("MQTT observer: {secondary:#}"))
            }
            (Err(error), _) | (_, Err(error)) => Err(error),
        }
    })
}
