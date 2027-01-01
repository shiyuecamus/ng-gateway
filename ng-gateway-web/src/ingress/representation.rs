//! Complete already-materialized API JSON before sending its HTTP status.
//!
//! A streaming Brotli encoder cannot know the final window size. At the first
//! full block it may need its entire 22-bit window after the 200 was sent.
//! The existing bounded one-shot codec can reserve a window for these exact
//! bytes. File responses and live streams keep their original streaming path.

use super::JsonFailure;
use actix_web::{
    body::{BodySize, EitherBody, MessageBody},
    dev::{ServiceRequest, ServiceResponse},
    http::{
        header::{self, AcceptEncoding, ContentEncoding, Encoding, HeaderValue},
        StatusCode,
    },
    middleware::Next,
    Error, HttpMessage,
};
use bytes::Bytes;
use ng_gateway_compression::{Compression, CompressionFailure, Encoded, EncodingError};
use ng_gateway_runtime::admission::{blocking::BlockingWork, output::Output};
use std::io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult};

// Match Actix Web 4.18.2 Compress's enabled codecs and preference order.
// Its outer middleware still rejects unacceptable requests before dispatch.
const ACCEPTED: &[Encoding] = &[
    Encoding::identity(),
    Encoding::brotli(),
    Encoding::gzip(),
    Encoding::deflate(),
    Encoding::zstd(),
];

fn coding<B: MessageBody>(reply: &ServiceResponse<B>) -> Option<Compression> {
    let response = reply.response();
    let headers = response.headers();
    if !matches!(response.body().size(),BodySize::Sized(n) if n>=1024)
        || !response.status().is_success()
        || matches!(
            response.status(),
            StatusCode::NO_CONTENT | StatusCode::PARTIAL_CONTENT
        )
        || headers.contains_key(header::CONTENT_ENCODING)
        || !headers
            .get(header::CONTENT_TYPE)?
            .to_str()
            .ok()?
            .split(';')
            .next()?
            .trim()
            .eq_ignore_ascii_case("application/json")
    {
        return None;
    }
    let accept = reply.request().get_header::<AcceptEncoding>()?;
    match accept.negotiate(ACCEPTED.iter())? {
        Encoding::Known(ContentEncoding::Brotli) => Some(Compression::Brotli),
        Encoding::Known(ContentEncoding::Zstd) => Some(Compression::Zstd),
        Encoding::Known(ContentEncoding::Gzip) => Some(Compression::Gzip),
        Encoding::Known(ContentEncoding::Deflate) => Some(Compression::Deflate),
        _ => None,
    }
}

/// The host owns the real join. Abandoning the HTTP future revokes the
/// encoder's checkpoint but cannot retire a workspace still being used.
struct EncodingGuard<'a> {
    owner: &'a Output,
    completed: bool,
}

impl Drop for EncodingGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.owner.cancel_output();
        }
    }
}

async fn encode(owner: &Output, codec: Compression, source: Bytes) -> StdResult<Encoded> {
    owner.check_output()?;
    let issuer = owner.clone();
    let (job, result) = BlockingWork::new(owner.allocation_budget(), move || {
        move || {
            codec
                .encode(&source, issuer.allocation_budget(), |_| {
                    issuer.check_output()
                })
                .map_err(|cause| match cause {
                    CompressionFailure::Checkpoint(error) => error,
                    CompressionFailure::Encoding(
                        EncodingError::Quota(_) | EncodingError::Allocation(_),
                    ) => IoError::from(StdErrorKind::OutOfMemory),
                    CompressionFailure::Encoding(error) => {
                        tracing::error!(%error,"Failed to encode admitted management JSON");
                        IoError::from(StdErrorKind::InvalidData)
                    }
                })
        }
    })?;
    let registration = owner.spawn_blocking(job)?;
    let mut guard = EncodingGuard {
        owner,
        completed: false,
    };
    let produced = match registration.await {
        Ok(()) => result.await,
        Err(error) => Err(error),
    };
    guard.completed = true;
    owner.check_output()?;
    produced
}

/// Actix still owns coding negotiation and streaming. A complete coded body
/// carries its allocation through the final wire alias and is never recoded.
pub(crate) async fn prepare<B: MessageBody>(
    request: ServiceRequest,
    next: Next<B>,
) -> Result<ServiceResponse<EitherBody<B, Bytes>>, Error> {
    let reply = next.call(request).await?;
    let Some(codec) = coding(&reply) else {
        return Ok(reply.map_into_left_body());
    };
    let (request, response) = reply.into_parts();
    let (mut head, body) = response.into_parts();
    let original = match body.try_into_bytes() {
        Ok(bytes) => bytes,
        Err(body) => {
            return Ok(ServiceResponse::new(request, head.set_body(body)).map_into_left_body())
        }
    };
    let owner = head
        .head()
        .output_owner
        .as_ref()
        .ok_or(JsonFailure::RequestAdmission)?;
    let encoded = encode(owner, codec, original).await.map_err(|error| {
        if error.kind() == StdErrorKind::InvalidData {
            JsonFailure::Internal
        } else {
            JsonFailure::from(error)
        }
    })?;
    head.headers_mut().insert(
        header::CONTENT_ENCODING,
        HeaderValue::from_static(codec.as_str()),
    );
    head.headers_mut()
        .append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    head.headers_mut().remove(header::CONTENT_LENGTH);
    Ok(
        ServiceResponse::new(request, head.set_body(Bytes::from_owner(encoded)))
            .map_into_right_body(),
    )
}
