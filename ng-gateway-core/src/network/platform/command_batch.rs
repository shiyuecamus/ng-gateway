//! Bounded output and actual process retirement for the existing native command batch.

#[cfg(target_os = "macos")]
use super::{interface_commands::InterfaceCommands, native_input};
use ng_gateway_domain::{
    error::{NGError, NGResult},
    web::input::RequestInput,
};
use ng_gateway_runtime::admission::{
    output::{Buffer, Output},
    ByteLease,
};
#[cfg(target_os = "macos")]
use ng_gateway_runtime::allocation::Shared;
#[cfg(unix)]
use nix::{
    errno::Errno,
    sys::signal::{killpg, Signal},
    unistd::Pid,
};
use std::{
    ffi::OsString,
    fmt,
    future::poll_fn,
    io::{self, Write},
    process::{ExitStatus, Stdio},
};
#[cfg(target_os = "macos")]
use tokio::runtime::Handle;
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
};
use tracing::{debug, error, warn};

/// One existing native slot owns the complete batch and every child wait.
#[cfg(target_os = "macos")]
pub(super) async fn run(program: &'static str, commands: InterfaceCommands) -> NGResult<()> {
    let context = commands.context();
    let original = context.origin().allocation_budget().clone();
    let request = Shared::try_new(&original, move || context.map(|()| commands))
        .map_err(NGError::network_admission)?;
    let completed = native_input(request, move |request| {
        // The host's PreparedBlockingTask enters the original owning runtime.
        let runtime = Handle::try_current().map_err(|_| NGError::ServiceUnavailable)?;
        let context = request.context();
        let owner = context
            .origin()
            .output_owner()
            .map_err(NGError::network_admission)?;
        let mut views = request.views().map_err(NGError::network_admission)?;
        runtime.block_on(async {
            for command in request.iter() {
                for (slot, text) in views.iter_mut().zip(command.strings()) {
                    *slot = text;
                }
                read_child(&context, &owner, program, &views[..command.len()], &[]).await?;
            }
            Ok(())
        })
    })
    .await?;
    drop(completed);
    Ok(())
}

/// Keep the original display order without constructing an uncharged joined String.
struct CommandLine<'a> {
    program: &'a str,
    args: &'a [&'a str],
}

impl fmt::Display for CommandLine<'_> {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(output, "{} ", self.program)?;
        for (index, value) in self.args.iter().enumerate() {
            if index != 0 {
                output.write_str(" ")?;
            }
            output.write_str(value)?;
        }
        Ok(())
    }
}

/// Native UTF-8 lossiness and Unicode trim, rendered directly into admitted backing.
struct LossyTrimmed<'a>(&'a [u8]);

impl<'a> LossyTrimmed<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        let mut start = None;
        let mut end = 0;
        let mut offset = 0;
        for chunk in bytes.utf8_chunks() {
            for (index, value) in chunk.valid().char_indices() {
                if !value.is_whitespace() {
                    start.get_or_insert(offset + index);
                    end = offset + index + value.len_utf8();
                }
            }
            offset += chunk.valid().len();
            if !chunk.invalid().is_empty() {
                start.get_or_insert(offset);
                offset += chunk.invalid().len();
                end = offset;
            }
        }
        Self(&bytes[start.unwrap_or(end)..end])
    }
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Display for LossyTrimmed<'_> {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        for chunk in self.0.utf8_chunks() {
            output.write_str(chunk.valid())?;
            if !chunk.invalid().is_empty() {
                output.write_str("\u{fffd}")?;
            }
        }
        Ok(())
    }
}

/// Receive native lossy UTF-8 text before copying it into the retained request data scope.
pub(in crate::network) fn lossy_text(context: &RequestInput<()>, bytes: &[u8]) -> NGResult<String> {
    context
        .derive(|| {
            let mut credit = ByteLease::new(context.origin().allocation_budget().clone());
            let text = super::settings_data::formatted(
                &mut credit,
                format_args!("{}", LossyTrimmed::new(bytes)),
            )?;
            Ok((text, credit))
        })
        .map(|value| value.into_parts().value)
        .map_err(NGError::network_admission)
}

