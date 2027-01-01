//! HTTP resource semantics over one immutable, admitted snapshot.

use super::{
    error::UiError,
    response_quota::ResponseDimension,
    snapshot::{self, Asset, HeaderBuffer, Representation},
    UiService,
};
use actix_web::{
    body::{BodySize, MessageBody},
    http::{
        header::{self, Header, HeaderValue},
        Method, StatusCode,
    },
    HttpRequest, HttpResponse, HttpResponseBuilder,
};
use bytes::Bytes;
use futures_util::stream;
use header::{
    ContentEncoding, Encoding, HeaderName, IfMatch, IfModifiedSince, IfNoneMatch, IfRange,
    IfUnmodifiedSince, Preference, Quality, QualityItem, Range,
};
use ng_gateway_domain::ports::branding::BrandingAssetKind;
use ng_gateway_runtime::admission::ByteLease;
use ng_gateway_ui_manifest::UiManifestLimits;
use std::{
    convert::Infallible,
    mem,
    pin::Pin,
    str,
    task::{Context, Poll},
    time::{Duration, Instant},
};

struct MultipartBody {
    chunks: Vec<Bytes>,
    cursor: usize,
    length: u64,
    _lease: ByteLease,
}
impl MessageBody for MultipartBody {
    type Error = Infallible;
    fn size(&self) -> BodySize {
        BodySize::Sized(self.length)
    }
    fn poll_next(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, Self::Error>>> {
        let this = self.get_mut();
        if this.cursor == this.chunks.len() {
            return Poll::Ready(None);
        }
        let chunk = mem::take(&mut this.chunks[this.cursor]);
        this.cursor += 1;
        Poll::Ready(Some(Ok(chunk)))
    }
}

// The installed UI and its workers share the gateway origin. Vue and the chart
// widgets set inline styles, and local fonts and image previews use data/blob.
// Do not relax script or connection sources for missing UI assets.
const CONSOLE_POLICY: &str = concat!(
    "default-src 'none'; base-uri 'self'; object-src 'none'; form-action 'self'; ",
    "script-src 'self'; style-src 'self' 'unsafe-inline'; ",
    "img-src 'self' data: blob:; font-src 'self' data:; ",
    "connect-src 'self'; worker-src 'self'; manifest-src 'self'; frame-src 'none'",
);

fn base(asset: &Asset, representation: &Representation, status: StatusCode) -> HttpResponseBuilder {
    let mut response = HttpResponse::build(status);
    response.insert_header((
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONSOLE_POLICY),
    ));
    response.insert_header((
        header::X_DNS_PREFETCH_CONTROL,
        HeaderValue::from_static("off"),
    ));
    response.insert_header((
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    ));
    response.insert_header((header::ETAG, representation.etag.clone()));
    response.insert_header((header::CACHE_CONTROL, HeaderValue::from_static("no-cache")));
    response.insert_header((
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    ));
    response.insert_header((
        header::ACCEPT_RANGES,
        HeaderValue::from_static(if representation.encoding == ContentEncoding::Identity {
            "bytes"
        } else {
            "none"
        }),
    ));
    if status != StatusCode::PRECONDITION_FAILED && status != StatusCode::RANGE_NOT_SATISFIABLE {
        response.insert_header((
            header::CONTENT_ENCODING,
            HeaderValue::from_static(representation.encoding.as_str()),
        ));
    }
    response.insert_header((
        header::VARY,
        HeaderValue::from_static("Accept-Encoding, Range"),
    ));
    if let Some(value) = &asset.modified_header {
        response.insert_header((header::LAST_MODIFIED, value.clone()));
    }
    response
}

