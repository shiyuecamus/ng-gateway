//! Keep the leader waitable until its own process group has no live descendants.
use super::streams::{self, Streams};
use anyhow::{ensure, Context, Result as AnyhowResult};
use rustix::{
    io::Errno,
    process::{
        self as unix_process, getpgrp, kill_process_group, waitid, Pid, Signal, WaitId,
        WaitIdOptions,
    },
};
use std::{
    io::{ErrorKind as StdErrorKind, Read},
    os::unix::process::CommandExt,
    process::{Child, Command, ExitStatus, Stdio},
    str, thread,
    time::{Duration, Instant},
};

const INSPECTION_LIMIT: usize = 4 * 1024 * 1024;
const INSPECTION_TIMEOUT: Duration = Duration::from_secs(5);
const RETIRE_POLL: Duration = Duration::from_millis(25);

/// Use the OS roster instead of inferring retirement from closed pipes or
/// killpg(0). A zombie leader is still a member on some platforms.
fn members(group: Pid) -> AnyhowResult<Vec<i32>> {
    let mut probe = Command::new("/bin/ps")
        .args(["-A", "-o", "pid=", "-o", "pgid=", "-o", "stat="])
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let captured = (|| -> AnyhowResult<Vec<u8>> {
        let started = Instant::now();
        let mut stream = probe.stdout.take().context("Missing process roster")?;
        streams::nonblocking(&stream)?;
        let mut data = Vec::new();
        let mut chunk = [0; 8192];
        loop {
            ensure!(
                started.elapsed() < INSPECTION_TIMEOUT,
                "Process roster timed out"
            );
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    ensure!(
                        data.len() + n <= INSPECTION_LIMIT,
                        "Oversized process roster"
                    );
                    data.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == StdErrorKind::Interrupted => continue,
                Err(e) if e.kind() == StdErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1))
                }
                Err(e) => return Err(e.into()),
            }
        }
        while !exited(Pid::from_child(&probe))? {
            ensure!(
                started.elapsed() < INSPECTION_TIMEOUT,
                "Process roster did not retire"
            );
            thread::sleep(Duration::from_millis(1));
        }
        Ok(data)
    })();
    if captured.is_err() {
        // This direct, fixed OS query cannot launch a business child.
        let _ = probe.kill();
    }
    let status = probe.wait()?;
    let bytes = captured?;
    ensure!(
        status.success() && bytes.ends_with(b"\n"),
        "Invalid process roster: {status}"
    );
    let mut live = Vec::new();
    for line in str::from_utf8(&bytes)?.lines() {
        let mut fields = line.split_ascii_whitespace();
        let pid = fields.next().context("Missing PID")?.parse::<i32>()?;
        let pgid = fields
            .next()
            .context("Missing process group")?
            .parse::<i32>()?;
        let state = fields.next().context("Missing process state")?;
        ensure!(fields.next().is_none(), "Ambiguous process roster");
        if pgid == group.as_raw_nonzero().get() && pid != pgid && !state.starts_with('Z') {
            live.push(pid);
        }
    }
    Ok(live)
}

/// WNOWAIT pins the kernel identity even after the program exits on its own.
fn exited(pid: Pid) -> AnyhowResult<bool> {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    loop {
        match waitid(WaitId::Pid(pid), options) {
            Ok(status) => return Ok(status.is_some()),
            Err(Errno::INTR) => continue,
            Err(e) => return Err(e).context("Observe unreaped process leader"),
        }
    }
}

/// A successfully spawned child has a fresh PGID equal to its still-reserved PID.
pub(super) struct Group {
    leader: Child,
    id: Pid,
}

/// Keep abnormal retirement separate from the leader's original exit status.
#[derive(Default)]
pub(super) struct Retirement {
    pub(super) status: Option<ExitStatus>,
    pub(super) leaked: Vec<i32>,
    pub(super) cleanup: Vec<String>,
    pub(super) term: bool,
    pub(super) kill: bool,
}

impl Group {
    /// Pin readiness records to the original, still waitable process.
    pub(super) fn pid(&self) -> u32 {
        self.leader.id()
    }

