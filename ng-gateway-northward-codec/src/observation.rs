//! Image-local measurement output for the isolated northward workload.

use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
};

/// An optional trace file and the first failure of this image's recorder.
pub struct TraceFile {
    variable: &'static str,
    file: OnceLock<StdResult<Option<File>>>,
    failure: AtomicBool,
}

impl TraceFile {
    /// Bind one measurement sink without opening a file or allocating.
    pub const fn new(variable: &'static str) -> Self {
        Self {
            variable,
            file: OnceLock::new(),
            failure: AtomicBool::new(false),
        }
    }

    /// Access the recording sink only when the harness selected it.
    pub fn destination(&self) -> Option<&File> {
        if self.failure.load(Ordering::Relaxed) {
            return None;
        }
        match self.file.get_or_init(|| {
            env::var_os(self.variable)
                .map(|path| OpenOptions::new().append(true).open(path))
                .transpose()
        }) {
            Ok(file) => file.as_ref(),
            Err(cause) => {
                self.failed(IoError::from(cause.kind()));
                None
            }
        }
    }

    /// Invalidate measurement evidence while preserving the original encode or send result.
    pub fn failed(&self, error: IoError) {
        if !self.failure.swap(true, Ordering::Relaxed) {
            if let Some(path) = env::var_os("NG_GATEWAY_IMAGE_OBSERVATION_VALID") {
                if let Err(cause) = fs::remove_file(path) {
                    if cause.kind() != StdErrorKind::NotFound {
                        tracing::error!(%cause, "Cannot invalidate northward observation witness");
                    }
                }
            }
            tracing::error!(sink = self.variable, %error, "Northward image observation failed");
        }
    }
}