fn conditional(
    req: &HttpRequest,
    asset: &Asset,
    representation: &Representation,
) -> Result<Option<StatusCode>, StatusCode> {
    if req.headers().contains_key(header::IF_MATCH) {
        let value = IfMatch::parse(req).map_err(|_| StatusCode::BAD_REQUEST)?;
        if let IfMatch::Items(items) = value {
            if !items.iter().any(|tag| tag.strong_eq(&representation.tag)) {
                return Ok(Some(StatusCode::PRECONDITION_FAILED));
            }
        }
    } else if let (Some(modified), Ok(header::IfUnmodifiedSince(since))) =
        (asset.modified, IfUnmodifiedSince::parse(req))
    {
        if modified > since {
            return Ok(Some(StatusCode::PRECONDITION_FAILED));
        }
    }
    if req.headers().contains_key(header::IF_NONE_MATCH) {
        let value = IfNoneMatch::parse(req).map_err(|_| StatusCode::BAD_REQUEST)?;
        let matches = match value {
            IfNoneMatch::Any => true,
            IfNoneMatch::Items(items) => items.iter().any(|tag| tag.weak_eq(&representation.tag)),
        };
        if matches {
            return Ok(Some(StatusCode::NOT_MODIFIED));
        }
    } else if let (Some(modified), Ok(header::IfModifiedSince(since))) =
        (asset.modified, IfModifiedSince::parse(req))
    {
        if modified <= since {
            return Ok(Some(StatusCode::NOT_MODIFIED));
        }
    }
    Ok(None)
}

fn if_range(req: &HttpRequest, representation: &Representation) -> bool {
    if !req.headers().contains_key(header::IF_RANGE) {
        return true;
    }
    match IfRange::parse(req) {
        Ok(IfRange::EntityTag(tag)) => tag.strong_eq(&representation.tag),
        // A date is not a strong validator unless its uniqueness is proven.
        Ok(IfRange::Date(_)) => false,
        Err(_) => false,
    }
}

fn field_value(service: &UiService, bytes: &[u8]) -> Result<HeaderValue, UiError> {
    HeaderValue::from_maybe_shared(snapshot::copy_bytes(
        bytes,
        &service.control.budget,
        "response header",
    )?)
    .map_err(UiError::from)
}

fn unsatisfied(
    service: &UiService,
    asset: &Asset,
    representation: &Representation,
) -> HttpResponse {
    let text = format!("bytes */{}", representation.body.len());
    match field_value(service, text.as_bytes()) {
        Ok(value) => base(asset, representation, StatusCode::RANGE_NOT_SATISFIABLE)
            .insert_header((header::CONTENT_RANGE, value))
            .finish(),
        Err(_) => HttpResponse::ServiceUnavailable().finish(),
    }
}

