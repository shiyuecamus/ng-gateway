//! Original HTTP arrival, immutable resource limits and standard bounded JSON.

use ng_gateway_common::settings::resource_quotas;
use web::Data;
#[macro_use]
pub(crate) mod decode;
pub(crate) mod owner;
pub(crate) mod representation;

use crate::{
    capability::ObservationOutputBinding,
    ingress::{
        decode::{Decode, Failure, Scope},
        owner::{Direction, Origin, Owner, Upgrade},
    },
    response::{error::WebError, WebResult},
    ManagementServices,
};
use actix_web::{
    dev::{Decompress, Payload, ServiceRequest, ServiceResponse},
    error::PayloadError,
    http::{
        header::{ContentLength, Header},
        StatusCode,
    },
    middleware::Next,
    mime as actix_web_mime, web, Error, FromRequest, HttpMessage, HttpRequest, HttpResponse,
    ResponseError,
};
use futures_util::{future::Either, Stream};
use ng_gateway_domain::{
    error::{NGError, NGResult},
    settings::{AuthorizationPolicyQuotaLimits, Settings, Web},
    web::input::{RequestInput, RequestOrigin},
};
use ng_gateway_runtime::{
    admission::{blocking::BlockingWork, output::Output, ByteBudget, ByteLease},
    allocation::Shared,
};
use pin_project_lite::pin_project;
use std::{
    future::{ready, Future, Ready},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    marker::PhantomData,
    mem,
    ops::Deref,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{self, Sleep},
};

/// The API entry witness is created before authentication and payload extraction.
#[derive(Clone, Debug)]
pub(crate) struct RequestArrival {
    pub(crate) received_at: Instant,
    /// The shared original slot survives extraction and accepted backend work.
    pub(crate) origin: Shared<Origin>,
    /// The same checked view is available to responders after resource extraction.
    pub(crate) business: Shared<dyn RequestOrigin>,
}

impl FromRequest for RequestArrival {
    type Error = Error;
    type Future = Ready<Result<Self, Error>>;
    fn from_request(request: &HttpRequest, _: &mut Payload) -> Self::Future {
        ready(
            request
                .extensions()
                .get::<Self>()
                .cloned()
                .ok_or_else(|| JsonFailure::RequestAdmission.into()),
        )
    }
}

impl RequestArrival {
    /// Only this exact extracted request can enter its original accepted business tier.
    pub(crate) async fn run_input<T, U, Make, Work>(
        &self,
        input: RequestInput<T>,
        make: Make,
    ) -> RequestInput<WebResult<U>>
    where
        T: Send + 'static,
        U: Send + 'static,
        Make: FnOnce(T, RequestInput<()>) -> Work + Send + 'static,
        Work: Future<Output = WebResult<U>> + Send + 'static,
    {
        if !Shared::ptr_eq(input.origin(), &self.business) {
            return input.map(|_| Err(WebError::ServiceUnavailable));
        }
        Origin::run_input(&self.origin, input, make)
            .await
            .map(|result| result.map_err(input_error).and_then(|result| result))
    }

    /// Retain the source's existing complete file-workspace allowance in this request.
    pub(crate) fn reserve_quota_source(&self, request: &RequestInput<()>) -> WebResult<()> {
        if !Shared::ptr_eq(request.origin(), &self.business) {
            return Err(WebError::ServiceUnavailable);
        }
        let result = request.reserve(resource_quotas::SOURCE_OBSERVATION_RESERVATION_BYTES);
        self.origin.observe_quota_source_reservation(&result);
        result.map_err(input_error)
    }

    /// Record a successful authorized source read after accepted work handed off its result.
    pub(crate) fn observe_quota_source_handoff(&self) {
        self.origin.observe_quota_source_handoff();
    }

    /// Real synchronous work stays in the existing native join/publication owner.
    pub(crate) async fn blocking<T, U, Make>(
        &self,
        context: RequestInput<()>,
        value: T,
        make: Make,
    ) -> WebResult<U>
    where
        T: Send + 'static,
        U: Send + 'static,
        Make: FnOnce(T) -> WebResult<U> + Send + 'static,
    {
        let original = context.origin().allocation_budget().clone();
        let output = context.origin().output_owner().map_err(input_error)?;
        let input = context.map(|()| value);
        let (work, result) = BlockingWork::new(&original, move || move || Ok(input.map(make)))
            .map_err(input_error)?;
        output
            .spawn_blocking(work)
            .map_err(input_error)?
            .await
            .map_err(input_error)?;
        let completed = result.await.map_err(input_error)?;
        completed.into_parts().value
    }