    /// All descriptor setup happens before spawn. Drop the parent's copies of
    /// child descriptors as soon as spawn returns.
    pub(super) fn spawn(mut command: Command) -> AnyhowResult<Self> {
        let leader = command.process_group(0).spawn()?;
        let id = Pid::from_child(&leader);
        Ok(Self { leader, id })
    }

    /// A normal exit still needs a group census and a final drain.
    pub(super) fn exited(&self) -> AnyhowResult<bool> {
        exited(self.id)
    }

    /// Inject the one registered crash into the still-owned, unreaped host only.
    pub(super) fn interrupt_submission(&self) -> AnyhowResult<()> {
        ensure!(
            !self.exited()? && self.id != Pid::INIT,
            "Installation host exited before interruption"
        );
        unix_process::kill_process(self.id, Signal::KILL)
            .context("Interrupt installation submission")
    }

    /// Never signal after wait or infer ownership from a reused numeric PID.
    fn signal(&self, signal: Signal) -> AnyhowResult<()> {
        ensure!(
            self.id != Pid::INIT && self.id != getpgrp(),
            "Refusing unrelated process group"
        );
        self.exited()?;
        match kill_process_group(self.id, signal) {
            Ok(()) | Err(Errno::SRCH) => Ok(()),
            Err(e) if e == Errno::PERM && self.exited()? && members(self.id)?.is_empty() => Ok(()),
            Err(e) => Err(e).context("Signal owned process group"),
        }
    }

    /// Preserve the leader and its descendants through TERM, escalation and the
    /// last census. Only this method is allowed to consume the wait status.
    pub(super) fn retire(
        mut self,
        streams: &mut Streams<'_>,
        completed: bool,
        term_grace: Duration,
        kill_grace: Duration,
    ) -> Retirement {
        let mut result = Retirement::default();
        let mut quiet = false;
        if completed {
            match members(self.id) {
                Ok(live) => {
                    quiet = live.is_empty();
                    result.leaked = live;
                }
                Err(error) => result.cleanup.push(format!("Inspect group: {error:#}")),
            }
        }
        let mut output_failed = false;
        for (signal, grace) in [(Signal::TERM, term_grace), (Signal::KILL, kill_grace)] {
            if quiet {
                break;
            }
            if signal == Signal::TERM {
                result.term = true;
            } else {
                result.kill = true;
            }
            if let Err(e) = self.signal(signal) {
                result.cleanup.push(format!("Send {signal:?}: {e:#}"));
            }
            let start = Instant::now();
            loop {
                if !output_failed {
                    if let Err(e) = streams.pump() {
                        output_failed = true;
                        result
                            .cleanup
                            .push(format!("Drain during retirement: {e:#}"));
                    }
                }
                match self.exited() {
                    Ok(true) => match members(self.id) {
                        Ok(live) if live.is_empty() => {
                            quiet = true;
                            break;
                        }
                        Ok(live) => {
                            if start.elapsed() >= grace {
                                if signal == Signal::KILL {
                                    result
                                        .cleanup
                                        .push(format!("Still live after KILL: {live:?}"));
                                }
                                break;
                            }
                        }
                        Err(error) => {
                            result.cleanup.push(format!("Recheck group: {error:#}"));
                            break;
                        }
                    },
                    Ok(false) => {}
                    Err(error) => {
                        result.cleanup.push(format!("Observe leader: {error:#}"));
                        break;
                    }
                }
                if start.elapsed() >= grace {
                    break;
                }
                thread::sleep(RETIRE_POLL.min(grace.saturating_sub(start.elapsed())));
            }
        }
        match self.exited() {
            Ok(true) => match self.leader.wait() {
                Ok(status) => result.status = Some(status),
                Err(e) => result.cleanup.push(format!("Reap leader: {e}")),
            },
            Ok(false) => result
                .cleanup
                .push(format!("Leader {:?} still live after KILL", self.id)),
            Err(e) => result
                .cleanup
                .push(format!("Cannot confirm wait status: {e:#}")),
        }
        if !quiet && result.cleanup.is_empty() {
            result
                .cleanup
                .push("Group retirement was not confirmed".to_owned());
        }
        if !output_failed {
            if let Err(error) = streams.drain() {
                result
                    .cleanup
                    .push(format!("Final output drain: {error:#}"));
            }
        }
        result
    }
}
