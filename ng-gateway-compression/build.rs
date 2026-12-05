//! The experimental static context ABI must use its exact vendored library.
use std::{
    env,
    error::Error,
    io::{Error as IoError, ErrorKind as StdErrorKind},
};

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-env-changed=ZSTD_SYS_USE_PKG_CONFIG");
    if env::var_os("ZSTD_SYS_USE_PKG_CONFIG").is_some() {
        return Err(IoError::new(
            StdErrorKind::InvalidInput,
            "Static codec workspace requires pinned vendored Zstd; remove ZSTD_SYS_USE_PKG_CONFIG",
        )
        .into());
    }
    Ok(())
}
