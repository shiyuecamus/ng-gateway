#![forbid(unsafe_code)]
//! Validate the single statically linked driver for every benchmark binary.

use std::io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult};

fn main() -> StdResult<()> {
    let modbus = cfg!(feature = "modbus");
    let opcua = cfg!(feature = "opcua");
    match (modbus, opcua) {
        (true, false) | (false, true) => Ok(()),
        _ => Err(IoError::new(
            StdErrorKind::InvalidInput,
            "select exactly one driver feature: modbus or opcua",
        )),
    }
}
