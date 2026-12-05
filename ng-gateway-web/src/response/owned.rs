//! Final HTTP adapters retain original typed storage through native body aliases.

use super::{error::output_failure, WebResult};
use actix_web::{
    body::{BoxBody, MessageBody},
    HttpRequest, HttpResponse, Responder, ResponseError,
};
use ng_gateway_domain::web::input::{InputParts, InputRetention, RequestInput};
use ng_gateway_runtime::admission::{
    blocking::BlockingWork,
    future::AdmittedFuture,
    output::{Output, OutputOwner},
    ByteBudget,
};
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    task::Context,
};

/// Native transport retains both the original HTTP fence and any producing publication.
struct RetainedOutput {
    http: Output,
    producing: Option<Output>,
    retained: InputRetention,
}

impl Debug for RetainedOutput {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        output
            .debug_struct("RetainedHttpOutput")
            .finish_non_exhaustive()
    }
}

impl OutputOwner for RetainedOutput {
    fn check_output(&self) -> StdResult<()> {
        self.retained.origin().check()?;
        self.http.check_output()?;
        if let Some(producing) = &self.producing {
            producing.check_output()?;
        }
        Ok(())
    }
    fn poll_output(&self, context: &mut Context<'_>) -> StdResult<()> {
        self.check_output()?;
        self.http.poll_output(context)?;
        if let Some(producing) = &self.producing {
            producing.poll_output(context)?;
        }
        Ok(())
    }
    fn allocation_budget(&self) -> &ByteBudget {
        self.http.allocation_budget()
    }
    fn spawn_blocking(
        &self,
        work: BlockingWork,
    ) -> StdResult<AdmittedFuture<'static, StdResult<()>>> {
        self.check_output()?;
        self.producing
            .as_ref()
            .unwrap_or(&self.http)
            .spawn_blocking(work)
    }
    fn cancel_output(&self) {
        self.http.cancel_output();
        if let Some(producing) = &self.producing {
            producing.cancel_output();
        }
    }
}

/// Erase only after original-domain concrete body storage has been admitted.
fn finish<B: MessageBody + 'static>(response: HttpResponse<B>, owner: Output) -> HttpResponse {
    let (mut response, body) = response.into_parts();
    match BoxBody::try_new(body, owner.allocation_budget()) {
        Ok(body) => {
            response.head_mut().output_owner = Some(owner);
            response.set_body(body)
        }
        Err(_) => output_failure(StdErrorKind::OutOfMemory.into()),
    }
}

/// Keep the original request ownership through Actix finalization.
pub(crate) struct RetainedResponse<T>(pub(super) RequestInput<WebResult<T>>);

impl<T> Responder for RetainedResponse<T>
where
    T: Responder,
    T::Body: 'static,
{
    type Body = BoxBody;

    fn respond_to(self, request: &HttpRequest) -> HttpResponse<Self::Body> {
        let InputParts { retention, value } = self.0.into_parts();
        let render = retention.origin().output_owner().and_then(|http| {
            Output::new(RetainedOutput {
                http,
                producing: None,
                retained: retention.clone(),
            })
        });
        let render = match render {
            Ok(render) => render,
            Err(error) => {
                drop(value);
                return output_failure(error);
            }
        };
        let mut response = render.clone().sync_scope(|| match value {
            Ok(value) => value.respond_to(request).map_into_left_body::<BoxBody>(),
            Err(error) => error.error_response().map_into_right_body::<T::Body>(),
        });
        let producing = response.head().output_owner.clone();
        let owner = match producing {
            Some(producing) if !producing.ptr_eq(&render) => {
                if !producing
                    .allocation_budget()
                    .is_same_domain(render.allocation_budget())
                {
                    drop(response);
                    return output_failure(StdErrorKind::InvalidInput.into());
                }
                match Output::new(RetainedOutput {
                    http: render,
                    producing: Some(producing),
                    retained: retention,
                }) {
                    Ok(owner) => owner,
                    Err(error) => {
                        drop(response);
                        return output_failure(error);
                    }
                }
            }
            _ => render,
        };
        response.head_mut().output_owner = Some(owner.clone());
        finish(response, owner)
    }
}
