//! External verification processes. The peer never decides qualification.
#![forbid(unsafe_code)]

use self::{
    mqtt::Role,
    registry::upstream,
    service::{
        commissioning::{self, events, stability},
        installation, Health,
    },
};
use anyhow::{bail, Result as AnyhowResult};
use std::{env, process::ExitCode};

#[cfg(target_os = "linux")]
mod ap;
mod commissioning_sheet;
mod exported_nodes;
#[cfg(target_os = "linux")]
mod hostapd;
mod mqtt;
mod registry;
mod rtu;
mod service;
mod storage;
mod validator;

/// Reject unregistered roles and out-of-contract arguments.
fn main() -> AnyhowResult<ExitCode> {
    #[cfg(target_os = "linux")]
    if env::var_os("NG_AP_COMMAND_PEER").is_some() {
        return ap::command();
    }
    let mut arguments = env::args_os().skip(1);
    match arguments.next().as_deref().and_then(|v| v.to_str()) {
        #[cfg(target_os = "linux")]
        Some("ap") if arguments.next().is_none() => ap::run(),
        #[cfg(target_os = "linux")]
        Some("hostapd") => hostapd::run(arguments),
        Some("rtu") => rtu::run(arguments),
        Some("--iec-xsd-v1") => validator::run(arguments),
        #[cfg(target_os = "linux")]
        Some("systemd") if arguments.next().is_none() => {
            service::systemd::run()?;
            Ok(ExitCode::SUCCESS)
        }
        Some("commissioning-sheet") => {
            let scenario = arguments.next();
            if arguments.next().is_some() {
                bail!("Unexpected spreadsheet arguments");
            }
            commissioning_sheet::write(scenario.as_deref().and_then(|value| value.to_str()))?;
            Ok(ExitCode::SUCCESS)
        }
        Some("exported-nodes") if arguments.next().is_none() => {
            exported_nodes::run()?;
            Ok(ExitCode::SUCCESS)
        }
        Some("gateway-port") if arguments.next().is_none() => {
            service::select_port()?;
            Ok(ExitCode::SUCCESS)
        }
        Some("reference-ready") if arguments.next().is_none() => {
            service::wait_for_reference()?;
            Ok(ExitCode::SUCCESS)
        }
        Some("gateway-health") => {
            let endpoint = match arguments.next().as_deref().and_then(|v| v.to_str()) {
                Some("ready") => Health::Ready,
                Some("live") => Health::Live,
                _ => bail!("Missing health role"),
            };
            if arguments.next().is_some() {
                bail!("Unexpected health arguments");
            }
            println!("{}", service::health(service::local_port()?, endpoint)?);
            Ok(ExitCode::SUCCESS)
        }
        Some("commissioning-events") if arguments.next().is_none() => {
            events::run()?;
            Ok(ExitCode::SUCCESS)
        }
        Some("commissioning-stability") if arguments.next().is_none() => {
            stability::run()?;
            Ok(ExitCode::SUCCESS)
        }
        Some("commissioning-load") if arguments.next().is_none() => {
            commissioning::run()?;
            Ok(ExitCode::SUCCESS)
        }
        Some("native-installation") if arguments.next().is_none() => {
            installation::run()?;
            Ok(ExitCode::SUCCESS)
        }
        Some("gateway-runs") if arguments.next().is_none() => {
            storage::gateway_runs()?;
            Ok(ExitCode::SUCCESS)
        }
        Some("gateway-http") if arguments.next().is_none() => {
            service::http()?;
            Ok(ExitCode::SUCCESS)
        }
        Some("quota-journal") if arguments.next().is_none() => {
            storage::quota_journal()?;
            Ok(ExitCode::SUCCESS)
        }
        Some("inspect-point") if arguments.next().is_none() => {
            storage::inspect_point()?;
            Ok(ExitCode::SUCCESS)
        }
        Some("hold-puback") if arguments.next().is_none() => {
            mqtt::serve(Role::Hold)?;
            Ok(ExitCode::SUCCESS)
        }
        Some("replay-puback") if arguments.next().is_none() => {
            mqtt::serve(Role::Replay)?;
            Ok(ExitCode::SUCCESS)
        }
        Some("observe-puback") if arguments.next().is_none() => {
            mqtt::serve(Role::Observe)?;
            Ok(ExitCode::SUCCESS)
        }
        Some("registry-fetch") if arguments.next().is_none() => {
            upstream::fetch()?;
            Ok(ExitCode::SUCCESS)
        }
        Some("registry") if arguments.next().is_none() => {
            registry::serve()?;
            Ok(ExitCode::SUCCESS)
        }
        _ => bail!("Unknown verification role"),
    }
}
