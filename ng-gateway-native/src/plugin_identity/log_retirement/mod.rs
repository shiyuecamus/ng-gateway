//! Host ownership of the one native log retirement job and its nonrenewable deadline.

use super::resident::NativeImageRegistry;
use ng_gateway_domain::domain::native_artifact::{NativeImageError, PluginKind};
use ng_gateway_runtime::admission::{
    blocking::{BlockingCompletion, BlockingJob, BlockingWork},
    future::AdmittedFuture,
    ByteLease,
};
use ng_gateway_sdk::ffi::abi::{NG_STATUS_OK, NG_STATUS_SHUTDOWN_INCOMPLETE};
use std::{io::ErrorKind as StdErrorKind, sync::Arc, thread, time::Duration};
use tokio::{
    runtime::{Handle, PreparedBlockingTask},
    sync::{Mutex, OwnedSemaphorePermit},
    task::JoinHandle,
    time::{self, timeout_at, Instant},
};

pub(super) struct Callback {
    pub kind: PluginKind,
    pub id: i32,
    pub poll: unsafe extern "C" fn() -> u32,
}

pub(super) struct CallbackBatch {
    pub callbacks: Vec<Callback>,
    pub backing: ByteLease,
    pub slot: Option<OwnedSemaphorePermit>,
}

enum State {
    Idle,
    Running {
        deadline: Instant,
        unconfirmed: bool,
        task: JoinHandle<Result<(), NativeImageError>>,
    },
    Done(Result<(), NativeImageError>),
}

pub(super) struct LogRetirement(Mutex<State>);

impl LogRetirement {
    pub(super) fn new() -> Self {
        Self(Mutex::new(State::Idle))
    }

    pub(super) async fn wait(
        &self,
        images: &Arc<NativeImageRegistry>,
        requested: Instant,
    ) -> Result<(), NativeImageError> {
        let mut state = self.0.lock().await;
        if matches!(*state, State::Idle) {
            images.close_native_admission()?;
            let owner = Arc::clone(images);
            let job = AdmittedFuture::new(images.allocation_budget(), || async move {
                run(owner, requested).await
            })
            .ok_or(NativeImageError::Resource(StdErrorKind::OutOfMemory))?;
            *state = State::Running {
                deadline: requested,
                unconfirmed: false,
                task: Handle::current().spawn(job),
            };
        }
        match &mut *state {
            State::Done(result) => result.clone(),
            State::Running {
                deadline,
                unconfirmed,
                task,
            } => {
                let expired = || {
                    NativeImageError::Owner(
                        "native log producer completion is unconfirmed at the original deadline"
                            .into(),
                    )
                };
                if *unconfirmed && !task.is_finished() {
                    return Err(expired());
                }
                let joined = match timeout_at(*deadline, task).await {
                    Ok(result) => result,
                    Err(_) => {
                        *unconfirmed = true;
                        return Err(expired());
                    }
                };
                let result = if *unconfirmed {
                    Err(expired())
                } else {
                    joined
                        .map_err(|error| {
                            NativeImageError::Owner(format!(
                                "native log retirement task failed: {error}"
                            ))
                        })
                        .and_then(|result| result)
                };
                *state = State::Done(result.clone());
                result
            }
            State::Idle => Err(NativeImageError::Owner(
                "native log retirement was not admitted".into(),
            )),
        }
    }
}

async fn run(images: Arc<NativeImageRegistry>, deadline: Instant) -> Result<(), NativeImageError> {
    let batch = loop {
        if Instant::now() >= deadline {
            return Err(NativeImageError::Owner(
                "native jobs did not retire before draining image logs".into(),
            ));
        }
        if let Some(snapshot) = images.log_snapshot()? {
            break snapshot;
        }
        time::sleep_until(deadline.min(Instant::now() + Duration::from_millis(5))).await;
    };
    if batch.callbacks.is_empty() {
        return Ok(());
    }
    let runtime = Handle::current();
    let (work, response) = BlockingWork::new(images.allocation_budget(), move || {
        move || Ok(poll_callbacks(batch, deadline))
    })
    .map_err(|error| NativeImageError::Resource(error.kind()))?;
    let (job, completion): (BlockingJob, BlockingCompletion) = work.into();
    PreparedBlockingTask::new(&runtime, move || job.run_to_completion())
        .try_spawn()
        .map_err(|(error, _)| NativeImageError::Resource(error.kind()))?
        .await
        .map_err(|error| {
            NativeImageError::Owner(format!("native log worker did not join: {error}"))
        })?;
    completion.finish();
    response
        .await
        .map_err(|error| NativeImageError::Resource(error.kind()))?
}

fn poll_callbacks(batch: CallbackBatch, deadline: Instant) -> Result<(), NativeImageError> {
    let CallbackBatch {
        mut callbacks,
        backing: _backing,
        slot: _actual_slot,
    } = batch;
    let mut first_error = None;
    while !callbacks.is_empty() {
        if Instant::now() >= deadline {
            return Err(NativeImageError::Owner(format!(
                "{} native log producers did not confirm retirement",
                callbacks.len()
            )));
        }
        callbacks.retain(|callback| {
            if Instant::now() >= deadline {
                return true;
            }
            // SAFETY: The callback address belongs to its process-resident, prevalidated image.
            match unsafe { (callback.poll)() } {
                NG_STATUS_OK => false,
                NG_STATUS_SHUTDOWN_INCOMPLETE => true,
                code => {
                    first_error.get_or_insert_with(|| {
                        NativeImageError::Owner(format!(
                            "{:?} image {} log producer failed with status {code}",
                            callback.kind, callback.id
                        ))
                    });
                    false
                }
            }
        });
        if !callbacks.is_empty() {
            thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(5)),
            );
        }
    }
    if Instant::now() >= deadline {
        return Err(NativeImageError::Owner(
            "native log callback returned after the original deadline".into(),
        ));
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(test)]
#[path = "../../../tests/unit/log_retirement.rs"]
mod tests;
