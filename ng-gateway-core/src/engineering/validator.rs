//! Trusted local XSD validation with owned process, pipe and exit boundaries.

use super::{
    input::diagnostic,
    quota_meter::{EngineeringQuotaMeter, ValidatorRefusal},
};
use bytes::Bytes;
use ng_gateway_domain::{error::engineering::EngineeringError, settings::EngineeringSettings};
use ng_proto_iec61850::{nsd::schema::Format, scl::Profile};
#[cfg(unix)]
use nix::{
    errno::Errno,
    sys::signal::{killpg, Signal},
    unistd::Pid,
};
use std::{
    fs,
    io::Error as IoError,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tempfile::{Builder, TempDir};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    task::JoinSet,
    time::{self, timeout_at, Instant},
};
use tokio_util::sync::CancellationToken;

/// The host selects an embedded dialect; uploaded hints cannot choose a schema/include graph.
#[derive(Clone, Copy)]
pub(super) enum Dialect {
    Scl(Profile),
    Nsd(Format),
}

impl Dialect {
    /// Creation, selection and crash recovery share this one finite trusted layout.
    pub const ALL: [Self; 7] = [
        Self::Scl(Profile::Edition1),
        Self::Scl(Profile::Edition2),
        Self::Scl(Profile::Edition2_1),
        Self::Scl(Profile::Edition2_2),
        Self::Nsd(Format::V2016),
        Self::Nsd(Format::V2017B5),
        Self::Nsd(Format::V2017B6),
    ];

    pub fn directory(self) -> &'static str {
        match self {
            Self::Scl(Profile::Edition1) => "0",
            Self::Scl(Profile::Edition2) => "1",
            Self::Scl(Profile::Edition2_1) => "2",
            Self::Scl(Profile::Edition2_2) => "3",
            Self::Nsd(Format::V2016) => "nsd-2016",
            Self::Nsd(Format::V2017B5) => "nsd-2017b5",
            Self::Nsd(Format::V2017B6) => "nsd-2017b6",
        }
    }

    pub fn max_files(self) -> usize {
        match self {
            Self::Scl(profile) => profile.schema().files.len() + 1,
            Self::Nsd(format) => format.files().len(),
        }
    }

    /// Unknown files are not recursively deleted from the private artifact root.
    pub fn permits_file(self, name: &str) -> bool {
        match self {
            Self::Scl(profile) => {
                name == "LICENSE.txt" || profile.schema().files.iter().any(|file| file.name == name)
            }
            Self::Nsd(format) => format.files().iter().any(|file| file.0 == name),
        }
    }

    /// Materialize only immutable compile-time include graphs and retained notices.
    pub fn materialize(self, parent: &Path) -> Result<(), EngineeringError> {
        let path = parent.join(self.directory());
        fs::create_dir(&path)
            .map_err(|error| EngineeringError::io("create schema profile", error))?;
        match self {
            Self::Scl(profile) => {
                for file in profile.schema().files {
                    fs::write(path.join(file.name), file.bytes)
                        .map_err(|error| EngineeringError::io("write pinned schema", error))?;
                }
                fs::write(path.join("LICENSE.txt"), profile.schema().license)
                    .map_err(|error| EngineeringError::io("retain schema license", error))?;
            }
            Self::Nsd(format) => {
                for (name, bytes) in format.files() {
                    fs::write(path.join(name), bytes)
                        .map_err(|error| EngineeringError::io("write pinned NSD schema", error))?;
                }
            }
        }
        Ok(())
    }
}

impl TryFrom<&str> for Dialect {
    type Error = EngineeringError;
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::ALL
            .into_iter()
            .find(|dialect| dialect.directory() == value)
            .ok_or(EngineeringError::Integrity(
                "schema orphan has an unexpected profile entry",
            ))
    }
}

/// Private include graphs outlive every validation job owned by the service.
pub(super) struct SchemaValidator {
    /// Read-only-to-clients temporary schema root, owned until service shutdown.
    schemas: TempDir,
    /// Complete startup configuration, never influenced by uploaded XML hints.
    settings: EngineeringSettings,
    /// The same engineering owner observes both boot probes and admitted validations.
    quota: Arc<EngineeringQuotaMeter>,
}

