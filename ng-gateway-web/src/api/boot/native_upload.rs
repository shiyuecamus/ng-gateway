//! Native artifact upload shares the original HTTP arrival and actual file owner.

use crate::{
    ingress::{input_error, RequestArrival},
    response::{error::WebError, WebResult},
    ManagementServices,
};
use actix_multipart::Multipart;
use futures_util::Stream;
use ng_gateway_domain::{
    domain::native_artifact::PluginKind,
    error::{
        storage::{StorageError, WriterError},
        NGError, StorageResult,
    },
    ports::artifact_publication::{ArtifactPublication, PendingPublication, PublicationOutcome},
};
use ng_gateway_models::artifact_platform::BinaryOsType;
use ng_gateway_runtime::admission::output::Output;
use std::{
    future::{poll_fn, Future},
    io::Write,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::Poll,
};
use tempfile::{Builder, NamedTempFile};
use tokio::{fs::File, sync::OwnedSemaphorePermit};

/// Publish an already synced upload, then durably mark the boundary before catalog submission.
pub(super) async fn publish(
    upload: NamedTempFile,
    path: &Path,
    digest: &str,
    store: &(impl ArtifactPublication + ?Sized),
) -> WebResult<Box<dyn PendingPublication>> {
    let mut marker = store
        .prepare_publication(upload.path(), path, digest)
        .await?;
    let result = async {
        let parent = path
            .parent()
            .ok_or_else(|| WebError::InternalError("native artifact has no parent".into()))?;
        let directory = File::open(parent).await?;
        upload
            .persist_noclobber(path)
            .map_err(|failure| WebError::from(failure.error))?;
        directory.sync_all().await?;
        marker.submitting().await?;
        Ok::<_, WebError>(())
    }
    .await;
    match result {
        Ok(()) => Ok(marker),
        Err(error) => Err(failure(marker, PublicationOutcome::RolledBack, error).await),
    }
}

async fn failure(
    marker: Box<dyn PendingPublication>,
    outcome: PublicationOutcome,
    cause: WebError,
) -> WebError {
    match marker.resolve(outcome).await {
        Ok(()) => cause,
        Err(recovery) => WebError::InternalError(format!("Native registration failed ({cause}) and its installation marker could not be finalized ({recovery})")),
    }
}

/// Only this operation's stable UUID path and digest can recover an unconfirmed writer result.
pub(super) async fn registration_failure<F>(
    marker: Box<dyn PendingPublication>,
    cause: NGError,
    resolve: impl FnOnce() -> F,
) -> WebResult<i32>
where
    F: Future<Output = StorageResult<Option<i32>>>,
{
    let outcome = match &cause {
        NGError::StorageError(StorageError::Writer(
            WriterError::CommitUnknown { operation_id, .. }
            | WriterError::RollbackUnconfirmed { operation_id, .. },
        )) => {
            match resolve().await {
                Ok(Some(id)) => {
                    marker.resolve(PublicationOutcome::Registered).await?;
                    return Ok(id);
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::error!(%error, %cause, "Native registration could not be confirmed after writer failure")
                }
            }
            PublicationOutcome::Unconfirmed {
                writer_operation: *operation_id,
            }
        }
        _ => PublicationOutcome::RolledBack,
    };
    Err(failure(marker, outcome, cause.into()).await)
}

/// Check revocation even when the multipart parser has no more socket data to poll.
async fn next<S: Stream + Unpin>(stream: &mut S, request: &Output) -> WebResult<Option<S::Item>> {
    poll_fn(|context| {
        if let Err(error) = request.poll_output(context) {
            return Poll::Ready(Err(input_error(error)));
        }
        Pin::new(&mut *stream).poll_next(context).map(Ok)
    })
    .await
}

