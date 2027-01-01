//! Independent Excel producer and reader for the web-antd workbook tests.
#![forbid(unsafe_code)]

use anyhow::{bail, Context, Result};
use std::env;

mod commissioning_sheet;
mod exported_nodes;

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let command = args.next();
    match (
        command.as_deref().and_then(|arg| arg.to_str()),
        args.next(),
        args.next(),
    ) {
        (Some("commissioning-sheet"), Some(scenario), None) => {
            commissioning_sheet::write(scenario.to_str().context("Non-UTF8 workbook scenario")?)
        }
        (Some("exported-nodes"), None, None) => exported_nodes::run(),
        _ => bail!("Expected commissioning-sheet <scenario> or exported-nodes"),
    }
}
