//! Publication-aware HTTP bodies over already admitted observation backing.

pub(crate) mod certificate;

use crate::response::error::WebError;
use actix_web::{
    body::{BodySize, BoxBody, MessageBody},
    Error, HttpResponse, HttpResponseBuilder,
};
use bytes::Bytes;
use ng_gateway_domain::{
    ports::capability::{CapabilityResult, ObservationPublication, ObservationResponse},
    web::input::RequestInput,
};
use ng_gateway_runtime::admission::output::Output;
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

/// Retain origin and admission until the HTTP body and every yielded backing alias leave.
pub(crate) struct ObservationBody {
    bytes: Bytes,
    publication: Arc<dyn ObservationPublication>,
    size: u64,
    failed: bool,
}
impl From<ObservationResponse> for ObservationBody {
    fn from(result: ObservationResponse) -> Self {
        let size = result.as_ref().len() as u64;
        let publication = Arc::clone(result.publication());
        Self {
            bytes: Bytes::from(result),
            publication,
            size,
            failed: false,
        }
    }
}
impl From<CapabilityResult> for ObservationBody {
    fn from(result: CapabilityResult) -> Self {
        ObservationResponse::from(result).into()
    }
}
impl MessageBody for ObservationBody {
    type Error = Error;
    fn size(&self) -> BodySize {
        BodySize::Sized(self.size)
    }
    fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Result<Bytes, Error>>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(None);
        }
        if let Err(error) = this.publication.check() {
            this.failed = true;
            this.bytes = Bytes::new();
            return Poll::Ready(Some(Err(WebError::from(error).into())));
        }
        if this.bytes.is_empty() {
            return Poll::Ready(None);
        }
        let size = this.bytes.len().min(64 * 1024);
        Poll::Ready(Some(Ok(this.bytes.split_to(size))))
    }
}

/// Native response owner keeps the actual producing publication and its original allocation domain.
struct ObservationOutput {
    revoked: Mutex<Option<ng_gateway_runtime::admission::future::AdmittedFuture<'static, ()>>>,
    publication: Arc<dyn ObservationPublication>,
    request: Output,
}

/// The response may use its producing domain only for this exact HTTP arrival.
pub(crate) struct ObservationOutputBinding {
    request: Output,
    response: Output,
}

impl ObservationOutputBinding {
    pub(crate) fn matches(&self, request: &Output, response: &Output) -> bool {
        self.request.ptr_eq(request) && self.response.ptr_eq(response)
    }
}
impl ObservationOutput {
    /// Preserve native I/O failure classes without retaining an untrusted diagnostic string.
    fn io_error(error: ng_gateway_domain::error::NGError) -> std::io::Error {
        std::io::Error::from(match error {
            ng_gateway_domain::error::NGError::Timeout(_) => std::io::ErrorKind::TimedOut,
            ng_gateway_domain::error::NGError::Authentication(_) => {
                std::io::ErrorKind::PermissionDenied
            }
            ng_gateway_domain::error::NGError::ResourceExhausted(_) => {
                std::io::ErrorKind::OutOfMemory
            }
            _ => std::io::ErrorKind::ConnectionAborted,
        })
    }
}
impl std::fmt::Debug for ObservationOutput {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("ObservationOutput")
            .finish_non_exhaustive()
    }
}
impl ng_gateway_runtime::admission::output::OutputOwner for ObservationOutput {
    fn check_output(&self) -> std::io::Result<()> {
        self.request.check_output()?;
        self.publication.check().map_err(Self::io_error)
    }
    fn poll_output(&self, context: &mut Context<'_>) -> std::io::Result<()> {
        self.request.poll_output(context)?;
        self.publication.check().map_err(Self::io_error)?;
        let mut revoked = self
            .revoked
            .lock()
            .map_err(|_| std::io::ErrorKind::ConnectionAborted)?;
        if let Some(future) = revoked.as_mut() {
            if Pin::new(future).poll(context).is_pending() {
                return self.check_output();
            }
        }
        revoked.take();
        Err(std::io::ErrorKind::ConnectionAborted.into())
    }
    fn allocation_budget(&self) -> &ng_gateway_runtime::admission::ByteBudget {
        self.publication.host_budget()
    }
    fn spawn_blocking(
        &self,
        work: ng_gateway_runtime::admission::blocking::BlockingWork,
    ) -> std::io::Result<
        ng_gateway_runtime::admission::future::AdmittedFuture<'static, std::io::Result<()>>,
    > {
        self.check_output()?;
        let registration = Arc::clone(&self.publication)
            .spawn_blocking(work)
            .map_err(Self::io_error)?;
        ng_gateway_runtime::admission::future::AdmittedFuture::new(
            self.allocation_budget(),
            move || async move { registration.await.map_err(Self::io_error) },
        )
        .ok_or_else(|| std::io::ErrorKind::OutOfMemory.into())
    }
    fn cancel_output(&self) {
        self.request.cancel_output();
        self.publication.context().cancellation().cancel();
    }
}
impl ObservationBody {
    /// Retain a transformed workbook's HTTP receipt and its exact captured publication.
    pub(crate) fn from_workbook(
        bytes: RequestInput<Vec<u8>>,
        publication: Arc<dyn ObservationPublication>,
    ) -> Result<Self, WebError> {
        bytes.check().map_err(crate::ingress::input_error)?;
        publication.check().map_err(WebError::from)?;
        let size = bytes.len() as u64;
        bytes
            .reserve(std::mem::size_of::<WorkbookBacking>())
            .map_err(crate::ingress::input_error)?;
        Ok(Self {
            bytes: Bytes::from_owner(WorkbookBacking {
                bytes,
                _publication: Arc::clone(&publication),
            }),
            publication,
            size,
            failed: false,
        })
    }