    /// The actual native producer uses the same host as the original arrival owner.
    pub(crate) fn runtime(&self) -> &Handle {
        self.origin.runtime()
    }

    /// Admit a computed Copy command without constructing uncharged heap storage.
    pub(crate) fn fixed<T: Copy>(&self, value: T) -> Result<RequestInput<T>, WebError> {
        let budget = self.business.allocation_budget().clone();
        RequestInput::new(self.business.clone(), || {
            Ok((value, ByteLease::new(budget)))
        })
        .map_err(input_error)
    }

    /// The existing importer hands off a charged physical copy to its accepted owner.
    /// This does not qualify the importer's earlier workbook or native allocations.
    pub(crate) fn copy_input<T: Decode>(&self, value: &T) -> Result<RequestInput<T>, WebError> {
        RequestInput::new(self.business.clone(), || {
            let mut scope = Scope::new(self.business.allocation_budget());
            let copy = value
                .copy_value(&mut scope)
                .map_err(|_| StdErrorKind::OutOfMemory)?;
            Ok((copy, scope.into_credit()))
        })
        .map_err(input_error)
    }
}

/// Preserve fixed capacity/deadline outcomes before a computed command is accepted.
pub(crate) fn input_error(error: IoError) -> WebError {
    match error.kind() {
        StdErrorKind::OutOfMemory | StdErrorKind::WouldBlock => WebError::TooManyRequests,
        StdErrorKind::TimedOut => WebError::RequestTimeout,
        _ => WebError::ServiceUnavailable,
    }
}

/// Nested routing cannot replace an earlier arrival with a later timestamp.
pub(crate) async fn capture_arrival<B>(
    request: ServiceRequest,
    next: Next<B>,
) -> Result<ServiceResponse<B>, Error> {
    {
        let mut extensions = request.extensions_mut();
        if extensions.get::<RequestArrival>().is_none() {
            let admission = request
                .app_data::<Shared<Owner>>()
                .ok_or(JsonFailure::RequestAdmission)?;
            let received_at = Instant::now();
            let origin = Owner::arrive(admission, received_at).map_err(JsonFailure::from)?;
            let business = Origin::business(&origin).map_err(JsonFailure::from)?;
            extensions.insert(business.clone());
            extensions.insert(RequestArrival {
                received_at,
                origin,
                business,
            });
        }
    }
    let output = {
        let extensions = request.extensions();
        extensions
            .get::<Shared<dyn RequestOrigin>>()
            .ok_or(JsonFailure::RequestAdmission)?
            .output_owner()
            .map_err(JsonFailure::from)?
    };
    output.scope(next.call(request)).await
}

/// Preserve the actual arrival when a WebSocket upgrades the HTTP transport.
pub(crate) fn upgrade_output(request: &HttpRequest, timeout: Duration) -> StdResult<Upgrade> {
    let extensions = request.extensions();
    let arrival = extensions
        .get::<RequestArrival>()
        .ok_or(StdErrorKind::NotConnected)?;
    Origin::upgrade_output(&arrival.origin, timeout)
}

/// Bind native output before compression transforms a response produced in this scope.
pub(crate) async fn bind_output<B>(
    request: ServiceRequest,
    next: Next<B>,
) -> Result<ServiceResponse<B>, Error> {
    let owner = Output::current().map_err(JsonFailure::from)?;
    let mut response = next.call(request).await?;
    let observation = response
        .response_mut()
        .extensions_mut()
        .remove::<ObservationOutputBinding>();
    let head = response.response_mut().head_mut();
    if let Some(existing) = &head.output_owner {
        if !existing
            .allocation_budget()
            .is_same_domain(owner.allocation_budget())
            && !observation.is_some_and(|binding| binding.matches(&owner, existing))
        {
            return Err(JsonFailure::RequestAdmission.into());
        }
    } else {
        head.output_owner = Some(owner);
    }
    Ok(response)
}

/// A nearest-resource policy governs standard decoding and its original lifetime.
#[derive(Clone, Copy, Debug)]
pub(crate) struct JsonPolicy {
    max_bytes: usize,
    read_timeout: Duration,
}

