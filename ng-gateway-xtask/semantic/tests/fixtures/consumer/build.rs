//! Emit an ordinary Cargo build configuration and one generated input.

use std::{env, fs, io, path::PathBuf};

fn main() -> io::Result<()> {
    let directory = env::var_os("OUT_DIR")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "OUT_DIR missing"))?;
    let generated = PathBuf::from(directory).join("generated.rs");
    fs::write(generated, "pub struct BuildGenerated;")?;
    println!("cargo:rustc-check-cfg=cfg(p01_generated)");
    println!("cargo:rustc-cfg=p01_generated");
    println!("cargo:rerun-if-changed=build.rs");
    Ok(())
}
