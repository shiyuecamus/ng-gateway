//! A stalled blocking job cannot hold the product's hard process boundary.

use super::{with_process_deadline, NGResult, ProcessDeadline};
use ng_gateway_app::application::deadline::Expired;
use ng_gateway_domain::settings::General;
use std::{
    env,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    process::{Command, Stdio},
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant},
};
use tokio::runtime::Builder;

#[test]
fn process_exits_while_runtime_drop_waits_for_native_work() -> NGResult<()> {
    const CHILD: &str = "NG_TEST_STALLED_RUNTIME_PROCESS";
    if env::var_os(CHILD).is_some() {
        let boundary = Arc::new(ProcessDeadline::new(&General {
            startup_timeout_ms: 500,
            ..General::default()
        })?);
        return with_process_deadline(boundary, |_| {
            let runtime = Builder::new_current_thread()
                .max_blocking_threads(1)
                .build()?;
            let (started, entered) = mpsc::sync_channel(1);
            let (_hold, gate) = mpsc::sync_channel::<()>(1);
            let _task = runtime.spawn_blocking(move || {
                if started.send(()).is_ok() {
                    let _ = gate.recv_timeout(Duration::from_secs(20));
                }
            });
            entered
                .recv_timeout(Duration::from_secs(2))
                .map_err(IoError::other)?;
            println!("native work entered");
            drop(runtime);
            Err(IoError::other("runtime unexpectedly finished before the hard deadline").into())
        });
    }

    let mut child = Command::new(env::current_exe()?)
        .args([
            "exit_deadline::process_exits_while_runtime_drop_waits_for_native_work",
            "--exact",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .stdout(Stdio::piped())
        .spawn()?;
    let by = Instant::now() + Duration::from_secs(6);
    loop {
        if child.try_wait()?.is_some() {
            let terminal = child.wait_with_output()?;
            assert_eq!(terminal.status.code(), Some(Expired::Startup.exit_code()));
            assert!(String::from_utf8_lossy(&terminal.stdout).contains("native work entered"));
            return Ok(());
        }
        if Instant::now() >= by {
            child.kill()?;
            child.wait()?;
            return Err(IoError::new(
                StdErrorKind::TimedOut,
                "deadline observer did not end the stalled child",
            )
            .into());
        }
        thread::sleep(Duration::from_millis(10));
    }
}
