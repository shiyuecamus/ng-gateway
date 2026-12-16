//! Negative XSD backends for the real engineering subprocess owner.
use anyhow::{bail, ensure, Result as AnyhowResult};
use std::{
    env,
    ffi::OsString,
    io::{self, ErrorKind as StdErrorKind, Read, Write},
    path::Path,
    process::ExitCode,
    thread,
    time::Duration,
};

const INPUT_LIMIT: u64 = 1024 * 1024;
const MARKER: &[u8] = b"id='validator-boot-probe'";

/// The production validator clears the environment and has a fixed argv.
/// The isolated test directory contains one executable for each fault.
pub(super) fn run(arguments: impl Iterator<Item = OsString>) -> AnyhowResult<ExitCode> {
    let args = arguments.take(8).collect::<Vec<_>>();
    let [catalogs, output, maxmem, limit, schema, file, input] = args.as_slice() else {
        bail!("Unexpected validator argument count");
    };
    ensure!(
        catalogs == "--nocatalogs"
            && output == "--noout"
            && maxmem == "--maxmem"
            && limit
                .to_str()
                .and_then(|s| s.parse::<u64>().ok())
                .is_some_and(|n| n > 0)
            && schema == "--schema"
            && Path::new(file).extension().is_some_and(|ext| ext == "xsd")
            && input == "-",
        "Unexpected validator invocation"
    );
    let executable = env::current_exe()?;
    let role = executable.file_name().and_then(|s| s.to_str());
    match role {
        Some("deadline") => {}
        Some("reject-whitespace" | "diagnostic-flood") => {
            let mut buffer = Vec::new();
            io::stdin()
                .lock()
                .take(INPUT_LIMIT + 1)
                .read_to_end(&mut buffer)?;
            ensure!(
                buffer.len() as u64 <= INPUT_LIMIT,
                "Oversized validator probe"
            );
            if role == Some("reject-whitespace") {
                return Ok(if buffer.windows(MARKER.len()).any(|part| part == MARKER) {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(3)
                });
            }
            let mut diagnostic = io::stdout().lock();
            for _ in 0..128 {
                if let Err(error) = diagnostic.write_all(&[b'x'; 8192]) {
                    if error.kind() == StdErrorKind::BrokenPipe {
                        break;
                    }
                    return Err(error.into());
                }
            }
        }
        _ => bail!("Unregistered validator fault"),
    }
    // Keep the process alive after the owner closes its pipe. Fail independently
    // if the owner itself disappears before exercising its deadline.
    thread::sleep(Duration::from_secs(15));
    bail!("Validator fault was not retired by its owner")
}