    /// Create a response-carried owner before the body can be transformed or erased.
    fn output_owner(&self, request: Output) -> ng_gateway_domain::error::NGResult<Output> {
        self.publication.check()?;
        let revoked = Arc::clone(&self.publication).revoked()?;
        Output::new(ObservationOutput {
            revoked: Mutex::new(Some(revoked)),
            publication: Arc::clone(&self.publication),
            request,
        })
        .map_err(|_| {
            ng_gateway_domain::error::NGError::ResourceExhausted("native response owner".into())
        })
    }
}

/// Destroy transformed bytes before either of their original owners can retire.
struct WorkbookBacking {
    bytes: RequestInput<Vec<u8>>,
    _publication: Arc<dyn ObservationPublication>,
}
impl AsRef<[u8]> for WorkbookBacking {
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

impl ObservationBody {
    /// Bind original native transport ownership before any middleware transforms the body.
    pub(crate) fn into_response(
        self,
        builder: &mut HttpResponseBuilder,
    ) -> Result<HttpResponse, WebError> {
        let request = Output::current().map_err(crate::ingress::input_error)?;
        let owner = self.output_owner(request.clone()).map_err(WebError::from)?;
        let body = BoxBody::try_new(self, owner.allocation_budget())
            .map_err(|_| WebError::ServiceUnavailable)?;
        let mut response = builder
            .message_body(body)
            .map_err(|error| WebError::InternalError(error.to_string()))?;
        response.head_mut().output_owner = Some(owner.clone());
        response.extensions_mut().insert(ObservationOutputBinding {
            request,
            response: owner,
        });
        Ok(response)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ingress::owner::{Direction, Origin, Owner};
    use ng_gateway_domain::{
        error::{NGError, NGResult},
        ports::capability::CapabilityPublication,
    };
    use ng_gateway_native::budget::HostBudgetProvider;
    use ng_gateway_runtime::{
        admission::ByteBudget,
        cancellation::Authority,
        execution::{RuntimeContext, RuntimeOwner},
    };
    use ng_gateway_sdk::{
        admission::{ByteBudget as SdkBudget, ByteLease},
        cancellation::Authority as SdkAuthority,
        capability::{Context as ObservationContext, ResponseReservation},
    };
    use std::{
        future::poll_fn,
        sync::atomic::{AtomicBool, Ordering},
        time::{Duration, Instant},
    };
    use tokio::sync::{OwnedSemaphorePermit, Semaphore};

    struct Reservation {
        budget: SdkBudget,
        _count: OwnedSemaphorePermit,
    }
    impl ResponseReservation for Reservation {
        fn response_limit(&self) -> usize {
            256 * 1024
        }
        fn allocation_budget(&self) -> &SdkBudget {
            &self.budget
        }
        fn reserve_response(
            &self,
            size: usize,
        ) -> Result<ByteLease, ng_gateway_error::capability::CapabilityError> {
            self.budget.reserve(size).ok_or(
                ng_gateway_error::capability::CapabilityError::ResourceExhausted {
                    resource: "body fixture",
                },
            )
        }
    }
    struct Publication {
        context: ObservationContext,
        original: ByteBudget,
        allowed: Arc<AtomicBool>,
    }
    #[async_trait::async_trait]
    impl ObservationPublication for Publication {
        /// This parsing-only fixture has no host executor and refuses native submission.
        fn spawn_blocking(
            self: Arc<Self>,
            _work: ng_gateway_runtime::admission::blocking::BlockingWork,
        ) -> ng_gateway_domain::error::NGResult<
            ng_gateway_runtime::admission::future::AdmittedFuture<
                'static,
                ng_gateway_domain::error::NGResult<()>,
            >,
        > {
            Err(ng_gateway_domain::error::NGError::ServiceUnavailable)
        }

        fn context(&self) -> &ObservationContext {
            &self.context
        }
        fn host_budget(&self) -> &ByteBudget {
            &self.original
        }
        fn check(&self) -> NGResult<()> {
            self.context.check()?;
            if !self.allowed.load(Ordering::Acquire) {
                return Err(NGError::ServiceUnavailable);
            }
            Ok(())
        }
        async fn verify(&self) -> NGResult<()> {
            self.check()
        }
        fn revoked(
            self: Arc<Self>,
        ) -> ng_gateway_domain::error::NGResult<
            ng_gateway_runtime::admission::future::AdmittedFuture<'static, ()>,
        > {
            let budget = self.host_budget().clone();
            ng_gateway_runtime::admission::future::AdmittedFuture::new(
                &budget,
                move || async move {
                    self.context().cancellation().cancelled().await;
                },
            )
            .ok_or_else(|| {
                ng_gateway_domain::error::NGError::ResourceExhausted(
                    "publication revocation future".into(),
                )
            })
        }
    }
    impl CapabilityPublication for Publication {
        fn configuration_revision(&self) -> u64 {
            1
        }
    }
    struct Fixture {
        body: ObservationBody,
        budget: ByteBudget,
        count: Arc<Semaphore>,
        allowed: Arc<AtomicBool>,
    }

    pub(crate) type WorkbookFixture = (
        ObservationResponse,
        ByteBudget,
        Arc<Semaphore>,
        Arc<AtomicBool>,
    );

    /// Pure conversion fixture: real response admission, no host authority or native executor.
    pub(crate) fn workbook_fixture(value: &impl serde::Serialize) -> NGResult<WorkbookFixture> {
        let Fixture {
            body,
            budget,
            count,
            allowed,
        } = Fixture::new()?;
        let publication = Arc::clone(&body.publication);
        drop(body);
        let reply = publication.context().respond(value)?;
        let response = ObservationResponse::new(reply, publication)?;
        Ok((response, budget, count, allowed))
    }
    impl Fixture {
        /// Construct the body together with its real accounting and revocation controls.
        fn new() -> NGResult<Self> {
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(512 * 1024).expect("test quota total"))
                    .expect("test budget admission")
            };
            let count = Arc::new(Semaphore::new(1));
            let permit = Arc::clone(&count)
                .try_acquire_owned()
                .map_err(|_| NGError::ServiceUnavailable)?;
            let allowed = Arc::new(AtomicBool::new(true));
            let sdk_budget = HostBudgetProvider::retained_sdk(&budget)?;
            let context = ObservationContext::new(
                Instant::now() + Duration::from_secs(30),
                SdkAuthority::new(sdk_budget.clone()).map_err(|_| {
                    NGError::ResourceExhausted("capability cancellation storage".into())
                })?,
                Arc::new(Reservation {
                    budget: sdk_budget,
                    _count: permit,
                }),
            )?;
            let reply = context.respond(&"x".repeat(128 * 1024))?;
            let result = CapabilityResult::new(
                reply,
                Arc::new(Publication {
                    context,
                    original: budget.clone(),
                    allowed: Arc::clone(&allowed),
                }),
            )?;
            Ok(Self {
                body: ObservationBody::from(result),
                budget,
                count,
                allowed,
            })
        }
    }

