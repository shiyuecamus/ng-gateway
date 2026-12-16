//! Drive the same stdin, argument and pipe boundaries as the engineering owner.
use anyhow::{ensure, Context, Result as AnyhowResult};
use std::{
    env, fs,
    io::{Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::Duration,
};

/// Only the fixture's private executable name selects the injected fault.
fn launch(dir: &Path, role: &str, xml: &[u8]) -> AnyhowResult<Child> {
    let source = env::var_os("CARGO_BIN_EXE_ng-gateway-verification-peer")
        .context("Missing peer program")?;
    let tool = dir.join(role);
    fs::copy(source, &tool)?;
    let mut child = Command::new(tool)
        .args([
            "--nonet",
            "--nocatalogs",
            "--noout",
            "--maxmem",
            "1048576",
            "--schema",
            "probe.xsd",
            "-",
        ])
        .current_dir(dir)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child.stdin.take().context("No XML input")?.write_all(xml)?;
    Ok(child)
}

/// A backend responding correctly to the first marker must reject the whitespace probe.
#[test]
fn classic_success_and_valid_whitespace_refusal_have_distinct_exits() -> AnyhowResult<()> {
    for (document, code) in [
        ("<Header id='validator-boot-probe'/>", 0),
        ("<Header/>", 3),
        ("<NSD id='  1  '/>", 3),
    ] {
        let dir = tempfile::tempdir()?;
        let mut child = launch(dir.path(), "reject-whitespace", document.as_bytes())?;
        assert_eq!(child.wait()?.code(), Some(code));
    }
    Ok(())
}

/// Closing the read end must leave the flood fixture live for explicit cancellation.
#[test]
fn a_closed_diagnostic_pipe_does_not_release_the_owned_child() -> AnyhowResult<()> {
    for name in ["diagnostic-flood", "deadline"] {
        let dir = tempfile::tempdir()?;
        let mut child = launch(dir.path(), name, b"<SCL/>")?;
        let mut output = child.stdout.take().context("No diagnostics")?;
        if name == "diagnostic-flood" {
            let mut sample = [0; 129];
            output.read_exact(&mut sample)?;
            assert_eq!(sample, [b'x'; 129]);
        }
        drop(output);
        thread::sleep(Duration::from_millis(75));
        ensure!(
            child.try_wait()?.is_none(),
            "Backend retired before cancellation"
        );
        child.kill()?;
        assert!(!child.wait()?.success());
    }
    Ok(())
}
