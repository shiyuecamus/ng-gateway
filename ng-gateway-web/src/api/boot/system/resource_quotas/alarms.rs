//! Authorized access to each resource's durable quota alarms.

use super::{app_queue, audit_permission, changes::current_grant};
use crate::{
    ingress::{RequestArrival, RequestJson},
    middleware::RequestContext,
    AppState,
};
use actix_web::web;
use ng_gateway_error::{web::WebError, WebResult};
use ng_gateway_models::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority, Permission},
    constants::SYSTEM_ADMIN_ROLE_CODE,
    domain::resource_alarm::{
        ArchivedAppAlarmPage, QuotaAlarm, QuotaAlarmAction, QuotaAlarmEvent, QuotaAlarmResource,
        QuotaAlarmRule, QuotaAlarmRuleEdit, QuotaAlarmScope, QuotaAlarmView,
    },
    domain::resource_quota::QuotaPublicationGrant,
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::{
    app::AppRepository, get_db_connection, resource_alarm::QuotaAlarmStore,
};
use serde::Deserialize;
use std::sync::Arc;
use uuid::Uuid;

/// Read active alarms, recent history, and actual monitor freshness.
pub(in crate::api::boot::system) const ALARMS: &str = "/alarms";
/// Discover deleted app scopes for the existing read-only alarm views.
pub(in crate::api::boot::system) const ARCHIVED_APPS: &str = "/alarms/archived-apps";
/// Read or edit the original bounded utilization rule set.
pub(in crate::api::boot::system) const RULES: &str = "/alarm-rules";
/// An action always names one extant active alarm.
pub(in crate::api::boot::system) const ACK: &str = "/alarms/{id}/acknowledgements";
/// Read observer facts and authorized manual actions for one alarm.
pub(in crate::api::boot::system) const EVENTS: &str = "/alarms/{id}/events";
/// Read the authorized policy replacement history for one rule.
pub(in crate::api::boot::system) const RULE_EVENTS: &str = "/alarm-rules/{id}/events";

/// The requested alarm domain and, for application alarms, its exact app identity.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::api::boot::system) struct AlarmSelection {
    #[serde(default)]
    resource: QuotaAlarmResource,
    app_id: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::api::boot::system) struct ArchivedAppQuery {
    before_app_id: Option<i32>,
}

impl AlarmSelection {
    fn scope(self) -> WebResult<QuotaAlarmScope> {
        QuotaAlarmScope::new(self.resource, self.app_id)
            .map_err(|_| WebError::BadRequest("Invalid quota alarm scope".into()))
    }
}

fn scoped_permission(scope: QuotaAlarmScope, base: Permission) -> Permission {
    if scope.app_id().is_some() {
        Permission::All(vec![base, app_queue::read_receipt_permission()])
    } else {
        base
    }
}

async fn app_read_grant(
    scope: QuotaAlarmScope,
    authority: &dyn AuthenticationAuthority,
    principal: &AuthenticatedPrincipal,
) -> WebResult<Option<QuotaPublicationGrant>> {
    if scope.app_id().is_some() {
        return current_grant(authority, principal, &app_queue::read_receipt_permission())
            .await
            .map(Some);
    }
    Ok(None)
}

/// Authority for alarm writes, separate from resource configuration and audit.
pub(in crate::api::boot::system) fn manage_permission() -> Permission {
    Permission::Any(vec![
        Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
        Permission::Scope("resource-quota:alarm-manage".into()),
    ])
}

/// Read the archived directory under the same live grant required for scoped details.
pub(in crate::api::boot::system) async fn archived_apps(
    query: web::Query<ArchivedAppQuery>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<ArchivedAppAlarmPage>> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let before = query.into_inner().before_app_id;
    if before.is_some_and(|id| id <= 0) {
        return Err(WebError::BadRequest("Invalid archived app cursor".into()));
    }
    let authority = state.gateway.authentication();
    let grant = current_grant(
        authority.as_ref(),
        &principal,
        &app_queue::read_receipt_permission(),
    )
    .await?;
    let db = get_db_connection().await?;
    let page = QuotaAlarmStore::archived_apps(&db, before).await?;
    grant.check()?;
    Ok(WebResponse::ok(page))
}

/// Acknowledge or silence only after a real current permission check in the owned HTTP work.
pub(in crate::api::boot::system) async fn acknowledge(
    path: web::Path<Uuid>,
    selection: web::Query<AlarmSelection>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
    json: RequestJson<QuotaAlarmAction>,
) -> RequestInput<WebResult<WebResponse<QuotaAlarm>>> {
    let input = json.into_inner();
    let Some(principal) = context.principal else {
        return input.map(|_| Err(WebError::Unauthorized));
    };
    let authority = state.gateway.authentication();
    let id = path.into_inner();
    let scope = match selection.into_inner().scope() {
        Ok(scope) => scope,
        Err(error) => return input.map(|_| Err(error)),
    };
    arrival
        .run_input(input, move |action, _| async move {
            let db = get_db_connection().await?;
            let grant = current_grant(
                authority.as_ref(),
                &principal,
                &scoped_permission(scope, manage_permission()),
            )
            .await?;
            let alarm =
                QuotaAlarmStore::administer(&db, scope, id, action, principal.user_id, || {
                    grant.check()
                })
                .await?;
            grant.check()?;
            Ok(WebResponse::ok(alarm))
        })
        .await
}