impl JsonPolicy {
    const MANAGEMENT: Self = Self {
        max_bytes: Web::DEFAULT_MANAGEMENT_JSON_BYTES,
        read_timeout: Duration::from_millis(Web::DEFAULT_JSON_BODY_TIMEOUT_MS),
    };

    fn checked(max_bytes: usize, read_timeout: Duration) -> NGResult<Self> {
        if max_bytes == 0 || max_bytes > isize::MAX as usize || read_timeout.is_zero() {
            return Err(NGError::ConfigurationError(
                "Invalid API JSON resource policy".into(),
            ));
        }
        Ok(Self {
            max_bytes,
            read_timeout,
        })
    }
}

/// Construct once from checked immutable settings; no request reads global settings.
#[derive(Clone, Copy)]
pub(crate) struct ApiJsonLimits {
    pub(crate) management: JsonPolicy,
    pub(crate) control: JsonPolicy,
    pub(crate) app_configuration: JsonPolicy,
    pub(crate) permissions: JsonPolicy,
    pub(crate) user_roles: JsonPolicy,
    pub(crate) engineering_small: JsonPolicy,
    pub(crate) engineering_selection: JsonPolicy,
    pub(crate) engineering_mapping: JsonPolicy,
}

impl TryFrom<&Settings> for ApiJsonLimits {
    type Error = NGError;

    fn try_from(settings: &Settings) -> NGResult<Self> {
        settings.web.validate_json_limits()?;
        settings.general.control.validate()?;
        settings.general.northward.app_configuration.validate()?;
        settings.web.authentication.validate(&settings.web.jwt)?;
        let timeout = Duration::from_millis(settings.web.json_body_timeout_ms);
        let engineering_timeout =
            Duration::from_millis(settings.general.engineering.request_timeout_ms);
        let control_bytes =
            usize::try_from(settings.general.control.max_request_bytes).map_err(|_| {
                NGError::ConfigurationError(
                    "Control JSON limit exceeds target address range".into(),
                )
            })?;
        // One signed i32 has at most eleven characters; a comma adds one.
        // Raw formatting still consumes the actual resource byte allowance.
        let roles_bytes = settings
            .web
            .authentication
            .max_policy_entries
            .checked_mul(AuthorizationPolicyQuotaLimits::ROLE_ID_ELEMENT_BYTES)
            .and_then(|bytes| bytes.checked_add(2))
            .ok_or_else(|| {
                NGError::ConfigurationError("Role assignment JSON limit overflow".into())
            })?
            .max(settings.web.management_json_bytes);
        Ok(Self {
            management: JsonPolicy::checked(settings.web.management_json_bytes, timeout)?,
            control: JsonPolicy::checked(control_bytes, timeout)?,
            app_configuration: JsonPolicy::checked(
                settings
                    .general
                    .northward
                    .app_configuration
                    .max_request_bytes,
                timeout,
            )?,
            permissions: JsonPolicy::checked(
                settings.web.authentication.max_policy_bytes,
                timeout,
            )?,
            user_roles: JsonPolicy::checked(roles_bytes, timeout)?,
            engineering_small: JsonPolicy::checked(32 * 1024, engineering_timeout)?,
            engineering_selection: JsonPolicy::checked(128 * 1024, engineering_timeout)?,
            engineering_mapping: JsonPolicy::checked(
                settings.general.engineering.max_mapping_bytes,
                engineering_timeout,
            )?,
        })
    }
}

/// Public diagnostics contain only fixed product codes, never native input text.
#[derive(Debug, thiserror::Error)]
enum JsonFailure {
    #[error("A JSON content type is required")]
    ContentType,
    #[error("JSON request exceeds its resource byte limit")]
    TooLarge,
    #[error("JSON request is malformed")]
    Malformed,
    #[error("Original JSON request deadline exceeded")]
    Deadline,
    #[error("Original API request witness is unavailable")]
    MissingWitness,
    #[error("Engineering JSON admission is unavailable")]
    Admission,
    #[error("Engineering JSON capacity is exhausted")]
    Capacity,
    #[error("API service is unavailable")]
    RequestAdmission,
    #[error("API request capacity is exhausted")]
    RequestCapacity,
    #[error("JSON request processing failed")]
    Internal,
}

