//! Registered endpoint rules evaluate the same immutable-user authority as controls.
use ng_gateway_error::{rbac::RBACError, NGResult};
use ng_gateway_models::{
    authentication::Permission,
    enums::common::{EntityType, Operation},
    rbac::{AuthorizationContext, BasePermRule},
};
use std::{future::Future, pin::Pin};

type PermCheckFn = dyn Fn(
        &str,
        &str,
        AuthorizationContext,
    ) -> Pin<Box<dyn Future<Output = NGResult<bool, RBACError>> + Send>>
    + Send
    + Sync;

/// Explicitly permit a verified principal on an account-local endpoint.
pub fn authenticated() -> BasePermRule<Box<PermCheckFn>> {
    BasePermRule::new(Box::new(|_, _, context: AuthorizationContext| {
        Box::pin(async move {
            Ok(context.principal.user_id > 0 && context.principal.credential_generation > 0)
        }) as Pin<Box<dyn Future<Output = NGResult<bool, RBACError>> + Send>>
    }))
}

/// Require membership in at least one enabled, canonical role.
pub fn has_any_role(roles: &'static [&str]) -> NGResult<BasePermRule<Box<PermCheckFn>>, RBACError> {
    if roles.is_empty() || roles.iter().any(|role| role.trim().is_empty()) {
        return Err(RBACError::InvalidValue("roles must be nonempty".into()));
    }
    Ok(has_permission(Permission::AnyRole(
        roles.iter().map(|role| (*role).to_owned()).collect(),
    )))
}

/// Require the operation in the resource permission namespace.
pub fn has_resource_operation(
    resource: EntityType,
    operation: Operation,
) -> NGResult<BasePermRule<Box<PermCheckFn>>, RBACError> {
    Ok(has_permission(Permission::Resource {
        resource: resource.to_string(),
        operation: operation.to_string(),
    }))
}

/// Require the exact named scope; it cannot alias an API or resource policy.
pub fn has_scope(scope: &'static str) -> NGResult<BasePermRule<Box<PermCheckFn>>, RBACError> {
    if scope.trim().is_empty() {
        return Err(RBACError::InvalidValue("scope must be nonempty".into()));
    }
    Ok(has_permission(Permission::Scope(scope.into())))
}

/// Register an already declared canonical permission without rebuilding its alternatives.
pub fn has_permission(permission: Permission) -> BasePermRule<Box<PermCheckFn>> {
    let check = move |_: &str, _: &str, context: AuthorizationContext| {
        let permission = permission.clone();
        Box::pin(async move {
            context
                .authority
                .authorize(
                    context.principal.user_id,
                    context.principal.credential_generation,
                    &permission,
                )
                .await
                .map(|decision| decision.allowed)
                .map_err(|_| RBACError::Primitive)
        }) as Pin<Box<dyn Future<Output = NGResult<bool, RBACError>> + Send>>
    };
    BasePermRule::new(Box::new(check) as Box<PermCheckFn>)
}
