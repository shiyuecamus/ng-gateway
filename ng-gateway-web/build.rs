#![forbid(unsafe_code)]
//! Cargo entry point for the canonical embedded-UI build support.

use std::error::Error as StdError;
mod embed_ui;

fn main() -> Result<(), Box<dyn StdError>> {
    embed_ui::run()
}
