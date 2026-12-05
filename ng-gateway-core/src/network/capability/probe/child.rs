//! Fixed output receivers and real process-group retirement for one accepted probe.

use ng_gateway_domain::error::network::{ProbeFault, ProbeReason};
use ng_gateway_runtime::admission::output::Output;
use nix::{
    errno::Errno,
    sys::signal::{killpg, Signal},
    unistd::Pid,
};
use std::{
    future::{poll_fn, Future},
    io::ErrorKind as StdErrorKind,
    num::NonZeroI32,
    os::unix::process::ExitStatusExt,
    path::Path,
    process::Stdio,
    task::Poll,
    time::Instant,
};
use tokio::{io::AsyncReadExt, process::Command, time};

/// Identity text is either completely received or rejected; no truncated identity is accepted.
pub(super) const IDENTITY_BYTES: usize = 4096;

/// A refusal before spawn cannot be confused with an unacknowledged native side effect.
pub(super) struct Failure {
    /// Fixed native/business outcome, including termination and wait failures.
    pub fault: ProbeFault,
    /// True once the actual child existed, even if its create acknowledgement was not observed.
    pub spawned: bool,
}

/// Apply the original business authority, or only its separately preaccepted cleanup deadline.
pub(super) async fn limited<T>(
    owner: Option<&Output>,
    deadline: Instant,
    work: impl Future<Output = Result<T, ProbeFault>>,
) -> Result<T, ProbeFault> {
    tokio::select! {
        biased;
        fault = poll_fn(|cx| match owner.map(|owner| owner.poll_output(cx)) {
            Some(Err(error)) => Poll::Ready(ProbeFault::new(ProbeReason::Interrupted(error.kind()), error.raw_os_error())),
            _ => Poll::Pending,
        }) => Err(fault),
        () = time::sleep_until(deadline.into()) => Err(ProbeFault::new(ProbeReason::Deadline, None)),
        value = work => value,
    }
}

/// Start only after all command/text/output backing has been admitted by the probe owner.
pub(super) async fn run(
    program: &Path,
    args: &[&str],
    owner: Option<&Output>,
    deadline: Instant,
    output: &mut [u8; IDENTITY_BYTES + 1],
    capture: bool,
) -> Result<usize, Failure> {
    // The fence must be checked before spawn, not merely by the first select after an effect.
    limited(owner, deadline, async { Ok(()) })
        .await
        .map_err(|fault| Failure {
            fault,
            spawned: false,
        })?;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(if capture {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .process_group(0)
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| Failure {
        fault: ProbeFault::new(ProbeReason::Spawn, error.raw_os_error()),
        spawned: false,
    })?;
    let group = child.id();
    let mut stdout = child.stdout.take();
    let observed = limited(owner, deadline, async {
        let mut length = 0;
        if let Some(stdout) = stdout.as_mut() {
            loop {
                let count = stdout
                    .read(&mut output[length..])
                    .await
                    .map_err(|error| ProbeFault::new(ProbeReason::Native, error.raw_os_error()))?;
                if count == 0 {
                    break;
                }
                length += count;
                if length > IDENTITY_BYTES {
                    return Err(ProbeFault::new(ProbeReason::OutputLimit, None));
                }
            }
        }
        let status = child
            .wait()
            .await
            .map_err(|error| ProbeFault::new(ProbeReason::Native, error.raw_os_error()))?;
        if status.success() {
            Ok(length)
        } else {
            let code = status
                .code()
                .or_else(|| status.signal().and_then(i32::checked_neg));
            Err(ProbeFault::new(ProbeReason::Native, code))
        }
    })
    .await;
    drop(stdout);
    match observed {
        Ok(length) => Ok(length),
        Err(mut fault) => {
            // Also kill surviving descendants after a nonzero leader exit. This probe accepts no
            // background service: its process group may not outlive the actual native operation.
            if let Some(group) = group.and_then(|value| i32::try_from(value).ok()) {
                match killpg(Pid::from_raw(group), Signal::SIGKILL) {
                    Ok(()) | Err(Errno::ESRCH) => {}
                    Err(error) => {
                        fault.kill_error = NonZeroI32::new(error as i32);
                    }
                }
            }
            if let Err(error) = child.start_kill() {
                if error.kind() != StdErrorKind::InvalidInput {
                    fault.kill_error = fault
                        .kill_error
                        .or_else(|| NonZeroI32::new(error.raw_os_error().unwrap_or(-1)));
                }
            }
            // This is an unconditional real join. A timeout never pretends an unjoined child
            // retired; the existing host native owner retains this callback through completion.
            if let Err(error) = child.wait().await {
                fault.wait_error = NonZeroI32::new(error.raw_os_error().unwrap_or(-1));
            }
            Err(Failure {
                fault,
                spawned: true,
            })
        }
    }
}