fn multipart(
    service: &UiService,
    asset: &Asset,
    representation: &Representation,
    ranges: &[(usize, usize)],
) -> Result<HttpResponse, UiError> {
    let count = ranges
        .len()
        .checked_mul(2)
        .and_then(|n| n.checked_add(1))
        .ok_or(UiError::Overflow("multipart fragments"))?;
    let vector = count
        .checked_mul(mem::size_of::<Bytes>())
        .and_then(|n| n.checked_add(mem::size_of::<MultipartBody>()))
        .ok_or(UiError::Overflow("multipart body"))?;
    let lease = service
        .control
        .budget
        .reserve(vector)
        .ok_or(UiError::Capacity("multipart body"))?;
    let mut chunks = Vec::new();
    chunks.try_reserve_exact(count)?;
    let boundary = snapshot::boundary(&representation.tag, representation.boundary_suffix);
    let boundary = str::from_utf8(&boundary).map_err(|_| UiError::Invalid("multipart boundary"))?;
    let mut metadata = 0usize;
    let mut length = 0u64;
    for (index, (start, end)) in ranges.iter().copied().enumerate() {
        let prefix = if index == 0 { "" } else { "\r\n" };
        let text=format!("{prefix}--{boundary}\r\nContent-Type: {}\r\nContent-Range: bytes {start}-{end}/{}\r\n\r\n",asset.content_type,representation.body.len());
        metadata = metadata
            .checked_add(text.len())
            .ok_or(UiError::Overflow("multipart metadata"))?;
        if metadata > service.control.limits().max_response_metadata_bytes {
            service
                .control
                .quota
                .response
                .refuse(ResponseDimension::MultipartMetadata);
            return Err(UiError::Capacity("multipart metadata limit"));
        }
        let mut header = HeaderBuffer::new(text.len(), &service.control.budget)?;
        header.push(text.as_bytes())?;
        let header = header.finish();
        length = length
            .checked_add(header.len() as u64)
            .ok_or(UiError::Overflow("multipart length"))?;
        chunks.push(header);
        let end = end.checked_add(1).ok_or(UiError::Overflow("range end"))?;
        let body = representation.body.slice(start..end);
        length = length
            .checked_add(body.len() as u64)
            .ok_or(UiError::Overflow("multipart length"))?;
        chunks.push(body);
    }
    let ending = format!("\r\n--{boundary}--\r\n");
    metadata = metadata
        .checked_add(ending.len())
        .ok_or(UiError::Overflow("multipart metadata"))?;
    if metadata > service.control.limits().max_response_metadata_bytes {
        service
            .control
            .quota
            .response
            .refuse(ResponseDimension::MultipartMetadata);
        return Err(UiError::Capacity("multipart metadata limit"));
    }
    let ending = snapshot::copy_bytes(
        ending.as_bytes(),
        &service.control.budget,
        "multipart ending",
    )?;
    length = length
        .checked_add(ending.len() as u64)
        .ok_or(UiError::Overflow("multipart length"))?;
    chunks.push(ending);
    let content_type = format!("multipart/byteranges; boundary={boundary}");
    let content_type = field_value(service, content_type.as_bytes())?;
    let mut response = base(asset, representation, StatusCode::PARTIAL_CONTENT);
    response.insert_header((header::CONTENT_TYPE, content_type));
    response.insert_header((header::CONTENT_LENGTH, length));
    response
        .message_body(MultipartBody {
            chunks,
            cursor: 0,
            length,
            _lease: lease,
        })
        .map(|response| {
            service
                .control
                .quota
                .response
                .observe(ResponseDimension::MultipartMetadata, metadata as u64);
            response.map_into_boxed_body()
        })
        .map_err(|_| UiError::Invalid("multipart response construction"))
}

pub(super) fn serve(req: &HttpRequest, service: &UiService) -> HttpResponse {
    serve_path(req, service, req.path())
}

impl UiService {
    /// Serve an unconfigured brand through the same admission, cache and
    /// compression pipeline as every other file in this verified UI tree.
    pub(crate) fn default_branding(
        &self,
        req: &HttpRequest,
        kind: BrandingAssetKind,
    ) -> Option<HttpResponse> {
        let path = match kind {
            BrandingAssetKind::Logo => "/static/logo.png",
            BrandingAssetKind::Favicon => "/favicon.ico",
        };
        self.index
            .files
            .contains_key(&path.as_bytes()[1..])
            .then(|| serve_path(req, self, path))
    }
}

fn serve_path(req: &HttpRequest, service: &UiService, path: &str) -> HttpResponse {
    let policy = service.control.limits();
    let started = Instant::now();
    let Some(deadline) = started.checked_add(Duration::from_millis(policy.request_timeout_ms))
    else {
        return HttpResponse::ServiceUnavailable().finish();
    };
    serve_before(req, service, deadline, path)
}

/// Keep one original request deadline through every status and conditional result.
pub(super) fn serve_before(
    req: &HttpRequest,
    service: &UiService,
    deadline: Instant,
    path: &str,
) -> HttpResponse {
    let Some(prepared) = PreparedResponse::new(req, service, deadline, path) else {
        return HttpResponse::ServiceUnavailable().finish();
    };
    prepared.publish()
}

/// Keep a constructed body and its original service deadline together.
/// Only the final publication check can release the response to Actix.
pub(super) struct PreparedResponse<'a> {
    service: &'a UiService,
    deadline: Instant,
    response: HttpResponse,
}

