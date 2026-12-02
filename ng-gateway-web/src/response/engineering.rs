//! The Web transport consumes an engineering output without releasing original admission.

use super::{
    error::{output_failure, WebError},
    WebResponse,
};
use actix_web::{body::BoxBody, HttpRequest, HttpResponse, Responder, ResponseError};
use ng_gateway_domain::ports::engineering::EngineeringOutput;
use serde::Serialize;

/// Own the domain page until the admitted response bytes have an Actix body owner.
pub(crate) struct EngineeringResponse<T>(pub(crate) EngineeringOutput<T>);

/// Serialize only inside the final request responder's original output scope.
impl<T: Serialize> Responder for EngineeringResponse<T> {
    type Body = BoxBody;
    fn respond_to(self, _: &HttpRequest) -> HttpResponse<Self::Body> {
        let encoded = self.0.encode_json(&WebResponse::ok(&self.0.page));
        let bytes = match encoded {
            Ok(bytes) => bytes,
            Err(error) => return ResponseError::error_response(&WebError::from(error)),
        };
        let owner = bytes.owner().clone();
        match self.0.into_body(bytes) {
            Ok(bytes) => {
                let mut response = HttpResponse::Ok()
                    .insert_header(("Cache-Control", "no-store"))
                    .content_type("application/json")
                    .body(bytes);
                response.head_mut().output_owner = Some(owner);
                response
            }
            Err(error) => {
                if let Err(error) = owner.check_output() {
                    output_failure(error)
                } else {
                    ResponseError::error_response(&WebError::from(error))
                }
            }
        }
    }
}