/// Read current monitor health and storage; a missing journal remains an error rather than zero alarms.
pub(in crate::api::boot::system) async fn latest(
    context: RequestContext,
    selection: web::Query<AlarmSelection>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<QuotaAlarmView>> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let authority = state.gateway.authentication();
    let scope = selection.into_inner().scope()?;
    let read = app_read_grant(scope, authority.as_ref(), &principal).await?;
    let manage = scoped_permission(scope, manage_permission());
    let audit = scoped_permission(scope, audit_permission());
    let (can_manage, can_audit) = tokio::try_join!(
        authority.authorize(principal.user_id, principal.credential_generation, &manage),
        authority.authorize(principal.user_id, principal.credential_generation, &audit),
    )?;
    let db = get_db_connection().await?;
    let alarms = QuotaAlarmStore::latest(&db, scope).await?;
    let manager = state.gateway.northward_manager();
    let health = if let Some(app_id) = scope.app_id() {
        let live = state
            .gateway
            .northward_app_queue_quota(app_id)
            .map(|sample| (sample.owner_id, sample.configuration_revision));
        QuotaAlarmStore::app_health(&db, app_id, manager.app_quota_alarm_clock(), live).await?
    } else {
        manager.quota_alarm_health(scope.resource())
    };
    let installed = match scope.app_id() {
        Some(app_id) => AppRepository::exists_by_id(app_id).await?,
        None => true,
    };
    if let Some(read) = read {
        read.check()?;
    }
    Ok(WebResponse::ok(QuotaAlarmView {
        alarms,
        health,
        can_manage: installed && can_manage.allowed,
        can_audit: can_audit.allowed,
    }))
}

/// Read the actual rules that the original sampler selects on each evaluation.
pub(in crate::api::boot::system) async fn rules(
    context: RequestContext,
    selection: web::Query<AlarmSelection>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<Vec<QuotaAlarmRule>>> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let scope = selection.into_inner().scope()?;
    let authority = state.gateway.authentication();
    let read = app_read_grant(scope, authority.as_ref(), &principal).await?;
    let db = get_db_connection().await?;
    let rules = QuotaAlarmStore::rules(&db, scope).await?;
    if let Some(read) = read {
        read.check()?;
    }
    Ok(WebResponse::ok(rules))
}

/// Durably replace one exact rule without promising that the monitor has already observed it.
pub(in crate::api::boot::system) async fn edit_rule(
    context: RequestContext,
    selection: web::Query<AlarmSelection>,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
    json: RequestJson<QuotaAlarmRuleEdit>,
) -> RequestInput<WebResult<WebResponse<QuotaAlarmRule>>> {
    let input = json.into_inner();
    let Some(principal) = context.principal else {
        return input.map(|_| Err(WebError::Unauthorized));
    };
    let authority = state.gateway.authentication();
    let scope = match selection.into_inner().scope() {
        Ok(scope) => scope,
        Err(error) => return input.map(|_| Err(error)),
    };
    arrival
        .run_input(input, move |edit, _| async move {
            let db = get_db_connection().await?;
            let grant = current_grant(
                authority.as_ref(),
                &principal,
                &scoped_permission(scope, manage_permission()),
            )
            .await?;
            let rule =
                QuotaAlarmStore::edit_rule(&db, scope, edit, principal.user_id, || grant.check())
                    .await?;
            grant.check()?;
            Ok(WebResponse::ok(rule))
        })
        .await
}

/// Return the exact bounded event fields only after the registered audit rule passed.
pub(in crate::api::boot::system) async fn events(
    path: web::Path<Uuid>,
    context: RequestContext,
    selection: web::Query<AlarmSelection>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<Vec<QuotaAlarmEvent>>> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let scope = selection.into_inner().scope()?;
    let authority = state.gateway.authentication();
    let grant = current_grant(
        authority.as_ref(),
        &principal,
        &scoped_permission(scope, audit_permission()),
    )
    .await?;
    let db = get_db_connection().await?;
    let events = QuotaAlarmStore::events(&db, scope, path.into_inner()).await?;
    grant.check()?;
    Ok(WebResponse::ok(events))
}

/// Return the exact before and after configuration for recent authorized changes to one rule.
pub(in crate::api::boot::system) async fn rule_events(
    path: web::Path<i32>,
    context: RequestContext,
    selection: web::Query<AlarmSelection>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<Vec<QuotaAlarmEvent>>> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let scope = selection.into_inner().scope()?;
    let authority = state.gateway.authentication();
    let grant = current_grant(
        authority.as_ref(),
        &principal,
        &scoped_permission(scope, audit_permission()),
    )
    .await?;
    let db = get_db_connection().await?;
    let events = QuotaAlarmStore::rule_events(&db, scope, path.into_inner()).await?;
    grant.check()?;
    Ok(WebResponse::ok(events))
}
