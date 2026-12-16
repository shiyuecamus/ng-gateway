//! Single-device factory label generator. Device access is confined to the Linux maintenance CLI.
#![forbid(unsafe_code)]

#[cfg(any(target_os = "linux", test))]
mod label;
#[cfg(target_os = "linux")]
mod station;

use clap::{error::ErrorKind, Parser};
use std::{num::NonZeroU16, path::PathBuf, process::ExitCode};

#[derive(Parser)]
#[command(about = "Write one protected label for this commissioned device")]
struct Arguments {
    #[arg(long)]
    serial: String,
    #[arg(long)]
    output: PathBuf,
    #[arg(long, default_value = "8978")]
    url_port: NonZeroU16,
}

#[cfg(not(target_os = "linux"))]
fn execute(_: Arguments) -> ExitCode {
    eprintln!("Device commissioning requires an authorized Linux maintenance session");
    ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
fn execute(args: Arguments) -> ExitCode {
    match station::create(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    match Arguments::try_parse() {
        Ok(args) => execute(args),
        Err(error) if error.kind() == ErrorKind::DisplayHelp => {
            if error.print().is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(_) => {
            eprintln!("Invalid label request. Use --help for supported arguments.");
            ExitCode::from(2)
        }
    }
}
