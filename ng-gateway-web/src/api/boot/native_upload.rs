//! Native artifact upload shares the original HTTP arrival and actual file owner.

use crate::{
    ingress::{input_error, RequestArrival},
    response::{error::WebError, WebResult},
    ManagementServices,
};
use actix_multipart::Multipart;
use futures_util::Stream;
use ng_gateway_domain::{domain::native_artifact::PluginKind, error::NGError};
use ng_gateway_models::artifact_platform::BinaryOsType;
use ng_gateway_runtime::admission::output::Output;
use std::{
    future::poll_fn,
    io::Write,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::Poll,
};
use tempfile::{Builder, NamedTempFile};
use tokio::sync::OwnedSemaphorePermit;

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
    use ng_gateway_runtime::{
        admission::ByteBudget,
        cancellation::Authority,
        execution::{RuntimeContext, RuntimeOwner},
    };
    use std::time::Instant;

    #[test]
    fn original_stop_wakes_a_parked_upload_read() -> Result<(), Box<dyn std::error::Error>> {
        let budget = ByteBudget::try_new(512 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            budget.clone(),
        )?
        .into();
        let process = Authority::new(budget)?;
        let owner = Owner::new(execution, process.into(), 1, 1)?;
        let origin = Owner::arrive(&owner, Instant::now())?;
        let output = Origin::output(&origin, Direction::Output)?;
        runtime.block_on(async {
            let mut input = futures_util::stream::pending::<()>();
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