impl SchemaValidator {
    /// Materialize the exact embedded include graphs under an owned private directory.
    pub fn new(
        settings: EngineeringSettings,
        directory: &Path,
        quota: Arc<EngineeringQuotaMeter>,
    ) -> Result<Self, EngineeringError> {
        let schemas = Builder::new()
            .prefix("schemas-boot-")
            .tempdir_in(directory)
            .map_err(|error| EngineeringError::io("create private schemas", error))?;
        for dialect in Dialect::ALL {
            dialect.materialize(schemas.path())?;
        }
        Ok(Self {
            schemas,
            settings,
            quota,
        })
    }

    /// Check both acceptance and rejection before advertising validator availability.
    pub async fn probe(&self, cancelled: &CancellationToken) -> Result<(), EngineeringError> {
        let valid = Bytes::from_static(b"<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B' release='4'><Header id='validator-boot-probe'/></SCL>");
        self.validate(
            Dialect::Scl(Profile::Edition2_1),
            valid,
            cancelled,
            Instant::now() + Duration::from_millis(self.settings.validator_timeout_ms),
        )
        .await?;
        let invalid = Bytes::from_static(b"<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B' release='4'><Header/></SCL>");
        match self
            .validate(
                Dialect::Scl(Profile::Edition2_1),
                invalid,
                cancelled,
                Instant::now() + Duration::from_millis(self.settings.validator_timeout_ms),
            )
            .await
        {
            Err(EngineeringError::SchemaRejected(_)) => {}
            Ok(()) => {
                return Err(EngineeringError::ValidatorUnavailable(
                    "validator accepted a known invalid document".into(),
                ))
            }
            Err(error) => return Err(error),
        }
        for (format, valid, invalid) in [
            (
                Format::V2016,
                Bytes::from_static(b"<NS xmlns='http://www.iec.ch/61850/2016/NSD' id='validator-probe' version=' 2007 ' revision=' B ' release=' 03 '/>"),
                Bytes::from_static(b"<NS xmlns='http://www.iec.ch/61850/2016/NSD' id='validator-probe' version='' revision='B' release='3'/>"),
            ),
            (
                Format::V2017B5,
                Bytes::from_static(b"<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='5' id='validator-probe' version=' 2007 ' revision=' B ' release=' 05 ' namespaceType=' basic '/>"),
                Bytes::from_static(b"<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='4' id='validator-probe' version=' 2007 ' revision=' B ' release=' 05 ' namespaceType=' basic '/>"),
            ),
            (
                Format::V2017B6,
                Bytes::from_static(b"<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' id='validator-probe' version=' 2007 ' publicationStage=' draftIS '/>"),
                Bytes::from_static(b"<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='7' id='validator-probe' version='2007'/>"),
            ),
            (
                Format::V2017B6,
                Bytes::from_static(b"<ServiceNS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' id='service-validator-probe' version=' 2003 '><ServiceTypeRealizations><ServiceTypeRealization titleID='MappedAddressTitle' name='MappedAddress' realize='AbstractAddress'><SubDataAttribute name='Addr' type='Octet6'/></ServiceTypeRealization></ServiceTypeRealizations></ServiceNS>"),
                Bytes::from_static(b"<ServiceNS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' id='service-validator-probe' version=' 2003 '><ServiceTypeRealizations><ServiceTypeRealization titleID='MappedAddressTitle' name='MappedAddress'/></ServiceTypeRealizations></ServiceNS>"),
            ),
            (
                Format::V2017B6,
                Bytes::from_static(b"<ApplicableServiceNS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' version=' 2 ' date=' 2025-04-28T12:00:00Z '><ServiceNsUsage id='Mapping' version='2003'><AppliesTo id='Core' version='2007' release='6'/></ServiceNsUsage></ApplicableServiceNS>"),
                Bytes::from_static(b"<ApplicableServiceNS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' version=' 2 ' date=' 2025-04-28T12:00:00Z '><ServiceNsUsage id='Mapping' version='2003'/></ApplicableServiceNS>"),
            ),
        ] {
                self.validate(
                    Dialect::Nsd(format),
                    valid,
                    cancelled,
                    Instant::now() + Duration::from_millis(self.settings.validator_timeout_ms),
                )
                .await.map_err(|error| match error {
                    EngineeringError::SchemaRejected(diagnostic) => EngineeringError::ValidatorUnavailable(format!("XSD backend failed a valid NSD whitespace/role acceptance probe: {diagnostic}")),
                    other => other,
                })?;
                match self
                    .validate(
                        Dialect::Nsd(format),
                        invalid,
                        cancelled,
                        Instant::now() + Duration::from_millis(self.settings.validator_timeout_ms),
                    )
                    .await
                {
                    Err(EngineeringError::SchemaRejected(_)) => {}
                    Ok(()) => return Err(EngineeringError::ValidatorUnavailable(
                        "validator accepted an invalid NSD coordinate".into(),
                    )),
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
        cancelled: &CancellationToken,
        caller_deadline: Instant,
    ) -> Result<(), EngineeringError> {
        let deadline = caller_deadline
            .min(Instant::now() + Duration::from_millis(self.settings.validator_timeout_ms));
        if cancelled.is_cancelled() {
            return Err(EngineeringError::Stopping);
        }
        if Instant::now() >= deadline {
            self.quota.refuse_validator(ValidatorRefusal::Deadline);
            return Err(EngineeringError::Deadline);
        }
        let mut command = self.command(dialect);
        let mut child = command
            .spawn()
            .map_err(|error| EngineeringError::io("start XSD validator", error))?;
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .ok_or_else(|| {
                EngineeringError::ValidatorUnavailable("validator has no process identity".into())
            })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            EngineeringError::ValidatorUnavailable("validator stdin is absent".into())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            EngineeringError::ValidatorUnavailable("validator stdout is absent".into())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            EngineeringError::ValidatorUnavailable("validator stderr is absent".into())
        })?;
        let output_bytes = Arc::new(AtomicUsize::new(0));
        let mut pipes = JoinSet::new();
        pipes.spawn(async move {
            let mut stdin = stdin;
            stdin
                .write_all(&input)
                .await
                .map_err(|error| EngineeringError::io("write validator input", error))?;
            stdin
                .shutdown()
                .await
                .map_err(|error| EngineeringError::io("close validator input", error))?;
            Ok(PipeResult::Input)
        });
        let maximum = self.settings.max_diagnostic_bytes;
        pipes.spawn(read_output(
            stdout,
            Arc::clone(&output_bytes),
            maximum,
            OutputKind::Stdout,
        ));
        pipes.spawn(read_output(
            stderr,
            output_bytes,
            maximum,
            OutputKind::Stderr,
        ));
        let mut stderr_bytes = Vec::new();
        let mut failure = None;
        // Do not reap before all pipe owners complete. The unreaped leader pins
        // the process-group identity, even if a descendant retains a pipe.
        while !pipes.is_empty() {
            let result = tokio::select! {
                biased;
                _ = cancelled.cancelled(), if failure.is_none() => {
                    failure = Some(EngineeringError::Stopping);
                    if let Err(error) = signal_group(group, &mut child) { failure = Some(error); }
                    continue;
                }
                _ = time::sleep_until(deadline), if failure.is_none() => {
                    self.quota.refuse_validator(ValidatorRefusal::Deadline);
                    failure = Some(EngineeringError::Deadline);
                    if let Err(error) = signal_group(group, &mut child) { failure = Some(error); }
                    continue;
                }
                result = pipes.join_next() => result,
            };
            match result {
                Some(Ok(Ok(PipeResult::Output(OutputKind::Stderr, bytes)))) => stderr_bytes = bytes,
                Some(Ok(Ok(_))) => {}
                Some(Ok(Err(error))) if failure.is_none() => {
                    if matches!(error, EngineeringError::DiagnosticLimit) {
                        self.quota.refuse_validator(ValidatorRefusal::Diagnostics);
                    }
                    failure = Some(error);
                    if let Err(error) = signal_group(group, &mut child) {
                        failure = Some(error);
                    }
                }
                Some(Err(error)) if failure.is_none() => {
                    failure = Some(EngineeringError::Task(error.to_string()));
                    if let Err(error) = signal_group(group, &mut child) {
                        failure = Some(error);
                    }
                }
                Some(Ok(Err(_)) | Err(_)) | None => {}
            }
        }
        let status = if failure.is_some() {
            child
                .wait()
                .await
                .map_err(|error| EngineeringError::io("reap stopped validator", error))?
        } else {
            tokio::select! {
                biased;
                _ = cancelled.cancelled() => { failure = Some(EngineeringError::Stopping); if let Err(error) = signal_group(group, &mut child) { failure = Some(error); } child.wait().await.map_err(|error| EngineeringError::io("reap cancelled validator", error))? }
                result = timeout_at(deadline, child.wait()) => match result {
                    Ok(result) => result.map_err(|error| EngineeringError::io("reap validator", error))?,
                    Err(_) => {
                        self.quota.refuse_validator(ValidatorRefusal::Deadline);
                        failure = Some(EngineeringError::Deadline);
                        if let Err(error) = signal_group(group, &mut child) { failure = Some(error); }
                        child.wait().await.map_err(|error| EngineeringError::io("reap expired validator", error))?
                    }
                }
            }
        };
        if let Some(error) = failure {
            return Err(error);
        }
        if status.success() {
            return Ok(());
        }
        let raw_stderr = String::from_utf8_lossy(&stderr_bytes);
        // xmllint reports its own --maxmem failure after cleanup, even if
        // trusted schema compilation failed before reading the input (exit 5).
        // An allocation failure without that final report cannot identify the heap cap.
        let exit = status.code();
        if matches!(exit, Some(5 | 9))
            && raw_stderr.lines().next_back()
                == Some(
                    format!(
                        "Maximum memory exceeded ({} bytes)",
                        self.settings.validator_heap_bytes
                    )
                    .as_str(),
                )
        {
            self.quota.refuse_validator(ValidatorRefusal::Heap);
        } else if exit == Some(9) {
            self.quota.refuse_validator(ValidatorRefusal::NativeMemory);
        }
        let stderr = diagnostic(&raw_stderr, self.settings.max_diagnostic_bytes);
        match exit {
            Some(3) => Err(EngineeringError::SchemaRejected(stderr)),
            Some(9) => Err(EngineeringError::Capacity("validator allocations")),
            _ => Err(EngineeringError::ValidatorUnavailable(format!(
                "validator exit {exit:?}: {stderr}"
            ))),
        }
    }

