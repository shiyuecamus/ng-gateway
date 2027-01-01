//! Independent protocol faults for the real engineering subprocess owner.
use anyhow::{bail, ensure, Context, Result as AnyhowResult};
use std::{
    env,
    ffi::OsString,
    io::{self, ErrorKind as StdErrorKind, Read, Write},
    process::ExitCode,
    thread,
    time::Duration,
};

const INPUT_LIMIT: u64 = 1024 * 1024;
const MARKER: &[u8] = b"id='validator-boot-probe'";

/// The production validator clears the environment and has a fixed argv.
/// The isolated test directory contains one executable for each fault.
pub(super) fn run(arguments: impl Iterator<Item = OsString>) -> AnyhowResult<ExitCode> {
    let args = arguments.take(7).collect::<Vec<_>>();
    let [profile, length, max_input, heap, diagnostics, build] = args.as_slice() else {
        bail!("Unexpected XSD worker argument count");
    };
    let positive = |arg: &OsString| -> AnyhowResult<u64> {
        let value = arg.to_str().context("Non-UTF8 XSD limit")?.parse::<u64>()?;
        ensure!(value > 0, "Empty XSD limit");
        Ok(value)
    };
    let length = positive(length)?;
    ensure!(
        matches!(
            profile.to_str(),
            Some("2003" | "2007B" | "2007B4" | "2007C5" | "2016" | "2017B5" | "2017B6")
        ) && length <= INPUT_LIMIT
            && (length..=64 * 1024 * 1024).contains(&positive(max_input)?)
            && positive(heap)? <= 2 * 1024 * 1024 * 1024
            && positive(diagnostics)? <= 1024 * 1024
            && !build.is_empty(),
        "Unexpected XSD worker invocation"
    );
    let executable = env::current_exe()?;
    let role = executable.file_name().and_then(|s| s.to_str());
    match role {
        Some("deadline") => {}
        Some(
            "reject-whitespace" | "wrong-rejection" | "diagnostic-flood" | "missing-verdict"
            | "wrong-verdict",
        ) => {
            let mut buffer = Vec::new();
            io::stdin()
                .lock()
                .take(length + 1)
                .read_to_end(&mut buffer)?;
            ensure!(buffer.len() as u64 == length, "Unexpected worker body size");
            let mut diagnostic = io::stdout().lock();
            if role == Some("missing-verdict") {
                return Ok(ExitCode::SUCCESS);
            }
            if role == Some("wrong-verdict") {
                diagnostic.write_all(b"V")?;
                return Ok(ExitCode::from(3));
            }
            if matches!(role, Some("reject-whitespace" | "wrong-rejection")) {
                let valid = buffer.windows(MARKER.len()).any(|part| part == MARKER);
                diagnostic.write_all(if valid { b"V" } else { b"R" })?;
                return Ok(if valid {
                    ExitCode::SUCCESS
                } else {
                    let reason: &[u8] = if !buffer.starts_with(b"<SCL ") {
                        b"synthetic schema rejection"
                    } else if role == Some("wrong-rejection") && profile == "2007C5" {
                        b"cvc-complex-type.4 Header/1/1 @uuid"
                    } else {
                        b"cvc-complex-type.4 Header/1/1 @id"
                    };
                    io::stderr().write_all(reason)?;
                    ExitCode::from(3)
                });
            }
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
