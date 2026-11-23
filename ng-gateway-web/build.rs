//! Cargo entry point for the canonical embedded-UI build support.

mod build_support;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    build_support::run()
}