impl JsonFailure {
    fn observed(self, origin: &Origin) -> Error {
        origin.record_json_refusal(&self);
        self.into()
    }
}

impl ResponseError for JsonFailure {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::ContentType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Malformed => StatusCode::BAD_REQUEST,
            Self::Deadline => StatusCode::REQUEST_TIMEOUT,
            Self::MissingWitness | Self::Admission | Self::RequestAdmission => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::Capacity | Self::RequestCapacity => StatusCode::TOO_MANY_REQUESTS,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn error_response(&self) -> HttpResponse {
        let body: &'static str = match self {
            Self::ContentType => {
                r#"{"error":"JsonContentType","message":"A JSON content type is required"}"#
            }
            Self::TooLarge => {
                r#"{"error":"JsonTooLarge","message":"JSON request exceeds its resource byte limit"}"#
            }
            Self::Malformed => r#"{"error":"JsonMalformed","message":"JSON request is malformed"}"#,
            Self::Deadline => {
                r#"{"error":"JsonDeadline","message":"Original JSON request deadline exceeded"}"#
            }
            Self::MissingWitness => {
                r#"{"error":"ApiWitnessUnavailable","message":"Original API request witness is unavailable"}"#
            }
            Self::Admission => {
                r#"{"error":"EngineeringAdmissionUnavailable","message":"Engineering JSON admission is unavailable"}"#
            }
            Self::Capacity => {
                r#"{"error":"EngineeringCapacity","message":"Engineering JSON capacity is exhausted"}"#
            }
            Self::RequestAdmission => {
                r#"{"error":"ApiAdmissionUnavailable","message":"API service is unavailable"}"#
            }
            Self::RequestCapacity => {
                r#"{"error":"ApiCapacity","message":"API request capacity is exhausted"}"#
            }
            Self::Internal => {
                r#"{"error":"JsonInternal","message":"JSON request processing failed"}"#
            }
        };
        HttpResponse::build(self.status_code())
            .content_type("application/json")
            .body(body)
    }
}

impl From<IoError> for JsonFailure {
    fn from(error: IoError) -> Self {
        match error.kind() {
            StdErrorKind::TimedOut => Self::Deadline,
            StdErrorKind::OutOfMemory | StdErrorKind::WouldBlock => Self::RequestCapacity,
            StdErrorKind::FileTooLarge => Self::TooLarge,
            StdErrorKind::InvalidData => Self::Malformed,
            _ => Self::RequestAdmission,
        }
    }
}

impl From<PayloadError> for JsonFailure {
    fn from(error: PayloadError) -> Self {
        match error {
            PayloadError::Overflow => Self::TooLarge,
            PayloadError::Io(error) => match error.kind() {
                StdErrorKind::TimedOut => Self::Deadline,
                StdErrorKind::OutOfMemory | StdErrorKind::WouldBlock => Self::RequestCapacity,
                StdErrorKind::FileTooLarge => Self::TooLarge,
                _ => Self::Malformed,
            },
            _ => Self::Malformed,
        }
    }
}

/// Owned JSON retains actual typed allocation credit through all later consumers.
pub(crate) struct RequestJson<T>(RequestInput<T>);

impl<T> RequestJson<T> {
    /// Transfer both data and its original receipt; never return an unowned T.
    pub(crate) fn into_inner(self) -> RequestInput<T> {
        self.0
    }
}

impl<T> Deref for RequestJson<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

/// Raw decoded backing is replaced only while old and new allocations are charged.
pub(crate) struct BodyBacking {
    bytes: Vec<u8>,
    credit: ByteLease,
    limit: usize,
}