impl<'a> PreparedResponse<'a> {
    pub(super) fn new(
        req: &HttpRequest,
        service: &'a UiService,
        deadline: Instant,
        path: &str,
    ) -> Option<Self> {
        if !can_publish(service, deadline) {
            return None;
        }
        let started = Instant::now();
        let response = prepared_response(req, service, deadline, path);
        service.control.quota.response.observe(
            ResponseDimension::Deadline,
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        service
            .control
            .quota
            .observe_retained(service.control.budget.used_bytes());
        Some(Self {
            service,
            deadline,
            response,
        })
    }

    pub(super) fn publish(self) -> HttpResponse {
        if can_publish(self.service, self.deadline) {
            self.response
        } else {
            HttpResponse::ServiceUnavailable().finish()
        }
    }
}

fn can_publish(service: &UiService, deadline: Instant) -> bool {
    if service.control.cancellation.is_cancelled() {
        return false;
    }
    if Instant::now() >= deadline {
        service
            .control
            .quota
            .response
            .refuse(ResponseDimension::Deadline);
        return false;
    }
    true
}

fn prepared_response(
    req: &HttpRequest,
    service: &UiService,
    deadline: Instant,
    path: &str,
) -> HttpResponse {
    let policy = service.control.limits();
    if req.path().len() > policy.max_request_path_bytes {
        service
            .control
            .quota
            .response
            .refuse(ResponseDimension::Path);
        return HttpResponse::UriTooLong().finish();
    }
    service
        .control
        .quota
        .response
        .observe(ResponseDimension::Path, req.path().len() as u64);
    let mut header_bytes = 0usize;
    for name in [
        header::IF_MATCH,
        header::IF_NONE_MATCH,
        header::IF_UNMODIFIED_SINCE,
        header::IF_MODIFIED_SINCE,
        header::IF_RANGE,
        header::RANGE,
        header::ACCEPT_ENCODING,
    ] {
        for value in req.headers().get_all(name) {
            let Some(total) = header_bytes.checked_add(value.len()) else {
                service
                    .control
                    .quota
                    .response
                    .refuse(ResponseDimension::ConditionalHeaders);
                return HttpResponse::RequestHeaderFieldsTooLarge().finish();
            };
            header_bytes = total;
        }
    }
    if header_bytes > policy.max_conditional_header_bytes {
        service
            .control
            .quota
            .response
            .refuse(ResponseDimension::ConditionalHeaders);
        return HttpResponse::RequestHeaderFieldsTooLarge().finish();
    }
    service
        .control
        .quota
        .response
        .observe(ResponseDimension::ConditionalHeaders, header_bytes as u64);
    let scratch = header_bytes
        .checked_mul(64)
        .and_then(|n| n.checked_add(8192))
        .and_then(|n| {
            req.path()
                .len()
                .checked_mul(4)
                .and_then(|m| n.checked_add(m))
        })
        .and_then(|n| n.checked_add(policy.max_response_metadata_bytes));
    let Some(scratch) = scratch else {
        return HttpResponse::ServiceUnavailable().finish();
    };
    let Some(_scratch) = service.control.budget.reserve(scratch) else {
        service.control.quota.refuse_workspace();
        return HttpResponse::ServiceUnavailable().finish();
    };
    service
        .control
        .quota
        .observe_retained(service.control.budget.used_bytes());
    let decoded = match percent_encoding::percent_decode_str(path).decode_utf8() {
        Ok(path) => path,
        Err(_) => return HttpResponse::BadRequest().finish(),
    };
    let prefix = service.index.router_prefix.as_ref();
    if (!prefix.is_empty()
        && (decoded == prefix
            || decoded
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))))
        || (decoded == "/health" || decoded.starts_with("/health/") || decoded == "/metrics")
    {
        return HttpResponse::NotFound().finish();
    }
    let key = decoded.strip_prefix('/').unwrap_or(&decoded);
    let key = if key.is_empty() { "index.html" } else { key };
    let limits: UiManifestLimits = policy.into();
    if limits.validate_path(key).is_err() {
        return HttpResponse::BadRequest().finish();
    }
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return HttpResponse::MethodNotAllowed()
            .insert_header((header::ALLOW, "GET, HEAD"))
            .finish();
    }
    let found = service.index.files.get(key.as_bytes()).or_else(|| {
        let last = key.rsplit('/').next().unwrap_or(key);
        if !last.contains('.') {
            service.index.files.get(b"index.html".as_slice())
        } else {
            None
        }
    });
    let Some(asset) = found else {
        return HttpResponse::NotFound().finish();
    };
    let representation = match representation(req, asset) {
        Ok(representation) => representation,
        Err(status) => {
            return HttpResponse::build(status)
                .insert_header((header::VARY, "Accept-Encoding, Range"))
                .finish()
        }
    };
    match conditional(req, asset, representation) {
        Ok(Some(status)) => return base(asset, representation, status).finish(),
        Err(status) => return HttpResponse::build(status).finish(),
        Ok(None) => {}
    }
    if Instant::now() >= deadline || service.control.cancellation.is_cancelled() {
        return HttpResponse::ServiceUnavailable().finish();
    }
    if req.method() == Method::HEAD {
        // Actix derives the header for a sized body, including a zero-length one.
        return base(asset, representation, StatusCode::OK)
            .insert_header((header::CONTENT_TYPE, asset.content_type))
            .no_chunking(representation.body.len() as u64)
            .streaming(stream::empty::<Result<Bytes, Infallible>>());
    }
    if let Some(raw) = req.headers().get(header::RANGE).filter(|_| {
        representation.encoding == ContentEncoding::Identity && if_range(req, representation)
    }) {
        if raw.len() > policy.max_range_header_bytes {
            service
                .control
                .quota
                .response
                .refuse(ResponseDimension::RangeHeader);
            return HttpResponse::RequestHeaderFieldsTooLarge().finish();
        }
        service
            .control
            .quota
            .response
            .observe(ResponseDimension::RangeHeader, raw.len() as u64);
        let requested_ranges = raw.as_bytes().iter().filter(|b| **b == b',').count() + 1;
        if requested_ranges > policy.max_ranges {
            service
                .control
                .quota
                .response
                .refuse(ResponseDimension::Ranges);
            return unsatisfied(service, asset, representation);
        }
        if representation.body.is_empty() {
            return unsatisfied(service, asset, representation);
        }
        match Range::parse(req) {
            Ok(Range::Unregistered(..)) => {}
            Ok(Range::Bytes(specifications)) => {
                service
                    .control
                    .quota
                    .response
                    .observe(ResponseDimension::Ranges, specifications.len() as u64);
                let mut ranges = Vec::new();
                if ranges.try_reserve_exact(specifications.len()).is_err() {
                    return HttpResponse::ServiceUnavailable().finish();
                }
                for specification in specifications {
                    if let Some((start, end)) =
                        specification.to_satisfiable_range(representation.body.len() as u64)
                    {
                        let (Ok(start), Ok(end)) = (usize::try_from(start), usize::try_from(end))
                        else {
                            return unsatisfied(service, asset, representation);
                        };
                        ranges.push((start, end));
                    }
                }
                if ranges.is_empty() {
                    return unsatisfied(service, asset, representation);
                }
                ranges.sort_unstable();
                let mut written = 0;
                for index in 0..ranges.len() {
                    let next = ranges[index];
                    if written > 0 && next.0 <= ranges[written - 1].1.saturating_add(1) {
                        ranges[written - 1].1 = ranges[written - 1].1.max(next.1);
                    } else {
                        ranges[written] = next;
                        written += 1;
                    }
                }
                ranges.truncate(written);
                if Instant::now() >= deadline {
                    return HttpResponse::ServiceUnavailable().finish();
                }
                if ranges.len() == 1 {
                    let (start, end) = ranges[0];
                    let Some(after) = end.checked_add(1) else {
                        return unsatisfied(service, asset, representation);
                    };
                    let text = format!("bytes {start}-{end}/{}", representation.body.len());
                    let Ok(value) = field_value(service, text.as_bytes()) else {
                        return HttpResponse::ServiceUnavailable().finish();
                    };
                    return base(asset, representation, StatusCode::PARTIAL_CONTENT)
                        .insert_header((header::CONTENT_TYPE, asset.content_type))
                        .insert_header((header::CONTENT_RANGE, value))
                        .body(representation.body.slice(start..after));
                }
                return multipart(service, asset, representation, &ranges)
                    .unwrap_or_else(|_| HttpResponse::ServiceUnavailable().finish());
            }
            Err(_) => return unsatisfied(service, asset, representation),
        }
    }
    base(asset, representation, StatusCode::OK)
        .insert_header((header::CONTENT_TYPE, asset.content_type))
        .body(representation.body.clone())
}

