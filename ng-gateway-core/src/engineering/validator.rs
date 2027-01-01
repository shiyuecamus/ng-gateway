//! Isolated XSD validation using the running host image and a closed result protocol.

use super::quota_meter::{EngineeringQuotaMeter, ValidatorRefusal};
#[cfg(test)]
use super::worker_fixture::Worker;
#[cfg(all(target_os = "macos", not(test)))]
use super::worker_image::{self, Image};
use bytes::Bytes;
use ng_gateway_domain::{
    error::engineering::EngineeringError, lifecycle::StartupContext, settings::EngineeringSettings,
};
use ng_gateway_runtime::cancellation::Cancellation;
use ng_gateway_sdk::sdk::SDK_BUILD_ID;
#[cfg(not(test))]
use ng_gateway_xsd::wire::MODE;
use ng_gateway_xsd::{
    dialect::Dialect,
    wire::{DIAGNOSTICS, HEAP, INVALID, MAX_INPUT_BYTES, NATIVE_MEMORY, REJECTED, VALID},
};
use ng_proto_iec61850::{nsd::schema::Format, scl::Profile};
#[cfg(unix)]
use nix::{
    errno::Errno,
    sys::signal::{killpg, Signal},
    unistd::Pid,
};
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use std::env;
#[cfg(not(target_os = "macos"))]
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::sync::OnceLock;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind},
    process::Stdio,
    str,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
#[cfg(not(test))]
use tokio::process::{ChildStderr, ChildStdout};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    task::JoinSet,
    time::{self, Instant},
};
use tracing::warn;

/// Each pair differs by one violation of the selected grammar.
struct Probe {
    dialect: Dialect,
    valid: &'static [u8],
    invalid: &'static [u8],
    rejection: &'static str,
}

const PROBES: &[Probe] = &[
    Probe {
        dialect: Dialect::Scl(Profile::Edition1),
        valid: b"<SCL xmlns='http://www.iec.ch/61850/2003/SCL'><Header id='validator-boot-probe'/></SCL>",
        invalid: b"<SCL xmlns='http://www.iec.ch/61850/2003/SCL'><Header/></SCL>",
        rejection: "cvc-complex-type.4 Header/1/1 @id",
    },
    Probe {
        dialect: Dialect::Scl(Profile::Edition2),
        valid: b"<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B'><Header id='validator-boot-probe'/></SCL>",
        invalid: b"<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B'><Header/></SCL>",
        rejection: "cvc-complex-type.4 Header/1/1 @id",
    },
    Probe {
        dialect: Dialect::Scl(Profile::Edition2_1),
        valid: b"<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B' release='4'><Header id='validator-boot-probe'/></SCL>",
        invalid: b"<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B' release='4'><Header/></SCL>",
        rejection: "cvc-complex-type.4 Header/1/1 @id",
    },
    Probe {
        dialect: Dialect::Scl(Profile::Edition2_2),
        valid: b"<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='C' release='5'><Header id='validator-boot-probe' uuid='9839f03b-c34f-4c97-82b3-b5f2345fdd39'/></SCL>",
        invalid: b"<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='C' release='5'><Header uuid='9839f03b-c34f-4c97-82b3-b5f2345fdd39'/></SCL>",
        rejection: "cvc-complex-type.4 Header/1/1 @id",
    },
    Probe {
        dialect: Dialect::Nsd(Format::V2016),
        valid: b"<NS xmlns='http://www.iec.ch/61850/2016/NSD' id='validator-probe' version=' 2007 ' revision=' B ' release=' 03 '/>",
        invalid: b"<NS xmlns='http://www.iec.ch/61850/2016/NSD' id='validator-probe' version='' revision=' B ' release=' 03 '/>",
        rejection: "cvc-datatype-valid @version/1",
    },
    Probe {
        dialect: Dialect::Nsd(Format::V2017B5),
        valid: b"<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='5' id='validator-probe' version=' 2007 ' revision=' B ' release=' 05 ' namespaceType=' basic '/>",
        invalid: b"<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='4' id='validator-probe' version=' 2007 ' revision=' B ' release=' 05 ' namespaceType=' basic '/>",
        rejection: "cvc-attribute.4 @nsdRelease/1",
    },
    Probe {
        dialect: Dialect::Nsd(Format::V2017B6),
        valid: b"<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' id='validator-probe' version=' 2007 ' publicationStage=' draftIS '/>",
        invalid: b"<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='7' id='validator-probe' version=' 2007 ' publicationStage=' draftIS '/>",
        rejection: "cvc-attribute.4 @nsdRelease/1",
    },
    Probe {
        dialect: Dialect::Nsd(Format::V2017B6),
        valid: b"<ServiceNS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' id='service-validator-probe' version=' 2003 '><ServiceTypeRealizations><ServiceTypeRealization titleID='MappedAddressTitle' name='MappedAddress' realize='AbstractAddress'><SubDataAttribute name='Addr' type='Octet6'/></ServiceTypeRealization></ServiceTypeRealizations></ServiceNS>",
        invalid: b"<ServiceNS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' id='service-validator-probe' version=' 2003 '><ServiceTypeRealizations><ServiceTypeRealization titleID='MappedAddressTitle' name='MappedAddress'><SubDataAttribute name='Addr' type='Octet6'/></ServiceTypeRealization></ServiceTypeRealizations></ServiceNS>",
        rejection: "cvc-complex-type.4 ServiceTypeRealization/1/1/1 @realize",
    },
    Probe {
        dialect: Dialect::Nsd(Format::V2017B6),
        valid: b"<ApplicableServiceNS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' version=' 2 ' date=' 2025-04-28T12:00:00Z '><ServiceNsUsage id='Mapping' version='2003'><AppliesTo id='Core' version='2007' release='6'/></ServiceNsUsage></ApplicableServiceNS>",
        invalid: b"<ApplicableServiceNS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' version=' 2 ' date=' 2025-04-28T12:00:00Z '><ServiceNsUsage id='Mapping' version='2003'/></ApplicableServiceNS>",
        rejection: "cvc-complex-type.2.4 ServiceNsUsage/1/1",
    },
];