impl BodyBacking {
    /// Retain the existing domain; allocate backing only when input bytes arrive.
    pub(crate) fn new(original: &ByteBudget, limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            credit: ByteLease::new(original.clone()),
            limit,
        }
    }

    /// Admit the old/new capacity peak before copying, within the caller's byte limit.
    pub(crate) fn extend(&mut self, input: &[u8]) -> StdResult<()> {
        let needed = self
            .bytes
            .len()
            .checked_add(input.len())
            .filter(|needed| *needed <= self.limit)
            .ok_or(StdErrorKind::FileTooLarge)?;
        if needed > self.bytes.capacity() {
            let capacity = needed
                .max(
                    self.bytes
                        .capacity()
                        .checked_mul(2)
                        .ok_or(StdErrorKind::OutOfMemory)?,
                )
                .max(4096.min(self.limit))
                .min(self.limit);
            let credit = self
                .credit
                .budget()
                .reserve(capacity)
                .ok_or(StdErrorKind::OutOfMemory)?;
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(capacity)
                .map_err(|_| StdErrorKind::OutOfMemory)?;
            if bytes.capacity() != capacity {
                return Err(StdErrorKind::OutOfMemory.into());
            }
            bytes.extend_from_slice(&self.bytes);
            let old = mem::replace(&mut self.bytes, bytes);
            drop(old);
            self.credit = credit;
        }
        self.bytes.extend_from_slice(input);
        Ok(())
    }

    fn retire(&mut self) -> Result<(), JsonFailure> {
        drop(mem::take(&mut self.bytes));
        if self.credit.shrink_to(0) {
            Ok(())
        } else {
            Err(JsonFailure::Internal)
        }
    }
}

impl AsRef<[u8]> for BodyBacking {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Transfer the actual backing and its existing charge without another copy.
impl From<BodyBacking> for (Vec<u8>, ByteLease) {
    fn from(backing: BodyBacking) -> Self {
        (backing.bytes, backing.credit)
    }
}

pin_project! {
    pub(crate) struct JsonRead<T> {
        body: Decompress<Payload>,
        backing: BodyBacking,
        origin: Shared<Origin>,
        business: Shared<dyn RequestOrigin>,
        #[pin]
        timer: Sleep,
        deadline: Instant,
        finished: bool,
        kind: PhantomData<fn() -> T>,
    }
}

impl<T: Decode> Future for JsonRead<T> {
    type Output = Result<RequestJson<T>, Error>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        if *this.finished {
            return Poll::Ready(Err(JsonFailure::Internal.into()));
        }
        loop {
            if Instant::now() >= *this.deadline {
                *this.finished = true;
                return Poll::Ready(Err(JsonFailure::Deadline.observed(this.origin)));
            }
            if let Err(error) = this.origin.check_for(Direction::Input) {
                *this.finished = true;
                return Poll::Ready(Err(JsonFailure::from(error).observed(this.origin)));
            }
            let chunk = Pin::new(&mut *this.body).poll_next(context);
            if Instant::now() >= *this.deadline {
                *this.finished = true;
                return Poll::Ready(Err(JsonFailure::Deadline.observed(this.origin)));
            }
            match chunk {
                Poll::Pending => {
                    return match this.timer.as_mut().poll(context) {
                        Poll::Ready(()) => {
                            *this.finished = true;
                            Poll::Ready(Err(JsonFailure::Deadline.observed(this.origin)))
                        }
                        Poll::Pending => Poll::Pending,
                    }
                }
                Poll::Ready(Some(Err(error))) => {
                    *this.finished = true;
                    return Poll::Ready(Err(JsonFailure::from(error).observed(this.origin)));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    if let Err(error) = this.backing.extend(&chunk) {
                        *this.finished = true;
                        return Poll::Ready(Err(JsonFailure::from(error).observed(this.origin)));
                    }
                }
                Poll::Ready(None) => {
                    *this.finished = true;
                    let parsed = RequestInput::new(this.business.clone(), || {
                        decode::from_slice::<T>(
                            this.origin.allocation_budget(),
                            &this.backing.bytes,
                        )
                        .map_err(|error| {
                            IoError::from(match error {
                                Failure::Capacity => StdErrorKind::OutOfMemory,
                                Failure::Malformed => StdErrorKind::InvalidData,
                            })
                        })
                    });
                    if Instant::now() >= *this.deadline {
                        drop(parsed);
                        return Poll::Ready(Err(JsonFailure::Deadline.observed(this.origin)));
                    }
                    if let Err(error) = this.backing.retire() {
                        drop(parsed);
                        return Poll::Ready(Err(error.into()));
                    }
                    return Poll::Ready(
                        parsed
                            .map(RequestJson)
                            .map_err(|error| JsonFailure::from(error).observed(this.origin)),
                    );
                }
            }
        }
    }
}

impl<T: Decode> FromRequest for RequestJson<T> {
    type Error = Error;
    type Future = Either<JsonRead<T>, Ready<Result<Self, Error>>>;

