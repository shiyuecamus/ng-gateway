//! Immutable UI resources prepared before activation and retained by real responses.

use web::ServiceConfig;
pub(crate) mod error;
pub(crate) mod preparation;
mod quota;
mod response;
mod response_quota;
mod snapshot;

use actix_web::{
    web::{self, Data},
    HttpRequest, HttpResponse,
};
use ng_gateway_runtime::admission::ByteLease;
use preparation::UiControl;
use snapshot::Index;
use std::sync::Arc;

/// Both source modes publish exactly one admitted immutable HTTP resource set.
pub(crate) struct UiService {
    index: Arc<Index>,
    control: Arc<UiControl>,
    _lease: ByteLease,
}

pub(crate) fn configure_ui_routes(config: &mut ServiceConfig) {
    config.default_service(web::to(handle));
}

async fn handle(request: HttpRequest, service: Data<UiService>) -> HttpResponse {
    response::serve(&request, &service)
}
