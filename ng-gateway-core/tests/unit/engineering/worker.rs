//! Run the actual XSD engine in a fresh libtest process without a production override.
use super::validator::{self, read_output, OutputKind, PipeResult};
#[cfg(target_os = "macos")]
use super::worker_image::{self, Image};
#[cfg(target_os = "macos")]
use crate::capability::cold_allocation_tests::ALLOCATOR;
use ng_gateway_domain::{error::engineering::EngineeringError, settings::EngineeringSettings};
#[cfg(not(target_os = "macos"))]
use ng_gateway_native::engineering_heap::WorkerAllocator;
use ng_gateway_sdk::sdk::SDK_BUILD_ID;
use ng_gateway_xsd::wire::{MODE, UNAVAILABLE};
#[cfg(not(target_os = "macos"))]
use std::alloc::System;
use std::{
    env,
    ffi::OsString,
    iter,
    path::PathBuf,
    process,
    sync::{atomic::AtomicUsize, Arc},
};
use tokio::{
    io::AsyncReadExt,
    process::{ChildStderr, ChildStdout, Command},
    task::JoinSet,
    task_local,
};

#[cfg(not(target_os = "macos"))]
#[global_allocator]
static ALLOCATOR: WorkerAllocator<System> = WorkerAllocator::new(System);

task_local! {
    /// Fault peers are restricted to the constructing test's own task.
    pub(super) static FAULT_WORKER: PathBuf;
}

task_local! {
    #[cfg(target_os = "macos")]
    /// Only a copy of this test executable may be replaced or removed.
    pub(super) static PRIVATE_HARNESS: PathBuf;
}

#[cfg(target_os = "macos")]
fn image() -> Result<(Arc<Image>, bool), EngineeringError> {
    let private = FAULT_WORKER
        .try_with(|path| (path.clone(), false))
        .or_else(|_| PRIVATE_HARNESS.try_with(|path| (path.clone(), true)));
    if let Ok((path, libtest)) = private {
        let image = Image::open(path)
            .map_err(|error| EngineeringError::io("open test worker image", error))?;
        return Ok((Arc::new(image), libtest));
    }
    worker_image::bind();
    Ok((worker_image::bound()?, true))
}

/// Adapt an isolated libtest process or a deliberately malformed external peer.
/// Only this test crate recognizes libtest flags and its one-test banner.
pub(super) struct Worker {
    #[cfg(target_os = "macos")]
    pub(super) image: Arc<Image>,
    #[cfg(not(target_os = "macos"))]
    executable: PathBuf,
    libtest: bool,
}

impl Worker {
    pub(super) fn bind() -> Result<Self, EngineeringError> {
        #[cfg(target_os = "macos")]
        let (image, libtest) = image()?;
        #[cfg(not(target_os = "macos"))]
        let (executable, libtest) = match FAULT_WORKER.try_with(Clone::clone) {
            Ok(path) if path.is_absolute() => (path, false),
            Ok(_) => {
                return Err(EngineeringError::ValidatorUnavailable(
                    "expected an absolute test image".into(),
                ))
            }
            Err(_) => (validator::host_executable()?, true),
        };
        Ok(Self {
            #[cfg(target_os = "macos")]
            image,
            #[cfg(not(target_os = "macos"))]
            executable,
            libtest,
        })
    }

    pub(super) fn command(
        &self,
        _settings: &EngineeringSettings,
        arguments: [String; 6],
    ) -> Command {
        #[cfg(target_os = "linux")]
        let process = {
            let mut launcher = validator::resource_limits(_settings);
            // The test runner starts a thread. Fault peers are real one-shot workers.
            if !self.libtest {
                launcher.arg("--nproc=1:1");
            }
            launcher.arg("--").arg(&self.executable);
            launcher
        };
        #[cfg(target_os = "macos")]
        let process = Command::new(&self.image.path);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let process = Command::new(&self.executable);
        let mut command = validator::isolated(process);
        if self.libtest {
            configure(&mut command, &arguments);
        } else {
            command.arg(MODE).args(arguments);
        }
        command
    }

    pub(super) fn collect(
        &self,
        pipes: &mut JoinSet<Result<PipeResult, EngineeringError>>,
        stdout: ChildStdout,
        stderr: ChildStderr,
        maximum: usize,
    ) {
        let total = Arc::new(AtomicUsize::new(0));
        let shared = Arc::clone(&total);
        let libtest = self.libtest;
        pipes.spawn(async move {
            let response = strip_banner(stdout, libtest).await?;
            read_output(response, shared, maximum, OutputKind::Stdout).await
        });
        pipes.spawn(read_output(stderr, total, maximum, OutputKind::Stderr));
    }
}

const ARGUMENTS: &str = "NG_TEST_XSD_LIBTEST_ARGUMENTS";

/// This private test entry point cannot be selected in a deployed gateway.
fn configure(command: &mut Command, arguments: &[String]) {
    command
        .args([
            "--exact",
            "engineering::worker_fixture::run_in_libtest",
            "--nocapture",
            "--quiet",
            "--test-threads=1",
        ])
        .env(ARGUMENTS, arguments.join("\n"));
}

/// Account only the worker's bytes. Anything other than the pinned runner's
/// one-test header, including a zero-test match, is a harness failure.
async fn strip_banner(
    mut stdout: ChildStdout,
    libtest: bool,
) -> Result<ChildStdout, EngineeringError> {
    if libtest {
        const BANNER: &[u8] = b"\nrunning 1 test\n";
        let mut prefix = [0; BANNER.len()];
        stdout
            .read_exact(&mut prefix)
            .await
            .map_err(|error| EngineeringError::io("read XSD libtest header", error))?;
        if prefix != BANNER {
            return Err(EngineeringError::ValidatorUnavailable(
                "unexpected XSD libtest header".into(),
            ));
        }
    }
    Ok(stdout)
}

#[test]
fn run_in_libtest() {
    let Ok(arguments) = env::var(ARGUMENTS) else {
        // The ordinary test suite exercises an incomplete frame before heap activation.
        let mut armed = false;
        let exit = ng_gateway_xsd::run(iter::empty(), SDK_BUILD_ID, |_| armed = true);
        assert_eq!(exit, UNAVAILABLE);
        assert!(!armed);
        return;
    };
    let args = arguments.split('\n').map(OsString::from);
    let code = ng_gateway_xsd::run(args, SDK_BUILD_ID, |limit| ALLOCATOR.activate(limit));
    // Do not let the runner append its test summary to the worker verdict.
    process::exit(code)
}