    /// Build a fixed argv and empty environment; uploaded metadata cannot alter it.
    fn command(&self, dialect: Dialect) -> Command {
        #[cfg(target_os = "linux")]
        let mut command = {
            let mut command = Command::new(&self.settings.prlimit_path);
            command
                .arg(format!(
                    "--as={0}:{0}",
                    self.settings.validator_address_space_bytes
                ))
                .arg(format!(
                    "--cpu={0}:{0}",
                    self.settings.validator_timeout_ms.div_ceil(1000) + 1
                ))
                .args([
                    "--core=0:0",
                    "--fsize=0:0",
                    "--nofile=64:64",
                    "--nproc=1:1",
                    "--",
                ])
                .arg(&self.settings.validator_path);
            command
        };
        #[cfg(not(target_os = "linux"))]
        let mut command = Command::new(&self.settings.validator_path);
        command
            .args(["--nonet", "--nocatalogs", "--noout", "--maxmem"])
            .arg(self.settings.validator_heap_bytes.to_string())
            .arg("--schema")
            .arg(self.schema(dialect))
            .arg("-")
            .env_clear()
            .env("LANG", "C")
            .env("XML_CATALOG_FILES", "")
            .env("SGML_CATALOG_FILES", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        command
    }

    /// Only caller-approved profile values can select these trusted schema paths.
    fn schema(&self, dialect: Dialect) -> PathBuf {
        let file = match dialect {
            Dialect::Scl(_) => "SCL.xsd",
            Dialect::Nsd(_) => "NSD.xsd",
        };
        self.schemas.path().join(dialect.directory()).join(file)
    }
}

/// A named output stream, owned through EOF rather than detached on cancellation.
enum OutputKind {
    Stdout,
    Stderr,
}

/// Completion evidence from one input/output pipe.
enum PipeResult {
    Input,
    Output(OutputKind, Vec<u8>),
}

/// Drain one stream while charging a shared cumulative count before allocation.
async fn read_output<R: AsyncRead + Unpin>(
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
