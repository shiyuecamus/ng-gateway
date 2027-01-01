//! Child processes for tests that must cross an OS process boundary.
#![forbid(unsafe_code)]

use anyhow::{bail, Result};
use std::{env, process::ExitCode};

#[cfg(target_os = "linux")]
mod hostapd;
mod journal;
mod validator;

fn main() -> Result<ExitCode> {
    let mut arguments = env::args_os().skip(1);
    match arguments.next().as_deref().and_then(|v| v.to_str()) {
        #[cfg(target_os = "linux")]
        Some("hostapd") => hostapd::run(arguments),
        Some("--iec-xsd-v1") => validator::run(arguments),
        Some("quota-journal") if arguments.next().is_none() => {
            journal::observe()?;
            Ok(ExitCode::SUCCESS)
        }
        _ => bail!("Unknown gateway test fixture or invalid arguments"),
    }
}
