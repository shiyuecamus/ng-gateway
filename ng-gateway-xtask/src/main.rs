//! Process entry point for the workspace engineering CLI.
#![forbid(unsafe_code)]

fn main() -> anyhow::Result<()> {
    ng_gateway_xtask::run()
}