    fn from_request(request: &HttpRequest, payload: &mut Payload) -> Self::Future {
        let Some(arrival) = request.extensions().get::<RequestArrival>().cloned() else {
            return Either::Right(ready(Err(JsonFailure::MissingWitness.into())));
        };
        let policy = request
            .app_data::<JsonPolicy>()
            .copied()
            .unwrap_or(JsonPolicy::MANAGEMENT);
        let Some(deadline) = arrival.received_at.checked_add(policy.read_timeout) else {
            return Either::Right(ready(Err(JsonFailure::Internal.into())));
        };
        if Instant::now() >= deadline {
            return Either::Right(ready(Err(JsonFailure::Deadline.observed(&arrival.origin))));
        }
        if let Err(error) = arrival.origin.bind_read_deadline(deadline) {
            return Either::Right(ready(Err(
                JsonFailure::from(error).observed(&arrival.origin)
            )));
        }
        let json = request.mime_type().ok().flatten().is_some_and(|mime| {
            mime.subtype() == actix_web_mime::JSON || mime.suffix() == Some(actix_web_mime::JSON)
        });
        if !json {
            return Either::Right(ready(Err(JsonFailure::ContentType.into())));
        }
        if ContentLength::parse(request).is_ok_and(|length| length.0 > policy.max_bytes) {
            return Either::Right(ready(Err(JsonFailure::TooLarge.observed(&arrival.origin))));
        }
        let output = match Origin::output(&arrival.origin, Direction::Input) {
            Ok(output) => output,
            Err(error) => {
                return Either::Right(ready(Err(
                    JsonFailure::from(error).observed(&arrival.origin)
                )))
            }
        };
        let body = match Decompress::with_owner(
            payload.take(),
            request.headers(),
            output,
            policy.max_bytes,
        ) {
            Ok(body) => body,
            Err(error) => {
                return Either::Right(ready(Err(
                    JsonFailure::from(error).observed(&arrival.origin)
                )))
            }
        };
        Either::Left(JsonRead {
            body,
            backing: BodyBacking::new(arrival.origin.allocation_budget(), policy.max_bytes),
            origin: arrival.origin,
            business: arrival.business,
            timer: time::sleep_until(deadline.into()),
            deadline,
            finished: false,
            kind: PhantomData,
        })
    }
}

/// The original engineering count permit stays with the handler after decoding.
pub(crate) struct EngineeringJson<T> {
    pub(crate) value: RequestInput<T>,
    pub(crate) admission: OwnedSemaphorePermit,
}

pin_project! {
    pub(crate) struct EngineeringRead<T>
    where T: Decode,
    {
        #[pin]
        body: <RequestJson<T> as FromRequest>::Future,
        admission: Option<OwnedSemaphorePermit>,
    }
}

impl<T: Decode> EngineeringRead<T> {
    /// Acquire the original count owner before taking or decoding payload bytes.
    pub(crate) fn new(
        request: &HttpRequest,
        payload: &mut Payload,
        uploads: &Arc<Semaphore>,
    ) -> Result<Self, Error> {
        let admission = Arc::clone(uploads)
            .try_acquire_owned()
            .map_err(|_| Error::from(JsonFailure::Capacity))?;
        Ok(Self {
            body: RequestJson::from_request(request, payload),
            admission: Some(admission),
        })
    }
}

impl<T: Decode> Future for EngineeringRead<T> {
    type Output = Result<EngineeringJson<T>, Error>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        match this.body.poll(context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Ready(Ok(value)) => match this.admission.take() {
                Some(admission) => Poll::Ready(Ok(EngineeringJson {
                    value: value.into_inner(),
                    admission,
                })),
                None => Poll::Ready(Err(JsonFailure::Internal.into())),
            },
        }
    }
}

impl<T: Decode> FromRequest for EngineeringJson<T> {
    type Error = Error;
    type Future = Either<EngineeringRead<T>, Ready<Result<Self, Error>>>;

    fn from_request(request: &HttpRequest, payload: &mut Payload) -> Self::Future {
        let Some(state) = request.app_data::<Data<ManagementServices>>() else {
            return Either::Right(ready(Err(JsonFailure::Admission.into())));
        };
        match EngineeringRead::new(request, payload, &state.engineering_uploads) {
            Ok(read) => Either::Left(read),
            Err(error) => Either::Right(ready(Err(error))),
        }
    }
}
