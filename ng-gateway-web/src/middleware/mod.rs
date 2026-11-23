pub(crate) mod auth;
pub(crate) mod authorization;
pub(crate) mod cors;

use crate::ingress::RequestArrival;
use actix_web::{dev::Payload, Error, FromRequest, HttpMessage, HttpRequest};
use ng_gateway_models::authentication::AuthenticatedPrincipal;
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
            return ready(Err(actix_web::error::ErrorServiceUnavailable(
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
