//! Supervise one genuine libmodbus RTU server over disposable PTYs, without decoding any ADUs.
use anyhow::{bail, ensure, Context, Result as AnyhowResult};
use nix::{
    pty::openpty,
    sys::termios::{cfmakeraw, tcgetattr, tcsetattr, SetArg},
    unistd::ttyname,
};
use rustix::{
    event::{poll, PollFd, PollFlags},
    fs::{fcntl_getfl, fcntl_setfl, OFlags},
    io::{fcntl_getfd, fcntl_setfd, Errno, FdFlags},
    process::{getppid, kill_process, Pid, Signal},
    time::Timespec,
};
#[cfg(target_os = "macos")]
use rustix::{
    fs::{self as unix_fs, FileType},
    io as unix_io,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag,
};
use std::{
    ffi::OsString,
    fs::File,
    io::{self, ErrorKind as StdErrorKind, Read, Write},
    os::fd::{AsFd, OwnedFd},
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, ExitCode, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
mod linux;

const READY: Duration = Duration::from_secs(5);
const LIFETIME: Duration = Duration::from_secs(120);
const TERM_GRACE: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(50);
const MAX_LINE: usize = 1024;
const MAX_REQUESTS: u64 = 1024;
const LIBRARY: &str = "3.2.0";

struct Pair {
    master: OwnedFd,
    slave: OwnedFd,
    path: PathBuf,
}

impl Pair {
    /// openpty allocates both ends. No user-supplied device name is ever opened.
    fn open() -> AnyhowResult<Self> {
        let pair = openpty(None, None)?;
        for fd in [&pair.master, &pair.slave] {
            fcntl_setfd(fd, FdFlags::CLOEXEC)?;
            ensure!(
                fcntl_getfd(fd)?.contains(FdFlags::CLOEXEC),
                "PTY would leak into another child"
            );
        }
        let mut mode = tcgetattr(&pair.slave)?;
        cfmakeraw(&mut mode);
        tcsetattr(&pair.slave, SetArg::TCSAFLUSH, &mode)?;
        let path = ttyname(&pair.slave)?;
        ensure!(
            path.is_absolute() && path.to_str().is_some(),
            "Unexpected PTY identity"
        );
        Ok(Self {
            master: pair.master,
            slave: pair.slave,
            path,
        })
    }
}

fn nonblocking(file: &impl AsFd) -> AnyhowResult<()> {
    fcntl_setfl(file, fcntl_getfl(file)? | OFlags::NONBLOCK)?;
    Ok(())
}

#[cfg(target_os = "macos")]
struct Transport {
    slave: Option<OwnedFd>,
    awaiting: Option<Instant>,
}

#[cfg(target_os = "linux")]
use linux::Transport;

#[cfg(target_os = "macos")]
impl Transport {
    fn configure(command: &mut Command) -> AnyhowResult<(Self, PathBuf)> {
        let Pair {
            master,
            slave,
            path,
        } = Pair::open()?;
        // Stdio moves exactly the master to fd 0. /dev/fd on Darwin duplicates that file description.
        command.arg("/dev/fd/0").stdin(Stdio::from(master));
        Ok((
            Self {
                slave: Some(slave),
                awaiting: None,
            },
            path,
        ))
    }

    fn ready(&mut self) -> AnyhowResult<()> {
        ensure!(
            self.slave.is_some() && self.awaiting.is_none(),
            "Driver was already released"
        );
        let input = io::stdin();
        let kind = FileType::from_raw_mode(unix_fs::fstat(&input)?.st_mode);
        ensure!(
            matches!(kind, FileType::Fifo | FileType::Socket),
            "Driver handshake requires a private pipe"
        );
        nonblocking(&input)?;
        self.awaiting = Some(Instant::now());
        Ok(())
    }

    fn service(&mut self, output: &ChildStdout, connected: bool) -> AnyhowResult<()> {
        let control = io::stdin();
        let mut descriptors = vec![PollFd::new(output, PollFlags::IN)];
        if connected && self.slave.is_some() {
            descriptors.push(PollFd::new(&control, PollFlags::IN));
        }
        wait_for_io(&mut descriptors)?;
        self.acknowledge(&control)
    }

    fn acknowledge(&mut self, control: &impl AsFd) -> AnyhowResult<()> {
        // A Darwin FIFO may reach EOF without reporting a hangup to poll.
        // A bounded nonblocking read distinguishes no writer from a slow opener.
        if let Some(start) = self.awaiting {
            ensure!(
                start.elapsed() < READY,
                "Darwin driver-open handshake timed out"
            );
            let mut byte = [0_u8; 1];
            match unix_io::read(control, &mut byte) {
                Ok(1) if byte == *b"\n" => {
                    self.slave.take();
                    self.awaiting = None;
                }
                Ok(_) => bail!("Missing Darwin driver-open handshake"),
                Err(Errno::AGAIN | Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn retired(&self) -> bool {
        self.slave.is_none()
    }
}

fn wait_for_io(items: &mut [PollFd<'_>]) -> AnyhowResult<()> {
    let deadline = Timespec::try_from(POLL)?;
    match poll(items, Some(&deadline)) {
        Ok(_) => ensure!(
            !items
                .iter()
                .any(|fd| fd.revents().contains(PollFlags::NVAL)),
            "Invalid PTY descriptor"
        ),
        Err(Errno::INTR) => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn verify_native(path: &Path, sha: &str) -> AnyhowResult<()> {
    ensure!(
        path.is_absolute() && path.canonicalize()? == path && path.is_file() && sha.len() == 64,
        "Invalid native RTU peer"
    );
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut block = [0; 65_536];
    loop {
        let n = file.read(&mut block)?;
        if n == 0 {
            break;
        }
        hash.update(&block[..n]);
    }
    ensure!(
        hex::encode(hash.finalize()) == sha,
        "Changed native RTU peer"
    );
    Ok(())
}

fn emit(record: &Value) -> AnyhowResult<()> {
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, record)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Startup {
    fixture: String,
    mode: String,
    library: String,
    ready: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Active {
    active: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Request {
    function: u8,
    address: u16,
    quantity_or_value: u16,
    reads: u64,
    writes: u64,
    at_ns: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Final {
    active: u8,
    reads: u64,
    writes: u64,
}

#[derive(Default)]
enum Phase {
    #[default]
    Starting,
    Bound,
    Active,
    Closed(Final),
}

#[derive(Default)]
struct Trace {
    phase: Phase,
    reads: u64,
    writes: u64,
    last_time: Option<u64>,
    pending: Vec<u8>,
}

impl Trace {
    fn accept(
        &mut self,
        record: Value,
        serial: &Path,
        transport: &mut Transport,
    ) -> AnyhowResult<Option<Value>> {
        match self.phase {
            Phase::Starting => {
                let start = Startup::deserialize(&record)?;
                ensure!(
                    start.fixture == "modbus-driver-reference"
                        && start.mode == "rtu"
                        && start.library == LIBRARY
                        && start.ready,
                    "Native libmodbus RTU did not bind"
                );
                transport.ready()?;
                self.phase = Phase::Bound;
                let mut ready = record;
                ready["serial"] = json!(serial);
                return Ok(Some(ready));
            }
            Phase::Bound => {
                ensure!(
                    Active::deserialize(&record)?.active == 1,
                    "Native RTU never became active"
                );
                self.phase = Phase::Active;
            }
            Phase::Active if record.get("active").is_some() => {
                let end = Final::deserialize(&record)?;
                ensure!(
                    end.active == 0
                        && end.reads == self.reads
                        && end.writes == self.writes
                        && self.last_time.is_some(),
                    "Incomplete native RTU retirement"
                );
                self.phase = Phase::Closed(end);
                return Ok(None);
            }
            Phase::Active => {
                let event = Request::deserialize(&record)?;
                ensure!(
                    self.last_time.is_none_or(|last| event.at_ns > last)
                        && self.reads + self.writes < MAX_REQUESTS,
                    "Unordered or excessive RTU trace"
                );
                match event.function {
                    1..=4 => self.reads += 1,
                    5 | 6 | 15 | 16 => self.writes += 1,
                    _ => bail!(
                        "Unregistered RTU service at address {} for quantity or value {}",
                        event.address,
                        event.quantity_or_value
                    ),
                }
                ensure!(
                    event.reads == self.reads && event.writes == self.writes,
                    "Native RTU request counter mismatch"
                );
                self.last_time = Some(event.at_ns);
            }
            Phase::Closed(_) => bail!("Unexpected native output after retirement"),
        }
        Ok(Some(record))
    }

    fn drain(
        &mut self,
        stream: &mut ChildStdout,
        serial: &Path,
        transport: &mut Transport,
    ) -> AnyhowResult<bool> {
        let mut buffer = [0; 4096];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => {
                    ensure!(self.pending.is_empty(), "Truncated native RTU record");
                    return Ok(true);
                }
                Ok(n) => {
                    for &byte in &buffer[..n] {
                        if byte == b'\n' {
                            let row = serde_json::from_slice(&self.pending)?;
                            self.pending.clear();
                            if let Some(message) = self.accept(row, serial, transport)? {
                                emit(&message)?;
                            }
                        } else {
                            ensure!(self.pending.len() < MAX_LINE, "Oversized native RTU line");
                            self.pending.push(byte);
                        }
                    }
                }
                Err(e) if e.kind() == StdErrorKind::Interrupted => continue,
                Err(e) if e.kind() == StdErrorKind::WouldBlock => return Ok(false),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

fn retire(child: &mut Child) -> AnyhowResult<ExitStatus> {
    if let Some(status) = child.try_wait()? {
        return Ok(status);
    }
    let sent = kill_process(Pid::from_child(child), Signal::TERM);
    let start = Instant::now();
    while start.elapsed() < TERM_GRACE {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        thread::sleep(Duration::from_millis(10));
    }
    let forced = child.kill();
    let status = child.wait()?;
    bail!("Native RTU service required escalation: TERM {sent:?}, KILL {forced:?}, final {status}")
}

fn supervise(
    child: &mut Child,
    mut transport: Transport,
    serial: &Path,
    owner: Option<Pid>,
    cancel: &AtomicUsize,
) -> AnyhowResult<Final> {
    let start = Instant::now();
    let mut stream = child.stdout.take().context("No native RTU status pipe")?;
    nonblocking(&stream)?;
    let mut trace = Trace::default();
    loop {
        ensure!(getppid() == owner, "RTU bridge owner exited");
        ensure!(cancel.load(Ordering::Acquire) == 0, "RTU bridge cancelled");
        ensure!(start.elapsed() < LIFETIME, "RTU service deadline");
        let done = trace.drain(&mut stream, serial, &mut transport)?;
        if let Some(status) = child.try_wait()? {
            ensure!(
                status.success(),
                "Native libmodbus peer exited with {status}"
            );
            ensure!(
                done || trace.drain(&mut stream, serial, &mut transport)?,
                "Unretired native RTU output"
            );
            let Phase::Closed(result) = trace.phase else {
                bail!("No native RTU retirement report")
            };
            ensure!(
                transport.retired(),
                "Native RTU exited before the driver released its PTY"
            );
            return Ok(result);
        }
        let connected = !matches!(trace.phase, Phase::Starting);
        ensure!(
            connected || start.elapsed() < READY,
            "Native RTU did not become ready"
        );
        if done {
            thread::sleep(Duration::from_millis(5));
        } else {
            transport.service(&stream, connected)?;
        }
    }
}

/// A terminal is not forwarded until the original peer exits and the parent has no PTY handles.
pub(super) fn run(arguments: impl Iterator<Item = OsString>) -> AnyhowResult<ExitCode> {
    let owner = getppid();
    let cancelled = Arc::new(AtomicUsize::new(0));
    for signal in [SIGINT, SIGTERM] {
        flag::register_usize(signal, Arc::clone(&cancelled), signal as usize)?;
    }
    let args = arguments.take(3).collect::<Vec<_>>();
    let [program, digest] = args.as_slice() else {
        bail!("Expected an explicit native RTU peer and digest")
    };
    let path = Path::new(program);
    let expected = digest.to_str().context("Invalid native RTU digest")?;
    verify_native(path, expected)?;
    let mut command = Command::new(path);
    command
        .env_clear()
        .arg("rtu")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let (transport, serial) = Transport::configure(&mut command)?;
    ensure!(
        getppid() == owner && cancelled.load(Ordering::Acquire) == 0,
        "Cancelled PTY allocation"
    );
    let mut child = command.spawn()?;
    drop(command);
    let result = supervise(&mut child, transport, &serial, owner, &cancelled);
    let status = retire(&mut child);
    let end = match (result, status) {
        (Ok(end), Ok(status)) if status.success() => end,
        (Ok(_), Ok(status)) => bail!("Late RTU failure: {status}"),
        (Err(error), Ok(status)) => {
            return Err(error).context(format!("Retired native RTU with {status}"))
        }
        (Err(error), Err(cleanup)) => {
            return Err(error).context(format!("RTU child cleanup: {cleanup:#}"))
        }
        (Ok(_), Err(error)) => return Err(error),
    };
    ensure!(
        getppid() == owner && cancelled.load(Ordering::Acquire) == 0,
        "Cancelled RTU terminal"
    );
    verify_native(path, expected)?;
    emit(
        &json!({"active":end.active,"reads":end.reads,"writes":end.writes,"peer_exit_code":0,"pty_closed":true}),
    )?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
#[path = "../../tests/unit/serial_lifetime.rs"]
mod tests;