/// Only the installed host image may process the private XSD protocol.
#[cfg(not(test))]
struct Worker {
    #[cfg(not(target_os = "macos"))]
    executable: PathBuf,
    #[cfg(target_os = "macos")]
    image: Arc<Image>,
}

#[cfg(not(target_os = "macos"))]
pub(super) fn host_executable() -> Result<PathBuf, EngineeringError> {
    // prlimit runs first on Linux. /proc/self/exe would select the launcher.
    #[cfg(target_os = "linux")]
    let executable = PathBuf::from(format!("/proc/{}/exe", std::process::id()));
    #[cfg(not(target_os = "linux"))]
    let executable = env::current_exe()
        .map_err(|error| EngineeringError::io("locate host XSD worker", error))?;
    if !executable.is_absolute() {
        return Err(EngineeringError::ValidatorUnavailable(
            "XSD worker identity is not absolute".into(),
        ));
    }
    Ok(executable)
}

#[cfg(target_os = "linux")]
pub(super) fn resource_limits(settings: &EngineeringSettings) -> Command {
    let mut command = Command::new(&settings.prlimit_path);
    command
        .arg(format!(
            "--as={0}:{0}",
            settings.validator_address_space_bytes
        ))
        .arg(format!(
            "--cpu={0}:{0}",
            settings.validator_timeout_ms.div_ceil(1000) + 1
        ))
        .args(["--core=0:0", "--fsize=0:0", "--nofile=64:64"]);
    command
}

/// Start from an empty environment and retain complete process-group and pipe ownership.
pub(super) fn isolated(mut command: Command) -> Command {
    command
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    command
}

#[cfg(not(test))]
impl Worker {
    fn bind() -> Result<Self, EngineeringError> {
        Ok(Self {
            #[cfg(target_os = "macos")]
            image: worker_image::bound()?,
            #[cfg(not(target_os = "macos"))]
            executable: host_executable()?,
        })
    }

    fn command(&self, _settings: &EngineeringSettings, arguments: [String; 6]) -> Command {
        #[cfg(target_os = "linux")]
        let process = {
            let mut launcher = resource_limits(_settings);
            launcher.arg("--nproc=1:1").arg("--").arg(&self.executable);
            launcher
        };
        #[cfg(target_os = "macos")]
        let process = Command::new(&self.image.path);
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let process = Command::new(&self.executable);
        let mut command = isolated(process);
        command.arg(MODE).args(arguments);
        command
    }

    /// Diagnostics and protocol output draw from one cumulative limit.
    fn collect(
        &self,
        pipes: &mut JoinSet<Result<PipeResult, EngineeringError>>,
        stdout: ChildStdout,
        stderr: ChildStderr,
        maximum: usize,
    ) {
        let total = Arc::new(AtomicUsize::new(0));
        pipes.spawn(read_output(
            stdout,
            Arc::clone(&total),
            maximum,
            OutputKind::Stdout,
        ));
        pipes.spawn(read_output(stderr, total, maximum, OutputKind::Stderr));
    }
}

