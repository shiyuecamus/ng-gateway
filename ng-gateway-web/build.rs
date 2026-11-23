//! Cargo entry point for the canonical embedded-UI build support.

mod embed_ui;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    embed_ui::run()
}
