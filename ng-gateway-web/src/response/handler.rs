//! Map admitted handler outputs at the Actix registration boundary.

use super::{owned::RetainedResponse, WebResult};
use actix_web::{Handler, Responder};
use futures_util::future::{FutureExt, Map};
use ng_gateway_domain::web::input::RequestInput;

/// The two handler response shapes keep their original error admission order.
pub(crate) trait RetainResponse {
    /// The concrete response that Actix can render on the original request owner.
    type Response: Responder;

    /// Transfer the response into the Web transport without opening another owner.
    fn retain_response(self) -> Self::Response;
}

impl<T> RetainResponse for RequestInput<WebResult<T>>
where
    T: Responder,
    T::Body: 'static,
{
    type Response = RetainedResponse<T>;

    fn retain_response(self) -> Self::Response {
        RetainedResponse(self)
    }
}

impl<T> RetainResponse for WebResult<RequestInput<WebResult<T>>>
where
    T: Responder,
    T::Body: 'static,
{
    type Response = WebResult<RetainedResponse<T>>;

    fn retain_response(self) -> Self::Response {
        self.map(RetainedResponse)
    }
}

/// Preserve Actix's original extractor while taking ownership of the admitted response.
#[derive(Clone)]
pub(crate) struct RetainedHandler<H>(pub(crate) H);

impl<H, Args> Handler<Args> for RetainedHandler<H>
where
    H: Handler<Args>,
    H::Output: RetainResponse,
{
    type Output = <H::Output as RetainResponse>::Response;
    type Future = Map<H::Future, fn(H::Output) -> Self::Output>;

    fn call(&self, args: Args) -> Self::Future {
        self.0.call(args).map(H::Output::retain_response)
    }
}