/// The installed worker shares the host image and cannot be selected by configuration or XML.
pub(super) struct SchemaValidator {
    worker: Worker,
    settings: EngineeringSettings,
    quota: Arc<EngineeringQuotaMeter>,
    /// A lost boot image permanently disqualifies this owner. Request failures do not.
    #[cfg(target_os = "macos")]
    image_failure: OnceLock<String>,
}

impl SchemaValidator {
    pub fn new(
        settings: EngineeringSettings,
        quota: Arc<EngineeringQuotaMeter>,
    ) -> Result<Self, EngineeringError> {
        Ok(Self {
            worker: Worker::bind()?,
            settings,
            quota,
            #[cfg(target_os = "macos")]
            image_failure: OnceLock::new(),
        })
    }

    /// Report only a permanent change to the image that passed the startup probes.
    pub(super) fn unavailable_reason(&self) -> Option<&str> {
        #[cfg(target_os = "macos")]
        {
            self.image_failure.get().map(String::as_str)
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    /// All probes share the original startup cancellation and earliest deadline.
    pub async fn probe(&self, startup: &StartupContext) -> Result<(), EngineeringError> {
        let cancelled = &startup.cancellation;
        let deadline = Instant::from_std(startup.deadline)
            .min(Instant::now() + Duration::from_millis(self.settings.request_timeout_ms));
        for &Probe {
            dialect,
            valid,
            invalid,
            rejection,
        } in PROBES
        {
            self.validate(
                dialect,
                Bytes::from_static(valid),
                valid.len(),
                cancelled,
                deadline,
            )
            .await
            .map_err(|error| match error {
                EngineeringError::SchemaRejected(_) => {
                    let purpose = match dialect {
                        Dialect::Scl(_) => "valid SCL acceptance probe",
                        Dialect::Nsd(_) => "valid NSD whitespace/role acceptance probe",
                    };
                    EngineeringError::ValidatorUnavailable(format!(
                        "XSD worker failed a {purpose} for {}",
                        dialect.identifier()
                    ))
                }
                other => other,
            })?;
            match self
                .validate(
                    dialect,
                    Bytes::from_static(invalid),
                    invalid.len(),
                    cancelled,
                    deadline,
                )
                .await
            {
                Err(EngineeringError::SchemaRejected(reason)) if reason == rejection => {}
                Err(EngineeringError::SchemaRejected(_)) => {
                    return Err(EngineeringError::ValidatorUnavailable(format!(
                        "XSD worker failed the {} rejection probe, expected {rejection}",
                        dialect.identifier()
                    )))
                }
                Ok(()) => {
                    return Err(EngineeringError::ValidatorUnavailable(format!(
                        "XSD worker accepted an invalid {} instance",
                        dialect.identifier()
                    )))
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Validate original bytes against one exact trusted schema, with no entity expansion.
    pub async fn validate(
        &self,
        dialect: Dialect,
        input: Bytes,
        max_input_bytes: usize,
        cancelled: impl Into<Cancellation>,
        caller_deadline: Instant,
    ) -> Result<(), EngineeringError> {
        let cancelled = cancelled.into();
        let deadline = caller_deadline
            .min(Instant::now() + Duration::from_millis(self.settings.validator_timeout_ms));
        self.check_admission(&cancelled, deadline)?;
        if input.is_empty() || input.len() > max_input_bytes || max_input_bytes > MAX_INPUT_BYTES {
            return Err(EngineeringError::Capacity("XSD worker input"));
        }
        self.check_authority(&cancelled, deadline).await?;
        let mut command = self.command(dialect, input.len(), max_input_bytes);
        let mut child = command
            .spawn()
            .map_err(|error| EngineeringError::io("start XSD validator", error))?;
        let (Some(group), Some(stdin), Some(stdout), Some(stderr)) = (
            child.id().and_then(|id| i32::try_from(id).ok()),
            child.stdin.take(),
            child.stdout.take(),
            child.stderr.take(),
        ) else {
            child
                .kill()
                .await
                .map_err(|error| EngineeringError::io("reap incomplete XSD worker", error))?;
            return Err(EngineeringError::ValidatorUnavailable(
                "incomplete XSD worker process or pipes".into(),
            ));
        };
        let mut pipes = JoinSet::new();
        pipes.spawn(async move {
            let mut stdin = stdin;
            // A worker can hit its heap limit before reading the entire body.
            // Preserve that exit, but never trust a verdict on an incomplete write.
            let written = async {
                stdin.write_all(&input).await?;
                stdin.shutdown().await
            }
            .await;
            match written {
                Ok(()) => Ok(PipeResult::Input(true)),
                Err(error)
                    if matches!(
                        error.kind(),
                        StdErrorKind::BrokenPipe | StdErrorKind::ConnectionReset
                    ) =>
                {
                    Ok(PipeResult::Input(false))
                }
                Err(error) => Err(EngineeringError::io("send XSD worker input", error)),
            }
        });
        self.worker.collect(
            &mut pipes,
            stdout,
            stderr,
            self.settings.max_diagnostic_bytes,
        );
        let mut sent = false;
        let mut stdout_bytes = Vec::new();
        let mut stderr_bytes = Vec::new();
        // The unreaped leader pins its group even when a descendant holds a pipe.
        // A child status is usable only after all three pipe owners have joined.
        let failure = loop {
            let drained = pipes.is_empty();
            let task = tokio::select! {
                biased;
                _ = cancelled.cancelled() => break EngineeringError::Stopping,
                _ = time::sleep_until(deadline) => break EngineeringError::Deadline,
                task = pipes.join_next(), if !drained => task,
                status = child.wait(), if drained => {
                    let status = status.map_err(|error| EngineeringError::io("reap validator", error))?;
                    self.check_authority(&cancelled, deadline).await?;
                    return self.outcome(status.code(), sent, &stdout_bytes, &stderr_bytes);
                }
            };
            match task {
                Some(Ok(Ok(PipeResult::Output(OutputKind::Stderr, bytes)))) => stderr_bytes = bytes,
                Some(Ok(Ok(PipeResult::Output(OutputKind::Stdout, bytes)))) => stdout_bytes = bytes,
                Some(Ok(Ok(PipeResult::Input(complete)))) => sent = complete,
                Some(Ok(Err(error))) => break error,
                Some(Err(error)) => break EngineeringError::Task(error.to_string()),
                None => continue,
            }
        };
        match failure {
            EngineeringError::Deadline => self.quota.refuse_validator(ValidatorRefusal::Deadline),
            EngineeringError::DiagnosticLimit => {
                self.quota.refuse_validator(ValidatorRefusal::Diagnostics);
            }
            _ => {}
        }

        // A group signal can race a normal exit. Preserve the first refusal and
        // still require a real wait. If signalling failed, close our pipe ends
        // instead of waiting indefinitely for an inherited writer to send EOF.
        if let Err(error) = signal_group(group, &mut child) {
            warn!(group, %error, "XSD worker group termination was not confirmed");
            pipes.abort_all();
        }
        while let Some(task) = pipes.join_next().await {
            match task {
                Ok(Err(error)) => warn!(group, %error, "XSD worker pipe failed during retirement"),
                Err(error) if !error.is_cancelled() => {
                    warn!(group, %error, "XSD worker pipe task failed during retirement");
                }
                _ => {}
            }
        }
        child
            .wait()
            .await
            .map_err(|error| EngineeringError::io("reap stopped validator", error))?;
        Err(failure)
    }

    fn check_admission(
        &self,
        cancelled: &Cancellation,
        deadline: Instant,
    ) -> Result<(), EngineeringError> {
        if cancelled.is_cancelled() {
            return Err(EngineeringError::Stopping);
        }
        if Instant::now() >= deadline {
            self.quota.refuse_validator(ValidatorRefusal::Deadline);
            return Err(EngineeringError::Deadline);
        }
        Ok(())
    }

    /// Cache hits do not run a worker, but still need a live image and original authorization.
    pub(super) async fn check_authority(
        &self,
        cancelled: &Cancellation,
        deadline: Instant,
    ) -> Result<(), EngineeringError> {
        #[cfg(target_os = "macos")]
        self.check_image(cancelled, deadline).await?;
        self.check_admission(cancelled, deadline)
    }

    #[cfg(target_os = "macos")]
    async fn check_image(
        &self,
        cancelled: &Cancellation,
        deadline: Instant,
    ) -> Result<(), EngineeringError> {
        if let Some(reason) = self.unavailable_reason() {
            return Err(EngineeringError::ValidatorUnavailable(reason.to_owned()));
        }
        let observed = tokio::select! {
            biased;
            _ = cancelled.cancelled() => Err(EngineeringError::Stopping),
            _ = time::sleep_until(deadline) => {
                self.quota.refuse_validator(ValidatorRefusal::Deadline);
                Err(EngineeringError::Deadline)
            }
            result = self.worker.image.check() => result,
        };
        if let Err(EngineeringError::ValidatorUnavailable(reason)) = &observed {
            self.image_failure.get_or_init(|| reason.clone());
        }
        observed?;
        // Another job can observe the replacement while this lookup is in flight.
        if let Some(reason) = self.unavailable_reason() {
            return Err(EngineeringError::ValidatorUnavailable(reason.to_owned()));
        }
        Ok(())
    }

    /// Neither a successful exit nor a marker alone is a validation verdict.
    pub(super) fn outcome(
        &self,
        code: Option<i32>,
        sent: bool,
        stdout: &[u8],
        stderr: &[u8],
    ) -> Result<(), EngineeringError> {
        match (code, stdout) {
            (Some(0), VALID) if sent && stderr.is_empty() => Ok(()),
            (Some(INVALID), REJECTED) if sent => {
                let message = str::from_utf8(stderr)
                    .ok()
                    .filter(|reason| {
                        !reason.trim().is_empty() && !reason.chars().any(char::is_control)
                    })
                    .ok_or_else(|| {
                        EngineeringError::ValidatorUnavailable(
                            "invalid XSD rejection diagnostic".into(),
                        )
                    })?;
                Err(EngineeringError::SchemaRejected(message.to_owned()))
            }
            (Some(HEAP), b"") if stderr.is_empty() => {
                self.quota.refuse_validator(ValidatorRefusal::Heap);
                Err(EngineeringError::Capacity("XSD worker heap"))
            }
            (Some(NATIVE_MEMORY), b"") if stderr.is_empty() => {
                self.quota.refuse_validator(ValidatorRefusal::NativeMemory);
                Err(EngineeringError::Capacity("XSD worker allocations"))
            }
            (Some(DIAGNOSTICS), b"") if stderr.is_empty() => {
                self.quota.refuse_validator(ValidatorRefusal::Diagnostics);
                Err(EngineeringError::DiagnosticLimit)
            }
            _ => Err(EngineeringError::ValidatorUnavailable(format!(
                "invalid XSD worker result (exit {code:?}, input complete {sent}, output bytes {})",
                stdout.len()
            ))),
        }
    }

    /// No schema path, inherited environment or caller-controlled arguments.
    fn command(&self, dialect: Dialect, length: usize, max_input_bytes: usize) -> Command {
        let arguments = [
            dialect.identifier().to_owned(),
            length.to_string(),
            max_input_bytes.to_string(),
            self.settings.validator_heap_bytes.to_string(),
            self.settings.max_diagnostic_bytes.to_string(),
            SDK_BUILD_ID.to_owned(),
        ];
        self.worker.command(&self.settings, arguments)
    }
}

/// A named output stream, owned through EOF rather than detached on cancellation.
pub(super) enum OutputKind {
    Stdout,
    Stderr,
}

/// Completion evidence from one input/output pipe.
pub(super) enum PipeResult {
    Input(bool),
    Output(OutputKind, Vec<u8>),
}

/// Drain one stream while charging a shared cumulative count before allocation.
pub(super) async fn read_output<R: AsyncRead + Unpin>(
    mut reader: R,
    total: Arc<AtomicUsize>,
    maximum: usize,
    kind: OutputKind,
) -> Result<PipeResult, EngineeringError> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let read = reader
            .read(&mut buffer)
            .await
            .map_err(|error| EngineeringError::io("read validator output", error))?;
        if read == 0 {
            return Ok(PipeResult::Output(kind, bytes));
        }
        total
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(read).filter(|used| *used <= maximum)
            })
            .map_err(|_| EngineeringError::DiagnosticLimit)?;
        bytes
            .try_reserve(read)
            .map_err(|_| EngineeringError::Capacity("validator diagnostics"))?;
        bytes.extend_from_slice(&buffer[..read]);
    }
}

/// Signal only our unreaped process group; ESRCH means it already exited.
fn signal_group(group: i32, child: &mut Child) -> Result<(), EngineeringError> {
    #[cfg(unix)]
    match killpg(Pid::from_raw(group), Signal::SIGKILL) {
        Ok(()) | Err(Errno::ESRCH) => Ok(()),
        Err(error) => {
            // The leader is still our unreaped child. Request its termination as
            // well, while preserving the group failure for the owned worker.
            child
                .start_kill()
                .map_err(|error| EngineeringError::io("stop validator leader", error))?;
            Err(EngineeringError::io(
                "stop validator group",
                IoError::from_raw_os_error(error as i32),
            ))
        }
    }
    #[cfg(not(unix))]
    {
        let _ = group;
        child
            .start_kill()
            .map_err(|error| EngineeringError::io("stop validator", error))
    }
}
