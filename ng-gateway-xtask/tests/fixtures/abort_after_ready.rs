//! Fault injection compiled only into the isolated lifecycle qualification program.
use std::{
    env,
    io::{Error as IoError, Result as StdResult},
    path::PathBuf,
    thread::{self, Builder},
    time::Duration,
};

/// Wait for the parent to observe readiness and read the original run from SQLite.
pub(super) fn arm() -> StdResult<()> {
    let trigger = env::var_os("NG_GATEWAY_ISOLATED_ABORT_TRIGGER")
        .map(PathBuf::from)
        .ok_or_else(|| IoError::other("missing isolated process trigger"))?;
    if !trigger.is_absolute() || trigger.try_exists()? {
        return Err(IoError::other("invalid isolated process trigger"));
    }
    Builder::new()
        .name("abort-after-ready".into())
        .spawn(move || {
            while !trigger.is_file() {
                thread::sleep(Duration::from_millis(20));
            }
            panic!("controlled Release panic after readiness");
        })?;
    Ok(())
}
