mod forest;
pub(super) mod receiver;

use super::role::{receiver as role_receiver, RoleReads};
use crate::{
    ingress::RequestArrival,
    middleware::RequestContext,
    rbac::{authenticated, has_any_role},
    response::{error::WebError, WebResult},
};
use actix_web::{http::Method, web};
use forest::MenuResponse;
use ng_gateway_domain::{
    domain::menu::MenuInfo,
    enums::common::Status,
    error::{rbac::RBACError, storage::StorageError},
    lifecycle::ApplicationReadiness,
    ports::{
        menu::{MenuReader, MenuSelection},
        role::RoleSelection,
    },
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_runtime::allocation::Shared;
use std::sync::Arc;
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/menu";

/// The installed menu reader and the process readiness it serves.
pub(crate) struct MenuReads {
    repository: Arc<dyn MenuReader>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl MenuReads {
    /// Bind the menu service to the repository and readiness of the same application.
    pub(crate) fn new(
        repository: Arc<dyn MenuReader>,
        readiness: Shared<dyn ApplicationReadiness>,
    ) -> Self {
        Self {
            repository,
            readiness,
        }
    }

    async fn receive(
        &self,
        selection: MenuSelection,
        input: RequestInput<()>,
    ) -> RequestInput<WebResult<Vec<MenuInfo>>> {
        if !self.readiness.is_ready() {
            return input.map(|()| Err(StorageError::StorageUnavailable.into()));
        }
        let mut response = None;
        let outcome = self
            .repository
            .read(selection, input.storage_credit(), &mut |snapshot| {
                response = Some(receiver::receive_records(snapshot, input.context()));
            })
            .await;
        match outcome {
            Err(error) => input.map(|()| Err(receiver::failure(error))),
            Ok(()) => response
                .unwrap_or_else(|| input.map(|()| Err(StorageError::StorageUnavailable.into()))),
        }
    }
}

/// Configure menu routes
///
/// # Description
/// Registers all menu management endpoints with the Actix web service
///
/// # Routes
/// - GET `/all`: Retrieve all enabled menu trees
/// - GET `/accessable`: Retrieve authorized menu trees for the current user
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route(
        "/all",
        web::get().to(crate::response::handler::RetainedHandler(all_tree)),
    )
    .route(
        "/accessable",
        web::get().to(crate::response::handler::RetainedHandler(accessable_tree)),
    );
}

/// Initialize RBAC rules for menu module
///
/// # Description
/// Sets up role-based access control rules for the menu management endpoints
///
/// # Parameters
/// - `router_prefix`: Base URL prefix for all routes
/// - `perm_checker`: Permission checker instance for registering rules
///
/// # Returns
/// - `WebResult<()>`: Success or error result
#[instrument(name = "init-menu-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
) -> WebResult<(), RBACError> {
    info!("Initializing menu module RBAC rules...");

    let rules: Vec<(Method, String, Box<dyn PermRule>)> = vec![
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/accessable"),
            Box::new(authenticated()),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/all"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
    ];

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("Menu module RBAC rules initialized successfully");
    Ok(())
}

/// Retrieve all menu tree excluding specific paths
///
/// # Description
/// Decodes every enabled row, then excludes missing paths and paths containing `tenant-package`.
async fn all_tree(
    arrival: RequestArrival,
    reads: web::Data<MenuReads>,
) -> WebResult<RequestInput<WebResult<MenuResponse>>> {
    let input = arrival.fixed(())?;
    let rows = reads
        .receive(MenuSelection::WithStatus(Status::Enabled), input)
        .await;
    Ok(receiver::render_all(rows))
}

/// Retrieve authorized menu tree for current user
///
/// # Description
/// Returns menu tree based on user's permissions and roles
async fn accessable_tree(
    ctx: RequestContext,
    arrival: RequestArrival,
    reads: web::Data<MenuReads>,
    role_reads: web::Data<RoleReads>,
) -> WebResult<RequestInput<WebResult<MenuResponse>>> {
    let principal = ctx.principal.ok_or(WebError::Unauthorized)?;
    let input = arrival.fixed(())?;
    let roles = role_reads
        .receive(
            input.map(|()| RoleSelection::Assigned(principal.user_id)),
            role_receiver::receive_records,
        )
        .await;
    let roles = match roles.transpose() {
        Ok(value) => value,
        Err(error) => return Ok(error.map(Err)),
    };
    let ids = match role_receiver::role_ids(roles).transpose() {
        Ok(value) => value,
        Err(error) => return Ok(error.map(Err)),
    };
    let parts = ids.into_parts();
    // Even empty IDs execute the original Menu query; native argument copies have
    // their own original-domain receipt rather than borrowing this waiter's life.
    let rows = reads
        .receive(
            MenuSelection::Assigned {
                roles: parts.value,
                status: Status::Enabled,
            },
            parts.retention.wrap(()),
        )
        .await;
    Ok(receiver::render_accessible(rows))
}

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/menu/menu/mod.rs"]
mod receiving_tests;
