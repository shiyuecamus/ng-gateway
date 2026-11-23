//! Validate the single statically linked driver for every benchmark binary.

use std::io;

fn main() -> io::Result<()> {
    let modbus = cfg!(feature = "modbus");
    let opcua = cfg!(feature = "opcua");
    match (modbus, opcua) {
        (true, false) | (false, true) => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "select exactly one driver feature: modbus or opcua",
        )),
    }
}
