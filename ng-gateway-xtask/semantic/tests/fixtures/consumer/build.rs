//! Emit an ordinary Cargo build configuration and one generated input.

use std::{
    env, fs,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    path::PathBuf,
};

fn main() -> StdResult<()> {
    let directory = env::var_os("OUT_DIR")
        .ok_or_else(|| IoError::new(StdErrorKind::NotFound, "OUT_DIR missing"))?;
    let generated = PathBuf::from(directory).join("generated.rs");
    fs::write(generated, "pub struct BuildGenerated;")?;
    println!("cargo:rustc-check-cfg=cfg(foundation_generated)");
    println!("cargo:rustc-cfg=foundation_generated");
    println!("cargo:rerun-if-changed=build.rs");
    Ok(())
}