/// Negotiate only the prepared representations using Actix's parsed field.
/// Explicit entries override wildcard; contradictory repeated qualities fail closed.
fn representation<'a>(
    req: &HttpRequest,
    asset: &'a Asset,
) -> Result<&'a Representation, StatusCode> {
    if !req.headers().contains_key(header::ACCEPT_ENCODING) {
        return Ok(&asset.identity);
    }
    let encodings = [
        ContentEncoding::Identity,
        ContentEncoding::Brotli,
        ContentEncoding::Zstd,
        ContentEncoding::Gzip,
        ContentEncoding::Deflate,
    ];
    let mut qualities = [None; 5];
    let mut wildcard = None;
    let mut populated = false;
    for value in req.headers().get_all(header::ACCEPT_ENCODING) {
        let value = value.to_str().map_err(|_| StatusCode::BAD_REQUEST)?;
        for raw in value.split(',') {
            let raw = raw.trim_matches([' ', '\t']);
            if raw.is_empty() {
                continue;
            }
            populated = true;
            // The aggregate parser discards invalid items. Parse each standard
            // QualityItem directly so an invalid q-value cannot become identity.
            let item = raw
                .parse::<QualityItem<Preference<Encoding>>>()
                .map_err(|_| StatusCode::BAD_REQUEST)?;
            let destination = match item.item {
                Preference::Any => Some(&mut wildcard),
                Preference::Specific(Encoding::Known(known)) => encodings
                    .iter()
                    .position(|supported| *supported == known)
                    .map(|index| &mut qualities[index]),
                Preference::Specific(Encoding::Unknown(token)) => {
                    // Reuse the standard HTTP token grammar; typed QualityItem can
                    // leave an extra parameter embedded in an otherwise unknown name.
                    HeaderName::from_bytes(token.as_bytes())
                        .map_err(|_| StatusCode::BAD_REQUEST)?;
                    None
                }
            };
            if let Some(destination) = destination {
                if destination.is_some_and(|previous| previous != item.quality) {
                    return Err(StatusCode::BAD_REQUEST);
                }
                *destination = Some(item.quality);
            }
        }
    }
    if !populated {
        return Ok(&asset.identity);
    }
    let identity_allowed = qualities[0].map_or_else(
        || wildcard != Some(Quality::ZERO),
        |quality| quality > Quality::ZERO,
    );
    // Range is evaluated on identity when the client accepts it. Otherwise the
    // valid Range is ignored and the complete negotiated coded body is served.
    if req.method() == Method::GET && req.headers().contains_key(header::RANGE) && identity_allowed
    {
        return Ok(&asset.identity);
    }
    let mut selected = None;
    let mut quality = Quality::ZERO;
    for (index, candidate) in asset.coded.iter().enumerate() {
        let candidate_quality = qualities[index + 1].or(wildcard).unwrap_or(Quality::ZERO);
        if candidate_quality > quality {
            selected = Some(candidate);
            quality = candidate_quality;
        }
    }
    if identity_allowed
        && (selected.is_none() || qualities[0].is_some_and(|identity| identity > quality))
    {
        return Ok(&asset.identity);
    }
    selected.ok_or(StatusCode::NOT_ACCEPTABLE)
}
