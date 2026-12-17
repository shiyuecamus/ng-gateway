//! A failed child, a silent child and a partial status must never publish active zero.
use super::{retire, supervise, Phase, Trace, Transport, READY};
use anyhow::{ensure, Result as AnyhowResult};
use rustix::process::getppid;
use serde_json::json;
#[cfg(target_os = "macos")]
use std::{
    io::{self, Write},
    thread,
};
use std::{
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::AtomicUsize,
    time::Instant,
};

fn pair() -> AnyhowResult<(Transport, PathBuf)> {
    let mut command = Command::new("/usr/bin/false");
    Transport::configure(&mut command)
}

#[test]
fn silence_requires_an_actual_timeout_and_a_reaped_native_child() -> AnyhowResult<()> {
    let (transport, serial) = pair()?;
    let mut child = Command::new("/bin/sleep")
        .arg("30")
        .stdout(Stdio::piped())
        .spawn()?;
    let start = Instant::now();
    let result = supervise(
        &mut child,
        transport,
        &serial,
        getppid(),
        &AtomicUsize::new(0),
    );
    let status = retire(&mut child)?;
    ensure!(
        start.elapsed() >= READY && !status.success() && child.try_wait()? == Some(status),
        "Premature acceptance"
    );
    assert!(result
        .err()
        .is_some_and(|e| e.to_string().contains("did not become ready")));
    Ok(())
}

#[test]
fn cancellation_and_nonzero_exit_keep_their_original_reason() -> AnyhowResult<()> {
    for cancelled in [false, true] {
        let (transport, serial) = pair()?;
        let mut command = if cancelled {
            let mut c = Command::new("/bin/sleep");
            c.arg("30");
            c
        } else {
            Command::new(if cfg!(target_os = "linux") {
                "/bin/false"
            } else {
                "/usr/bin/false"
            })
        };
        let mut child = command.stdout(Stdio::piped()).spawn()?;
        let result = supervise(
            &mut child,
            transport,
            &serial,
            getppid(),
            &AtomicUsize::new(usize::from(cancelled)),
        );
        let status = retire(&mut child)?;
        assert!(!status.success());
        let expected = if cancelled {
            "bridge cancelled"
        } else {
            "peer exited"
        };
        assert!(result
            .err()
            .is_some_and(|e| e.to_string().contains(expected)));
        assert_eq!(child.try_wait()?, Some(status));
    }
    Ok(())
}

#[test]
fn early_close_and_repeated_native_terminal_do_not_retire_unobserved_requests() -> AnyhowResult<()>
{
    let (mut transport, serial) = pair()?;
    let mut trace = Trace {
        phase: Phase::Active,
        ..Trace::default()
    };
    let missing = json!({"active":0,"reads":0,"writes":0});
    assert!(trace.accept(missing, &serial, &mut transport).is_err());
    let event =
        json!({"function":3,"address":0,"quantityOrValue":1,"reads":1,"writes":0,"atNs":10});
    assert!(trace
        .accept(event.clone(), &serial, &mut transport)?
        .is_some());
    assert!(trace.accept(event, &serial, &mut transport).is_err());
    let terminal = json!({"active":0,"reads":1,"writes":0});
    assert!(trace
        .accept(terminal.clone(), &serial, &mut transport)?
        .is_none());
    assert!(trace.accept(terminal, &serial, &mut transport).is_err());
    assert!(!transport.retired());
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn handoff_requires_a_real_newline_and_rejects_eof_even_without_a_poll_event() -> AnyhowResult<()> {
    for message in [b"".as_slice(), b"x", b"\n"] {
        let (mut binding, _) = pair()?;
        let (reader, mut writer) = io::pipe()?;
        super::nonblocking(&reader)?;
        let start = Instant::now();
        binding.awaiting = Some(start);
        binding.acknowledge(&reader)?;
        assert!(!binding.retired());
        assert_eq!(binding.awaiting, Some(start));
        writer.write_all(message)?;
        // Model a concurrent spawn retaining a writer until exec. With no input,
        // the first read after close must still be pending, not EOF or success.
        let mut inherited = Some(writer.try_clone()?);
        drop(writer);

        // A nonblocking step can still be pending. Require the actual terminal
        // transition without relying on a Darwin poll hangup notification.
        let answer = loop {
            let step = binding.acknowledge(&reader);
            if step.is_err() || binding.retired() {
                break step;
            }
            assert_eq!(binding.awaiting, Some(start));
            ensure!(start.elapsed() < READY, "No terminal state for {message:?}");
            if let Some(last) = inherited.take() {
                drop(last);
            } else {
                thread::sleep(super::POLL);
            }
        };
        if message.is_empty() {
            assert!(
                inherited.is_none(),
                "EOF reported while a writer was still open"
            );
        }
        if message == b"\n" {
            answer?;
            assert!(binding.retired());
            assert!(binding.awaiting.is_none());
        } else {
            let Err(error) = answer else {
                anyhow::bail!("Driver-open handshake accepted invalid input {message:?}");
            };
            assert_eq!(
                error.to_string(),
                "Missing Darwin driver-open handshake",
                "Unexpected result for {message:?}"
            );
            assert!(!binding.retired());
        }
    }
    Ok(())
}
