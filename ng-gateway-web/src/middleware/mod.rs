pub(crate) mod auth;
pub(crate) mod authorization;
pub(crate) mod cors;

use actix_web::{dev::Payload, Error, FromRequest, HttpMessage, HttpRequest};
use futures::future::{ready, Ready};
use ng_gateway_models::authentication::AuthenticatedPrincipal;

#[derive(Debug, Clone, Default)]
pub struct RequestContext {
    pub principal: Option<AuthenticatedPrincipal>,
}

impl FromRequest for RequestContext {
    type Error = Error;
    type Future = Ready<Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        let mut ctx = RequestContext::default();
        if let Some(grant) = req.extensions().get::<AuthenticatedPrincipal>().cloned() {
            ctx.principal = Some(grant);
        }
        ready(Ok(ctx))
    }
}