fn diagnostic(context: &RequestInput<()>, bytes: Buffer) -> NGResult<String> {
    context
        .derive(|| {
            let source =
                std::str::from_utf8(bytes.as_ref()).map_err(|_| io::ErrorKind::InvalidData)?;
            let credit = context
                .origin()
                .allocation_budget()
                .reserve(source.len())
                .ok_or(io::ErrorKind::OutOfMemory)?;
            let mut text = String::new();
            text.try_reserve_exact(source.len())
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            if text.capacity() != source.len() {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            text.push_str(source);
            Ok((text, credit))
        })
        .map(|value| value.into_parts().value)
        .map_err(NGError::network_admission)
}

fn io_failure(
    context: &RequestInput<()>,
    owner: &Output,
    line: &CommandLine<'_>,
    cause: io::Error,
) -> NGError {
    let projected = (|| {
        let mut bytes = Buffer::new(owner.clone())?;
        write!(bytes, "Command execution failed: {line} — {cause}")?;
        Ok::<_, io::Error>(bytes)
    })();
    match projected {
        Ok(bytes) => match diagnostic(context, bytes) {
            Ok(message) => NGError::Error(message),
            Err(error) => {
                warn!(%cause, "network command diagnostic admission refused");
                error
            }
        },
        Err(error) => {
            warn!(%cause, "network command diagnostic backing refused");
            NGError::network_admission(error)
        }
    }
}

fn status_failure(
    context: &RequestInput<()>,
    owner: &Output,
    line: &CommandLine<'_>,
    status: ExitStatus,
    stdout: &[u8],
    stderr: &[u8],
) -> NGError {
    let projected = (|| {
        let mut bytes = Buffer::new(owner.clone())?;
        let stderr = LossyTrimmed::new(stderr);
        let stdout = LossyTrimmed::new(stdout);
        write!(
            bytes,
            "Command execution failed: {line} — exit code {:?}: {stderr}",
            status.code()
        )?;
        if !stdout.is_empty() {
            write!(bytes, " | stdout: {stdout}")?;
        }
        Ok::<_, io::Error>(bytes)
    })();
    match projected {
        Ok(bytes) => match diagnostic(context, bytes) {
            Ok(message) => NGError::Error(message),
            Err(error) => {
                warn!(code = ?status.code(), "network command status diagnostic admission refused");
                error
            }
        },
        Err(error) => {
            warn!(code = ?status.code(), "network command status backing refused");
            NGError::network_admission(error)
        }
    }
}

/// Request group termination, preserving a primary read/cancellation error separately.
fn stop_child(group: u32, child: &mut Child) -> io::Result<()> {
    #[cfg(unix)]
    {
        let group = i32::try_from(group).map_err(|_| io::ErrorKind::InvalidData)?;
        match killpg(Pid::from_raw(group), Signal::SIGKILL) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(error) => {
                if let Err(leader) = child.start_kill() {
                    warn!(%leader, "network command leader termination failed");
                }
                Err(io::Error::from_raw_os_error(error as i32))
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = group;
        child.start_kill()
    }
}

/// Read one actual child with admitted output, cancellation, and an unconditional real wait.
pub(in crate::network) async fn read_child(
    context: &RequestInput<()>,
    owner: &Output,
    program: &str,
    args: &[&str],
    environment: &[(&str, &str)],
) -> NGResult<Buffer> {
    context.check().map_err(NGError::network_admission)?;
    owner.check_output().map_err(NGError::network_admission)?;
    let mut stdout = Buffer::new(owner.clone()).map_err(NGError::network_admission)?;
    let mut stderr = Buffer::new(owner.clone()).map_err(NGError::network_admission)?;
    // Two fixed read stages are bounded by the one existing native slot.
    let _staging: ByteLease = context
        .origin()
        .allocation_budget()
        .reserve(std::mem::size_of::<[[u8; 8192]; 2]>())
        .ok_or_else(|| NGError::network_admission(io::ErrorKind::OutOfMemory.into()))?;
    // Command owns its program/argument/environment OsString copies until its real child wait.
    // Admit their visible records and text before constructing those receiving representations.
    let records = std::alloc::Layout::array::<OsString>(
        args.len().checked_add(1).ok_or(NGError::DataAdmission)?,
    )
    .map_err(|_| NGError::DataAdmission)?
    .size();
    let env_records = std::alloc::Layout::array::<(OsString, OsString)>(environment.len())
        .map_err(|_| NGError::DataAdmission)?
        .size();
    let text = args
        .iter()
        .try_fold(program.len(), |total, value| total.checked_add(value.len()))
        .and_then(|total| {
            environment.iter().try_fold(total, |total, (key, value)| {
                total.checked_add(key.len())?.checked_add(value.len())
            })
        })
        .ok_or(NGError::DataAdmission)?;
    let copies = records
        .checked_add(env_records)
        .and_then(|records| {
            text.checked_mul(2)
                .and_then(|text| records.checked_add(text))
        })
        .ok_or(NGError::DataAdmission)?;
    let _command_credit = owner
        .allocation_budget()
        .reserve(copies)
        .ok_or_else(|| NGError::network_admission(io::ErrorKind::OutOfMemory.into()))?;
    let line = CommandLine { program, args };
    debug!(command = %line, "Running network configuration command");
    let mut command = Command::new(program);
    command
        .args(args)
        .envs(environment.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|cause| io_failure(context, owner, &line, cause))?;
    let group = match child.id() {
        Some(group) => group,
        None => {
            child
                .wait()
                .await
                .map_err(|cause| io_failure(context, owner, &line, cause))?;
            return Err(NGError::ServiceUnavailable);
        }
    };
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let received = async {
        let out = out.as_mut().ok_or(io::ErrorKind::InvalidData)?;
        let err = err.as_mut().ok_or(io::ErrorKind::InvalidData)?;
        let mut out_open = true;
        let mut err_open = true;
        let mut out_bytes = [0u8; 8192];
        let mut err_bytes = [0u8; 8192];
        while out_open || err_open {
            tokio::select! {
                biased;
                stopped = poll_fn(|cx| match owner.poll_output(cx) {
                    Ok(()) => std::task::Poll::Pending,
                    Err(error) => std::task::Poll::Ready(error),
                }) => return Err(stopped),
                count = out.read(&mut out_bytes), if out_open => {
                    let count = count?;
                    if count == 0 { out_open = false; } else { stdout.write_all(&out_bytes[..count])?; }
                },
                count = err.read(&mut err_bytes), if err_open => {
                    let count = count?;
                    if count == 0 { err_open = false; } else { stderr.write_all(&err_bytes[..count])?; }
                },
            }
        }
        tokio::select! {
            biased;
            stopped = poll_fn(|cx| match owner.poll_output(cx) {
                Ok(()) => std::task::Poll::Pending,
                Err(error) => std::task::Poll::Ready(error),
            }) => Err(stopped),
            status = child.wait() => status,
        }
    }.await;
    drop(out);
    drop(err);
    match received {
        Ok(status) if status.success() => Ok(stdout),
        Ok(status) => Err(status_failure(
            context,
            owner,
            &line,
            status,
            stdout.as_ref(),
            stderr.as_ref(),
        )),
        Err(primary) => {
            if let Err(secondary) = stop_child(group, &mut child) {
                error!(%secondary, %primary, group, "network command termination failed; primary outcome retained");
            }
            if let Err(join) = child.wait().await {
                error!(%join, %primary, group, "network command actual wait failed");
                return Err(NGError::ServiceUnavailable);
            }
            if matches!(
                primary.kind(),
                io::ErrorKind::OutOfMemory
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::TimedOut
            ) {
                Err(NGError::network_admission(primary))
            } else {
                Err(io_failure(context, owner, &line, primary))
            }
        }
    }
}

#[cfg(test)]
mod native_input_tests {
    use super::*;
    use futures::task::AtomicWaker;
    use ng_gateway_runtime::{
        admission::{
            blocking::BlockingWork, future::AdmittedFuture, output::OutputOwner, ByteBudget,
        },
        execution::{RuntimeContext, RuntimeOwner},
    };
    #[cfg(unix)]
    use nix::sys::signal::kill;
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    use std::{
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        task::Context,
    };

    #[derive(Debug)]
    struct Gate {
        original: ByteBudget,
        stopped: AtomicBool,
        timed_out: AtomicBool,
        wake: AtomicWaker,
    }

    #[derive(Debug)]
    struct TestOutput(Arc<Gate>);

    impl OutputOwner for TestOutput {
        fn check_output(&self) -> io::Result<()> {
            if self.0.timed_out.load(Ordering::Acquire) {
                Err(io::ErrorKind::TimedOut.into())
            } else if self.0.stopped.load(Ordering::Acquire) {
                Err(io::ErrorKind::ConnectionAborted.into())
            } else {
                Ok(())
            }
        }
        fn poll_output(&self, context: &mut Context<'_>) -> io::Result<()> {
            self.0.wake.register(context.waker());
            self.check_output()
        }
        fn allocation_budget(&self) -> &ByteBudget {
            &self.0.original
        }
        fn spawn_blocking(
            &self,
            _: BlockingWork,
        ) -> io::Result<AdmittedFuture<'static, io::Result<()>>> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn cancel_output(&self) {
            self.0.stopped.store(true, Ordering::Release);
            self.0.wake.wake();
        }
    }

    fn fixture(original: &ByteBudget) -> io::Result<(RequestInput<()>, Output, Arc<Gate>)> {
        let context = crate::request_input_fixture::input(original, || ())?;
        let gate = Arc::new(Gate {
            original: original.clone(),
            stopped: AtomicBool::new(false),
            timed_out: AtomicBool::new(false),
            wake: AtomicWaker::new(),
        });
        let output = Output::new(TestOutput(Arc::clone(&gate)))?;
        Ok((context, output, gate))
    }

    #[test]
    fn native_lossy_unicode_trim_and_command_display_are_byte_exact(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for value in [
            b"".as_slice(),
            b"  text\n",
            b"\xff x\xc0\xaf\n",
            b"\xe2\x82",
            b"\x80 \xfe",
            "\u{2003}\u{a0}字\u{2002}".as_bytes(),
            b" \xe2\x82\xac\xff \r\n",
            b" \xf0\x9f\x98\x80 \xff\xe2\x82 ",
        ] {
            assert_eq!(
                format!("{}", LossyTrimmed::new(value)),
                String::from_utf8_lossy(value).trim()
            );
        }
        let line = CommandLine {
            program: "networksetup",
            args: &["-setmanual", "a b", "文字"],
        };
        assert_eq!(line.to_string(), "networksetup -setmanual a b 文字");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn native_nonzero_status_diagnostic_keeps_error_family_text_and_receipt(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let (context, owner, gate) = fixture(&original)?;
        let line = CommandLine {
            program: "netsh",
            args: &["a", "b"],
        };
        let error = status_failure(
            &context,
            &owner,
            &line,
            ExitStatus::from_raw(7 << 8),
            b" \xff out\n",
            b"  err\n",
        );
        assert_eq!(
            error.to_string(),
            "Command execution failed: netsh a b — exit code Some(7): err | stdout: \u{fffd} out"
        );
        drop(error);
        drop(owner);
        drop(gate);
        drop(context);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    #[cfg(unix)]
    fn owned_runtime(
        original: &ByteBudget,
    ) -> io::Result<(tokio::runtime::Runtime, RuntimeContext)> {
        Ok(RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original.clone(),
        )?
        .into())
    }

    /// Creation precedes printf data; cancellation waits for the complete newline-terminated PID.
    #[cfg(unix)]
    async fn wait_for_child_pid(path: &std::path::Path) -> Result<i32, Box<dyn std::error::Error>> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match std::fs::read_to_string(path) {
                Ok(text) if text.ends_with('\n') => {
                    let pid = text.trim().parse::<i32>()?;
                    if pid <= 0 {
                        return Err("invalid native child PID witness".into());
                    }
                    return Ok(pid);
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("native child did not publish its complete PID".into());
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    #[cfg(unix)]
    fn assert_reaped(path: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
        let pid: i32 = std::fs::read_to_string(path)?.trim().parse()?;
        assert_eq!(
            kill(Pid::from_raw(pid), None),
            Err(Errno::ESRCH),
            "owned fixture child was not reaped"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_fixture_success_and_failure_return_only_after_actual_child_wait(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution) = owned_runtime(&original)?;
        let (context, owner, gate) = fixture(&original)?;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("child-pid");
        let path = path.to_str().ok_or("fixture path is not UTF-8")?;
        runtime.block_on(async {
            let before = original.used_bytes();
            let output = read_child(
                &context,
                &owner,
                "/bin/sh",
                &["-c", "printf $$ > \"$1\"; printf ok", "fixture", path],
                &[],
            )
            .await?;
            assert_reaped(std::path::Path::new(path))?;
            assert_eq!(output.as_ref(), b"ok");
            assert!(original.used_bytes() > before);
            drop(output);
            assert_eq!(original.used_bytes(), before);
            let error = read_child(
                &context,
                &owner,
                "/bin/sh",
                &[
                    "-c",
                    "printf $$ > \"$1\"; printf 'out\\n'; printf 'err\\n' >&2; exit 7",
                    "fixture",
                    path,
                ],
                &[],
            )
            .await
            .err()
            .ok_or("nonzero command succeeded")?;
            assert!(error
                .to_string()
                .ends_with("exit code Some(7): err | stdout: out"));
            assert_reaped(std::path::Path::new(path))?;
            Ok::<_, Box<dyn std::error::Error>>(())
        })?;
        drop(owner);
        drop(gate);
        drop(context);
        drop(runtime);
        drop(execution);
        Ok(())
    }

    /// The read receiver keeps original lossy/trim text while refusing before its copy.
    #[test]
    fn read_output_text_refusal_preserves_the_domain_then_recovers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let (context, owner, gate) = fixture(&original)?;
        let before = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - before)
            .ok_or("text pressure")?;
        assert!(matches!(
            lossy_text(&context, b" \t\xffx\n"),
            Err(NGError::NetworkAdmission(
                ng_gateway_domain::error::network::NetworkAdmissionError::Capacity(_)
            ))
        ));
        drop(pressure);
        assert_eq!(original.used_bytes(), before);
        let value = lossy_text(&context, b" \t\xffx\n")?;
        assert_eq!(value, "\u{fffd}x");
        assert!(context.storage_credit().bytes() >= value.capacity());
        drop(value);
        drop(owner);
        drop(gate);
        drop(context);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_fixture_output_refusal_kills_and_reaps_before_returning_capacity(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution) = owned_runtime(&original)?;
        let (context, owner, gate) = fixture(&original)?;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("child-pid");
        let path = path.to_str().ok_or("fixture path is not UTF-8")?;
        let before = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - before - 64 * 1024)
            .ok_or("output quota fixture")?;
        let result = runtime.block_on(read_child(&context, &owner, "/bin/sh", &[
            "-c", "printf $$ > \"$1\"; i=0; while [ $i -lt 8192 ]; do printf 0123456789abcdef; i=$((i+1)); done", "fixture", path,
        ], &[]));
        assert!(matches!(
            result,
            Err(NGError::NetworkAdmission(
                ng_gateway_domain::error::network::NetworkAdmissionError::Capacity(_)
            ))
        ));
        assert_reaped(std::path::Path::new(path))?;
        drop(pressure);
        runtime.block_on(read_child(
            &context,
            &owner,
            "/usr/bin/printf",
            &["recovered"],
            &[],
        ))?;
        drop(owner);
        drop(gate);
        drop(context);
        drop(runtime);
        drop(execution);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_fixture_original_cancellation_waits_for_killed_child(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution) = owned_runtime(&original)?;
        let (context, owner, gate) = fixture(&original)?;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("child-pid");
        let text = path.to_str().ok_or("fixture path is not UTF-8")?;
        runtime.block_on(async {
            let arguments = [
                "-c",
                r#"printf '%s\n' "$$" > "$1"; exec sleep 30"#,
                "fixture",
                text,
            ];
            let run = read_child(&context, &owner, "/bin/sh", &arguments, &[]);
            let cancel = async {
                wait_for_child_pid(&path).await?;
                gate.stopped.store(true, Ordering::Release);
                gate.wake.wake();
                Ok::<(), Box<dyn std::error::Error>>(())
            };
            let (result, cancelled) = tokio::join!(run, cancel);
            cancelled?;
            assert!(matches!(
                result,
                Err(NGError::NetworkAdmission(
                    ng_gateway_domain::error::network::NetworkAdmissionError::Unavailable(_)
                ))
            ));
            Ok::<(), Box<dyn std::error::Error>>(())
        })?;
        assert_reaped(&path)?;
        drop(owner);
        drop(gate);
        drop(context);
        drop(runtime);
        drop(execution);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn restore_environment_nonzero_failure_prevents_followup_after_actual_wait(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution) = owned_runtime(&original)?;
        let (context, owner, gate) = fixture(&original)?;
        let directory = tempfile::tempdir()?;
        let pid = directory.path().join("child-pid");
        let value = directory.path().join("value");
        let late = directory.path().join("unexpected-followup");
        let result = runtime.block_on(async {
            read_child(
                &context,
                &owner,
                "/bin/sh",
                &[
                    "-c",
                    "printf $$ > \"$1\"; printf '%s' \"$NG_RESTORE_FIXTURE\" > \"$2\"; exit 7",
                    "fixture",
                    pid.to_str().ok_or(NGError::ServiceUnavailable)?,
                    value.to_str().ok_or(NGError::ServiceUnavailable)?,
                ],
                &[
                    ("NG_RESTORE_FIXTURE", "first"),
                    ("NG_RESTORE_FIXTURE", "office 字"),
                ],
            )
            .await?;
            read_child(
                &context,
                &owner,
                "/bin/sh",
                &[
                    "-c",
                    "printf late > \"$1\"",
                    "fixture",
                    late.to_str().ok_or(NGError::ServiceUnavailable)?,
                ],
                &[],
            )
            .await
        });
        assert_reaped(&pid)?;
        assert_eq!(std::fs::read_to_string(&value)?, "office 字");
        let Err(NGError::Error(message)) = result else {
            return Err(format!(
                "native restoration failure was erased; followup_executed={}",
                late.exists()
            )
            .into());
        };
        assert!(message.contains("exit code Some(7)"));
        assert!(
            !late.exists(),
            "a failed restore must not start follow-up native work"
        );
        drop(owner);
        drop(gate);
        drop(context);
        drop(runtime);
        drop(execution);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn restore_environment_cancellation_is_not_downgraded_and_waits_for_child(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for timed_out in [false, true] {
            let original = ByteBudget::try_new(64 * 1024 * 1024)?;
            let (runtime, execution) = owned_runtime(&original)?;
            let (context, owner, gate) = fixture(&original)?;
            let directory = tempfile::tempdir()?;
            let pid = directory.path().join("child-pid");
            let watched = pid.clone();
            let signal = Arc::clone(&gate);
            let stopped = runtime.block_on(async {
                let cancel = async move {
                    wait_for_child_pid(&watched).await?;
                    signal.timed_out.store(timed_out, Ordering::Release);
                    signal.stopped.store(true, Ordering::Release);
                    signal.wake.wake();
                    Ok::<(), Box<dyn std::error::Error>>(())
                };
                let arguments = [
                    "-c",
                    r#"printf '%s\n' "$$" > "$1"; while :; do :; done"#,
                    "fixture",
                    pid.to_str().ok_or("pid fixture is not UTF-8")?,
                ];
                let environment = [("NG_RESTORE_FIXTURE", "cancel")];
                let child = read_child(&context, &owner, "/bin/sh", &arguments, &environment);
                let (result, cancelled) = tokio::join!(child, cancel);
                cancelled?;
                Ok::<_, Box<dyn std::error::Error>>(result)
            })?;
            if timed_out {
                assert!(matches!(
                    stopped,
                    Err(NGError::NetworkAdmission(
                        ng_gateway_domain::error::network::NetworkAdmissionError::Deadline(_)
                    ))
                ));
            } else {
                assert!(matches!(stopped, Err(NGError::NetworkAdmission(_))));
            }
            assert_reaped(&pid)?;
            drop(owner);
            drop(gate);
            drop(context);
            drop(runtime);
            drop(execution);
        }
        Ok(())
    }
}
