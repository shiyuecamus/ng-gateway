pub(crate) mod auth;
pub(crate) mod authorization;
pub(crate) mod cors;

use crate::ingress::RequestArrival;
use actix_web::{dev::Payload, error, Error, FromRequest, HttpMessage, HttpRequest};
use ng_gateway_domain::authentication::AuthenticatedPrincipal;
use std::{
    future::{ready, Ready},
    time::Instant,
};

#[derive(Debug, Clone)]
pub struct RequestContext {
    pub principal: Option<AuthenticatedPrincipal>,
    pub received_at: Instant,
}

impl FromRequest for RequestContext {
    type Error = Error;
    type Future = Ready<Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        let extensions = req.extensions();
        let Some(arrival) = extensions.get::<RequestArrival>() else {
            return ready(Err(error::ErrorServiceUnavailable(
                "Original API request witness is unavailable",
            )));
        };
        ready(Ok(Self {
            principal: extensions.get::<AuthenticatedPrincipal>().cloned(),
            received_at: arrival.received_at,
        }))
    }
}

pub(crate) mod lifecycle;
pub(crate) mod worker_readiness;