    /// A yielded Bytes slice retains the entire actual admitted backing after the body is dropped.
    #[tokio::test]
    async fn yielded_body_alias_keeps_original_credit_until_its_actual_release(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Fixture {
            mut body,
            budget,
            count,
            allowed: _,
        } = Fixture::new()?;
        let chunk = poll_fn(|cx| Pin::new(&mut body).poll_next(cx))
            .await
            .ok_or("first body chunk missing")??;
        assert_eq!(chunk.len(), 64 * 1024);
        let held = budget.used_bytes();
        assert!(held > chunk.len());
        drop(body);
        assert_eq!(budget.used_bytes(), held);
        assert_eq!(count.available_permits(), 0);
        drop(chunk);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(count.available_permits(), 1);
        Ok(())
    }

    /// Every HTTP body poll checks the captured authority instead of trusting native completion.
    #[tokio::test]
    async fn revoked_publication_stops_the_next_chunk_without_releasing_an_earlier_alias(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Fixture {
            mut body,
            budget,
            count,
            allowed,
        } = Fixture::new()?;
        let first = poll_fn(|cx| Pin::new(&mut body).poll_next(cx))
            .await
            .ok_or("first body chunk missing")??;
        allowed.store(false, Ordering::Release);
        let denied = poll_fn(|cx| Pin::new(&mut body).poll_next(cx))
            .await
            .ok_or("authority refusal missing")?;
        assert!(denied.is_err());
        assert!(poll_fn(|cx| Pin::new(&mut body).poll_next(cx))
            .await
            .is_none());
        drop(body);
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        assert_eq!(count.available_permits(), 0);
        drop(first);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(count.available_permits(), 1);
        Ok(())
    }