/// Return only a complete, synced upload. Its permit follows every submitted native operation.
pub(super) async fn receive(
    multipart: &mut Multipart,
    arrival: &RequestArrival,
    state: &ManagementServices,
    kind: PluginKind,
    directory: Option<PathBuf>,
) -> WebResult<(NamedTempFile, OwnedSemaphorePermit)> {
    let permit = Arc::clone(&state.native_uploads)
        .try_acquire_owned()
        .map_err(|_| WebError::ServiceUnavailable)?;
    let request = Output::current().map_err(input_error)?;
    let (directory, permit) = match directory {
        Some(directory) => {
            let (checked, permit) = arrival
                .blocking(
                    arrival.fixed(())?,
                    (directory, permit),
                    |(directory, permit)| {
                        let checked = if directory.is_dir() {
                            Ok(directory)
                        } else {
                            Err(WebError::InternalError(format!(
                                "Directory {} does not exist",
                                directory.display()
                            )))
                        };
                        Ok((checked, permit))
                    },
                )
                .await?;
            (Some(checked?), permit)
        }
        None => (None, permit),
    };
    let missing = || WebError::BadRequest("No file uploaded".into());
    let mut field = next(multipart, &request).await?.ok_or_else(missing)??;
    let extension = field
        .content_disposition()
        .and_then(|disposition| disposition.get_filename())
        .and_then(|name| Path::new(name).extension())
        .and_then(|extension| extension.to_str())
        .ok_or_else(missing)?;
    let os = BinaryOsType::current();
    let expected = os.expected_driver_ext();
    if !expected.is_empty() && extension != expected {
        let role = match kind {
            PluginKind::Southward => "driver",
            PluginKind::Northward => "plugin",
        };
        return Err(WebError::BadRequest(format!(
            "Invalid {role} file extension: .{extension} (expected .{expected} for {os:?})"
        )));
    }
    let prefix = match (kind, directory.is_some()) {
        (PluginKind::Southward, true) => "ng-driver-",
        (PluginKind::Southward, false) => "ng-driver-probe-",
        (PluginKind::Northward, true) => "ng-plugin-",
        (PluginKind::Northward, false) => "ng-plugin-probe-",
    };
    let suffix = format!(".{extension}");
    let (file, permit) = arrival
        .blocking(
            arrival.fixed(())?,
            (directory, suffix, permit),
            move |(directory, suffix, permit)| {
                let mut builder = Builder::new();
                builder.prefix(prefix).suffix(&suffix);
                let file = match directory {
                    Some(directory) => builder.tempfile_in(directory),
                    None => builder.tempfile(),
                };
                Ok((file, permit))
            },
        )
        .await?;
    let mut upload = (
        file.map_err(|error| {
            WebError::InternalError(format!("Failed to create temp file: {error}"))
        })?,
        permit,
    );
    let mut received = 0_u64;
    while let Some(chunk) = next(&mut field, &request).await? {
        let chunk = chunk?;
        received = received
            .checked_add(chunk.len() as u64)
            .filter(|size| *size <= state.native_max_image_bytes)
            .ok_or_else(|| {
                WebError::from(NGError::ResourceExhausted(
                    "Native artifact upload byte budget exceeded".into(),
                ))
            })?;
        // The handler can disappear while the native write still owns the file and permit.
        let (written, result) = arrival
            .blocking(
                arrival.fixed(())?,
                (upload, chunk),
                |(mut upload, chunk)| {
                    let result = upload.0.as_file_mut().write_all(&chunk);
                    Ok((upload, result))
                },
            )
            .await?;
        result?;
        upload = written;
    }
    let (synced, result) = arrival
        .blocking(arrival.fixed(())?, upload, |upload| {
            let result = upload.0.as_file().sync_all();
            Ok((upload, result))
        })
        .await?;
    result?;
    Ok(synced)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingress::owner::{Direction, Origin, Owner};
    use ::futures_util::stream;
    use ::uuid::Uuid;
    use ng_gateway_domain::error::NGResult;
    use ng_gateway_runtime::{
        admission::ByteBudget,
        cancellation::Authority,
        execution::{RuntimeContext, RuntimeOwner},
    };
    use std::{
        error::Error as StdError,
        io::Error as IoError,
        sync::{Arc as SyncArc, Mutex},
        time::Instant,
    };
    use tokio::runtime::{Builder, Runtime};

    struct Marker(SyncArc<Mutex<Vec<PublicationOutcome>>>);

    #[async_trait::async_trait]
    impl PendingPublication for Marker {
        async fn submitting(&mut self) -> NGResult<()> {
            Ok(())
        }
        async fn resolve(self: Box<Self>, outcome: PublicationOutcome) -> NGResult<()> {
            self.0
                .lock()
                .map_err(|_| NGError::ServiceUnavailable)?
                .push(outcome);
            Ok(())
        }
    }

    #[tokio::test]
    async fn publication_and_registration_failure_preserve_exact_file_ownership(
    ) -> Result<(), Box<dyn StdError>> {
        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let marker = || Box::new(Marker(Arc::clone(&outcomes))) as Box<dyn PendingPublication>;
        let operation = Uuid::new_v4();
        let unknown = || {
            NGError::from(WriterError::CommitUnknown {
                operation_id: operation,
                cause: Arc::new(IoError::other("discarded writer response")),
            })
        };
        assert_eq!(
            registration_failure(marker(), unknown(), || async { Ok(Some(17)) }).await?,
            17
        );
        assert!(
            registration_failure(marker(), unknown(), || async { Ok(None) })
                .await
                .is_err()
        );
        assert!(matches!(
            registration_failure(marker(), WriterError::Capacity.into(), || async {
                panic!("a rejected registration must not be recovered as committed")
            })
            .await,
            Err(WebError::TooManyRequests)
        ));
        let outcomes = outcomes
            .lock()
            .map_err(|_| IoError::other("test marker poisoned"))?;
        assert!(
            matches!(outcomes.as_slice(), [PublicationOutcome::Registered, PublicationOutcome::Unconfirmed { writer_operation }, PublicationOutcome::RolledBack] if *writer_operation == operation)
        );
        Ok(())
    }

    #[test]
    fn original_stop_wakes_a_parked_upload_read() -> Result<(), Box<dyn StdError>> {
        let budget = ByteBudget::try_new(512 * 1024)?;
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), budget.clone())?.into();
        let process = Authority::new(budget)?;
        let owner = Owner::new(execution, process.into(), 1, 1)?;
        let origin = Owner::arrive(&owner, Instant::now())?;
        let output = Origin::output(&origin, Direction::Output)?;
        runtime.block_on(async {
            let mut input = stream::pending::<()>();
            let waiting = next(&mut input, &output);
            tokio::pin!(waiting);
            assert!(futures_util::poll!(waiting.as_mut()).is_pending());
            owner.begin_stop();
            assert!(matches!(waiting.await, Err(WebError::ServiceUnavailable)));
        });
        drop(output);
        drop(origin);
        runtime.block_on(owner.stop())?;
        Ok(())
    }
}