    /// Native output keeps the exact HTTP arrival and the producing capability backing.
    #[test]
    fn admitted_response_body_keeps_revocation_and_late_backing_ownership(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let request_budget = ByteBudget::try_new(512 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            request_budget.clone(),
        )?
        .into();
        let process = Authority::new(request_budget.clone())?;
        let transport = Owner::new(execution, process.into(), 1, 1)?;
        let arrival = Owner::arrive(&transport, Instant::now())?;
        let request = Origin::output(&arrival, Direction::Output)?;
        let unrelated = Origin::output(&arrival, Direction::Output)?;
        drop(arrival);
        runtime.block_on(async {
            let Fixture {
                body,
                budget,
                count,
                allowed,
            } = Fixture::new()?;
            let mut response = request
                .clone()
                .sync_scope(|| body.into_response(&mut HttpResponse::Ok()))?;
            let binding = response
                .extensions_mut()
                .remove::<ObservationOutputBinding>()
                .ok_or("missing observation output binding")?;
            let output = response
                .head()
                .output_owner
                .as_ref()
                .ok_or("missing output")?;
            assert!(binding.matches(&request, output));
            assert!(!binding.matches(&unrelated, output));
            assert!(output.allocation_budget().is_same_domain(&budget));
            assert!(!output.allocation_budget().is_same_domain(&request_budget));
            drop(binding);
            drop(request);
            drop(unrelated);
            assert!(matches!(
                Owner::arrive(&transport, Instant::now()),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
            ));
            let (head, mut body) = response.into_parts();
            let first = poll_fn(|cx| Pin::new(&mut body).poll_next(cx))
                .await
                .ok_or("response chunk missing")??;
            assert_eq!(first.len(), 64 * 1024);
            allowed.store(false, Ordering::Release);
            let refused = poll_fn(|cx| Pin::new(&mut body).poll_next(cx))
                .await
                .ok_or("response publication refusal missing")?;
            assert!(refused.is_err());
            drop(body);
            drop(head);
            drop(Owner::arrive(&transport, Instant::now())?);
            assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
            assert_eq!(count.available_permits(), 0);
            drop(first);
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
            assert_eq!(count.available_permits(), 1);
            Ok(())
        })
    }
}
