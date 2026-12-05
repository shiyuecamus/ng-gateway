use crate::{
    api::boot::system::resource_quotas::alarms,
    extractors::ValidatedJson,
    ingress::{input_error, RequestArrival, RequestJson},
    rbac::{has_any_role, has_permission, has_scope},
    response::{
        error::{self as response_error, WebError},
        handler, WebResponse, WebResult,
    },
    ManagementServices,
};
use actix_web::{
    body::{BodyStream, BoxBody},
    http::{header, Method, StatusCode},
    web::{self, ServiceConfig},
    HttpRequest, HttpResponse, Responder,
};
use chrono::Utc;
use futures_util::stream as futures_util_stream;
use log_files::LogDirScan;
use ng_gateway_common::{
    log::{cleanup, control},
    settings::control as settings_control,
};
use ng_gateway_contracts::management::{
    lifecycle::{LifecycleView, TaskView},
    system_logs::{
        LogFileView, SystemLogCleanupRequest, SystemLogCleanupView, SystemLogDownloadRequest,
        SystemLogsRequest, SystemLogsView,
    },
};
use ng_gateway_domain::{
    domain::system_settings::{
        ApplySystemSettingsResult, CollectorSettingsView, EventLimitsView, GlobalLogLevelView,
        IngressLimitsView, LoggingCleanupSettingsView, LoggingControlSettingsView,
        LoggingOutputSettingsView, NorthwardSettingsView, PatchCollectorSettingsRequest,
        PatchLoggingCleanupSettingsRequest, PatchLoggingControlSettingsRequest,
        PatchLoggingOutputSettingsRequest, PatchNorthwardSettingsRequest,
        PatchSouthwardSettingsRequest, SetGlobalLogLevelRequest, SouthwardSettingsView,
        SystemSettingsOverviewView, TtlRange,
    },
    error::{rbac::RBACError, NGError, NGResult},
    lifecycle::{ApplicationReadiness, ProcessInspectionSource},
    ports::logging::HostLogging,
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    settings::Settings,
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_runtime::{
    admission::{
        blocking::{BlockingResult, BlockingWork},
        output::{Buffer, Output},
        ByteLease,
    },
    allocation::Shared,
};
use ng_gateway_utils::{log_files, zip_stream};
use std::{
    alloc::Layout,
    ffi::OsStr,
    fmt::Arguments,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    mem,
    path::{Path, PathBuf},
    str as std_str,
    sync::{Arc, LazyLock},
};
use tokio::sync::Mutex;
use web::Data;
use zip_stream::ZipReceiver;

use tracing::instrument;

pub(super) const ROUTER_PREFIX: &str = "/system";

pub(crate) mod resource_quotas;

/// The original settings and readiness shared by the system routes.
pub(crate) struct SettingsRead {
    settings: Settings,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl SettingsRead {
    /// Retain the same running settings and configuration path for readback.
    pub(crate) fn new(settings: &Settings, readiness: Shared<dyn ApplicationReadiness>) -> Self {
        Self {
            settings: settings.clone(),
            readiness,
        }
    }

    fn current(&self) -> WebResult<&Settings> {
        if self.readiness.is_ready() {
            Ok(&self.settings)
        } else {
            Err(NGError::ServiceUnavailable.into())
        }
    }
}

/// Observe readiness before accessing the original installed host logger.
pub(crate) struct LoggingAccess {
    host: Arc<dyn HostLogging>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl LoggingAccess {
    pub(crate) fn new(
        host: Arc<dyn HostLogging>,
        readiness: Shared<dyn ApplicationReadiness>,
    ) -> Self {
        Self { host, readiness }
    }

    fn current(&self) -> WebResult<&Arc<dyn HostLogging>> {
        if self.readiness.is_ready() {
            Ok(&self.host)
        } else {
            Err(NGError::ServiceUnavailable.into())
        }
    }
}

#[cfg(test)]
mod settings_read_tests {
    use super::{ApplicationReadiness, Settings, SettingsRead, Shared, WebError};
    use ng_gateway_runtime::admission::ByteBudget;
    use std::{
        error::Error,
        ptr,
        sync::atomic::{AtomicBool, Ordering},
    };

    struct Readiness(AtomicBool);

    impl ApplicationReadiness for Readiness {
        fn is_ready(&self) -> bool {
            self.0.load(Ordering::Acquire)
        }
    }

    #[test]
    fn settings_read_tracks_readiness() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let settings = Settings::from_toml(directory.path().join("gateway.toml"), "")?;
        let budget = ByteBudget::try_new(4096)?;
        let ready = Shared::try_new(&budget, || Readiness(AtomicBool::new(false)))?;
        let source = SettingsRead::new(
            &settings,
            ready
                .clone()
                .map(|value| value as &dyn ApplicationReadiness),
        );
        assert!(matches!(
            source.current(),
            Err(WebError::ServiceUnavailable)
        ));
        ready.0.store(true, Ordering::Release);
        assert!(ptr::eq(
            source.current()?.config_path(),
            settings.config_path()
        ));
        ready.0.store(false, Ordering::Release);
        assert!(matches!(
            source.current(),
            Err(WebError::ServiceUnavailable)
        ));
        Ok(())
    }
}

/// Serialize system settings PATCH operations without blocking unrelated requests.
///
/// # Why this exists
/// Previously, PATCH handlers used the global `NGAppContext` write lock to serialize apply+persist.
/// If a PATCH performs blocking I/O (e.g. config file persistence), the write lock can stall *all*
/// other API requests that need a read lock, causing the UI to appear “fully stuck”.
///
/// This mutex keeps the "only one PATCH at a time" guarantee while allowing other APIs to keep
/// serving (they only need a read lock on the global context).
static SYSTEM_SETTINGS_PATCH_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Snapshot the original settings and run real synchronous persistence under its native owner.
async fn persist_patch<T: Send + 'static>(
    settings_read: &SettingsRead,
    arrival: &RequestArrival,
    context: &RequestInput<()>,
    request: T,
    apply: fn(&Settings, T) -> NGResult<ApplySystemSettingsResult>,
) -> WebResult<(Settings, ApplySystemSettingsResult)> {
    let settings = settings_read.current()?.clone();
    let native_settings = settings.clone();
    let result = arrival
        .blocking(context.context(), request, move |request| {
            apply(&native_settings, request)
                .map_err(|error| WebError::InternalError(error.to_string()))
        })
        .await?;
    Ok((settings, result))
}

pub(super) fn quota_mount_path(router_prefix: &str) -> String {
    format!("{router_prefix}{ROUTER_PREFIX}{}", resource_quotas::PATH)
}

pub(super) fn configure_quota_routes(cfg: &mut ServiceConfig) {
    cfg.route(
        "",
        web::get().to(handler::RetainedHandler(resource_quotas::snapshot)),
    );
    resource_quotas::configure_policy_routes(cfg);
    cfg.route(alarms::ALARMS, web::get().to(alarms::latest));
    cfg.route(alarms::RULES, web::get().to(alarms::rules));
    cfg.route(
        alarms::RULES,
        web::put().to(handler::RetainedHandler(alarms::edit_rule)),
    );
    cfg.route(
        alarms::ACK,
        web::post().to(handler::RetainedHandler(alarms::acknowledge)),
    );
    cfg.route(alarms::EVENTS, web::get().to(alarms::events));
    cfg.route(alarms::RULE_EVENTS, web::get().to(alarms::rule_events));
}

pub(crate) fn configure_routes(cfg: &mut ServiceConfig) {
    cfg.route(
        "/lifecycle",
        web::get().to(handler::RetainedHandler(lifecycle_status)),
    );
    cfg.service(
        web::scope("/settings")
            .route("", web::get().to(get_system_settings_overview))
            .route("/collector", web::get().to(get_collector_settings))
            .route(
                "/collector",
                web::patch().to(handler::RetainedHandler(patch_collector_settings)),
            )
            .route("/northward", web::get().to(get_northward_settings))
            .route(
                "/northward",
                web::patch().to(handler::RetainedHandler(patch_northward_settings)),
            )
            .route("/southward", web::get().to(get_southward_settings))
            .route(
                "/southward",
                web::patch().to(handler::RetainedHandler(patch_southward_settings)),
            )
            .route("/logging_runtime", web::get().to(get_logging_runtime))
            .route(
                "/logging_runtime",
                web::patch().to(handler::RetainedHandler(patch_logging_runtime)),
            )
            .route(
                "/logging_control",
                web::get().to(get_logging_control_settings),
            )
            .route(
                "/logging_control",
                web::patch().to(handler::RetainedHandler(patch_logging_control_settings)),
            )
            .route(
                "/logging_output",
                web::get().to(get_logging_output_settings),
            )
            .route(
                "/logging_output",
                web::patch().to(handler::RetainedHandler(patch_logging_output_settings)),
            )
            .route(
                "/logging_cleanup",
                web::get().to(get_logging_cleanup_settings),
            )
            .route(
                "/logging_cleanup",
                web::patch().to(handler::RetainedHandler(patch_logging_cleanup_settings)),
            )
            .route(
                "/logging_files",
                web::get().to(handler::RetainedHandler(list_log_files)),
            )
            .route(
                "/logging_files/download",
                web::post().to(handler::RetainedHandler(download_log_files)),
            )
            .route(
                "/logging_files/cleanup",
                web::post().to(handler::RetainedHandler(cleanup_log_files)),
            )
            .route("/metrics", web::get().to(not_implemented))
            .route("/metrics", web::patch().to(not_implemented)),
    );
}

#[instrument(name = "init-system-settings-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
) -> NGResult<(), RBACError> {
    let quota_prefix = quota_mount_path(router_prefix);
    let rules: [(Method, String, Box<dyn PermRule>); 28] = [
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/lifecycle"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("resource-quota:read")?),
        ),
        (
            Method::GET,
            format!("{quota_prefix}{}", alarms::ALARMS),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("resource-quota:read")?),
        ),
        (
            Method::GET,
            format!("{quota_prefix}{}", alarms::RULES),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("resource-quota:read")?),
        ),
        (
            Method::PUT,
            format!("{quota_prefix}{}", alarms::RULES),
            Box::new(has_permission(alarms::manage_permission())),
        ),
        (
            Method::POST,
            format!("{quota_prefix}{}", alarms::ACK),
            Box::new(has_permission(alarms::manage_permission())),
        ),
        (
            Method::GET,
            format!("{quota_prefix}{}", alarms::EVENTS),
            Box::new(has_permission(resource_quotas::audit_permission())),
        ),
        (
            Method::GET,
            format!("{quota_prefix}{}", alarms::RULE_EVENTS),
            Box::new(has_permission(resource_quotas::audit_permission())),
        ),
        (
            Method::GET,
            quota_prefix.clone(),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("resource-quota:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/collector"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::PATCH,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/collector"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/northward"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::PATCH,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/northward"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/southward"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::PATCH,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/southward"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/logging_runtime"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::PATCH,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/logging_runtime"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/logging_control"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::PATCH,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/logging_control"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/logging_output"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::PATCH,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/logging_output"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/logging_cleanup"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::PATCH,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/logging_cleanup"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/logging_files"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/logging_files/download"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/logging_files/cleanup"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/metrics"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::PATCH,
            format!("{router_prefix}{ROUTER_PREFIX}/settings/metrics"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/settings"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("system:settings")?),
        ),
    ];

    resource_quotas::register_policy_permissions(&quota_prefix, perm_checker).await?;
    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    Ok(())
}

async fn lifecycle_status(
    request: HttpRequest,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<LifecycleView>>>> {
    let input = arrival.fixed(())?;
    let owner = request
        .app_data::<Shared<dyn ProcessInspectionSource>>()
        .ok_or(WebError::ServiceUnavailable)?;
    let limit = owner.task_limit();
    let mut view = LifecycleView::from(owner.inspect());
    let bytes = Layout::array::<TaskView>(limit)
        .map_err(|_| WebError::TooManyRequests)?
        .size();
    input
        .storage_credit()
        .grow(bytes)
        .map_err(|_| WebError::TooManyRequests)?;
    view.tasks
        .try_reserve_exact(limit)
        .map_err(|_| WebError::TooManyRequests)?;
    owner.visit_tasks(&mut |spec, exit| view.tasks.push((spec, exit).into()))?;
    Ok(input.map(|()| Ok(WebResponse::ok(view))))
}

#[instrument(name = "get-system-settings-overview", skip_all)]
async fn get_system_settings_overview(
    state: Data<ManagementServices>,
    settings_read: Data<SettingsRead>,
    logging_access: Data<LoggingAccess>,
) -> WebResult<WebResponse<SystemSettingsOverviewView>> {
    let settings = settings_read.current()?;
    let logger = logging_access.current()?;

    let collector = settings_control::build_collector_view(settings)?;
    let events = EventLimitsView::try_from(&state.runtime_quotas.northward_events_quota())?;
    let northward = settings_control::build_northward_view(
        settings,
        events,
        state.runtime_quotas.northward_event_queue_quota().limit.0,
    )?;
    let retained =
        IngressLimitsView::try_from(&state.runtime_quotas.southward_retained_state_quota())?;
    let southward = settings_control::build_southward_view(settings, retained)?;
    let logging_output = settings_control::build_logging_output_view(settings)?;
    let logging_cleanup = settings_control::build_logging_cleanup_view(settings)?;

    let baseline = logger.baseline();
    let rt = control::global().ok_or(WebError::InternalError(
        "Log control runtime is not initialized".to_string(),
    ))?;
    let effective = rt.overrides().effective_global_level();
    let s = rt.settings();
    let logging_runtime = GlobalLogLevelView {
        baseline,
        effective,
        override_ttl: TtlRange {
            min_ms: s.override_min_ttl_ms,
            max_ms: s.override_max_ttl_ms,
            default_ms: s.override_default_ttl_ms,
        },
    };
    let logging_control =
        settings_control::build_logging_control_view(settings, s).map_err(|e| {
            WebError::InternalError(format!("Failed to build logging_control view: {e}"))
        })?;

    Ok(WebResponse::ok(SystemSettingsOverviewView {
        collector,
        northward,
        southward,
        logging_runtime,
        logging_control,
        logging_output,
        logging_cleanup,
    }))
}

#[instrument(name = "not-implemented", skip_all)]
async fn not_implemented() -> WebResult<WebResponse<()>> {
    Err(WebError::BadRequest("not implemented".to_string()))
}

#[instrument(name = "get-collector-settings", skip_all)]
async fn get_collector_settings(
    settings_read: Data<SettingsRead>,
) -> WebResult<WebResponse<CollectorSettingsView>> {
    let view = settings_control::build_collector_view(settings_read.current()?)?;
    Ok(WebResponse::ok(view))
}

#[instrument(name = "patch-collector-settings", skip_all)]
async fn patch_collector_settings(
    req: ValidatedJson<PatchCollectorSettingsRequest>,
    arrival: RequestArrival,
    state: Data<ManagementServices>,
    settings_read: Data<SettingsRead>,
) -> RequestInput<WebResult<WebResponse<ApplySystemSettingsResult>>> {
    let native = arrival.clone();
    arrival.run_input(req.into_inner(), move |req, context| async move {
        let _patch_guard = SYSTEM_SETTINGS_PATCH_LOCK.lock().await;
        let (settings, mut result) = persist_patch(&settings_read, &native, &context, req, settings_control::apply_collector_settings).await?;
        if !result.changed_keys.is_empty() {
            if let Err(error) = state.runtime_quotas.apply_collector_runtime_tuning(&result.changed_keys, settings.general.collector.max_concurrent_collections()).await {
                result.runtime_warning = Some(format!("Settings applied/persisted, but runtime effect hook failed (some changes may require a component restart to take effect): {error}"));
            }
        }
        Ok(WebResponse::ok(result))
    }).await
}

#[instrument(name = "get-northward-settings", skip_all)]
async fn get_northward_settings(
    settings_read: Data<SettingsRead>,
    state: Data<ManagementServices>,
) -> WebResult<WebResponse<NorthwardSettingsView>> {
    let settings = settings_read.current()?;
    let events = EventLimitsView::try_from(&state.runtime_quotas.northward_events_quota())?;
    let view = settings_control::build_northward_view(
        settings,
        events,
        state.runtime_quotas.northward_event_queue_quota().limit.0,
    )?;
    Ok(WebResponse::ok(view))
}

#[instrument(name = "get-southward-settings", skip_all)]
async fn get_southward_settings(
    settings_read: Data<SettingsRead>,
    state: Data<ManagementServices>,
) -> WebResult<WebResponse<SouthwardSettingsView>> {
    let settings = settings_read.current()?;
    let retained =
        IngressLimitsView::try_from(&state.runtime_quotas.southward_retained_state_quota())?;
    let view = settings_control::build_southward_view(settings, retained)?;
    Ok(WebResponse::ok(view))
}

#[instrument(name = "patch-northward-settings", skip_all)]
async fn patch_northward_settings(
    req: ValidatedJson<PatchNorthwardSettingsRequest>,
    arrival: RequestArrival,
    settings_read: Data<SettingsRead>,
) -> RequestInput<WebResult<WebResponse<ApplySystemSettingsResult>>> {
    let native = arrival.clone();
    arrival
        .run_input(req.into_inner(), move |req, context| async move {
            let _patch_guard = SYSTEM_SETTINGS_PATCH_LOCK.lock().await;
            let (_settings, result) = persist_patch(
                &settings_read,
                &native,
                &context,
                req,
                settings_control::apply_northward_settings,
            )
            .await?;
            Ok(WebResponse::ok(result))
        })
        .await
}

#[instrument(name = "patch-southward-settings", skip_all)]
async fn patch_southward_settings(
    req: ValidatedJson<PatchSouthwardSettingsRequest>,
    arrival: RequestArrival,
    settings_read: Data<SettingsRead>,
) -> RequestInput<WebResult<WebResponse<ApplySystemSettingsResult>>> {
    let native = arrival.clone();
    arrival
        .run_input(req.into_inner(), move |req, context| async move {
            let _patch_guard = SYSTEM_SETTINGS_PATCH_LOCK.lock().await;
            let (_settings, result) = persist_patch(
                &settings_read,
                &native,
                &context,
                req,
                settings_control::apply_southward_settings,
            )
            .await?;
            Ok(WebResponse::ok(result))
        })
        .await
}

#[instrument(name = "get-logging-runtime-settings", skip_all)]
async fn get_logging_runtime(
    logging_access: Data<LoggingAccess>,
) -> WebResult<WebResponse<GlobalLogLevelView>> {
    let baseline = logging_access.current()?.baseline();

    let rt = control::global().ok_or(WebError::InternalError(
        "Log control runtime is not initialized".to_string(),
    ))?;
    let effective = rt.overrides().effective_global_level();
    let s = rt.settings();

    Ok(WebResponse::ok(GlobalLogLevelView {
        baseline,
        effective,
        override_ttl: TtlRange {
            min_ms: s.override_min_ttl_ms,
            max_ms: s.override_max_ttl_ms,
            default_ms: s.override_default_ttl_ms,
        },
    }))
}

#[instrument(name = "patch-logging-runtime-settings", skip_all)]
async fn patch_logging_runtime(
    req: RequestJson<SetGlobalLogLevelRequest>,
    arrival: RequestArrival,
    logging_access: Data<LoggingAccess>,
) -> RequestInput<WebResult<WebResponse<GlobalLogLevelView>>> {
    arrival
        .run_input(req.into_inner(), move |req, _context| async move {
            logging_access.current()?.set_level(req.level);
            get_logging_runtime(logging_access).await
        })
        .await
}

#[instrument(name = "get-logging-control-settings", skip_all)]
async fn get_logging_control_settings(
    settings_read: Data<SettingsRead>,
) -> WebResult<WebResponse<LoggingControlSettingsView>> {
    let settings = settings_read.current()?;
    let rt = control::global().ok_or(WebError::InternalError(
        "Log control runtime is not initialized".to_string(),
    ))?;
    let s = rt.settings();
    let view = settings_control::build_logging_control_view(settings, s)
        .map_err(|e| WebError::InternalError(e.to_string()))?;
    Ok(WebResponse::ok(view))
}

#[instrument(name = "patch-logging-control-settings", skip_all)]
async fn patch_logging_control_settings(
    req: ValidatedJson<PatchLoggingControlSettingsRequest>,
    arrival: RequestArrival,
    settings_read: Data<SettingsRead>,
) -> RequestInput<WebResult<WebResponse<ApplySystemSettingsResult>>> {
    let native = arrival.clone();
    arrival
        .run_input(req.into_inner(), move |req, context| async move {
            let _patch_guard = SYSTEM_SETTINGS_PATCH_LOCK.lock().await;
            let (_settings, result) = persist_patch(
                &settings_read,
                &native,
                &context,
                req,
                settings_control::apply_logging_control_settings,
            )
            .await?;
            Ok(WebResponse::ok(result))
        })
        .await
}

#[instrument(name = "get-logging-output-settings", skip_all)]
async fn get_logging_output_settings(
    settings_read: Data<SettingsRead>,
) -> WebResult<WebResponse<LoggingOutputSettingsView>> {
    let view = settings_control::build_logging_output_view(settings_read.current()?)?;
    Ok(WebResponse::ok(view))
}

#[instrument(name = "patch-logging-output-settings", skip_all)]
async fn patch_logging_output_settings(
    req: ValidatedJson<PatchLoggingOutputSettingsRequest>,
    arrival: RequestArrival,
    settings_read: Data<SettingsRead>,
    logging_access: Data<LoggingAccess>,
) -> RequestInput<WebResult<WebResponse<ApplySystemSettingsResult>>> {
    let native = arrival.clone();
    arrival
        .run_input(req.into_inner(), move |req, context| async move {
            let (output, mut result) = {
                let _patch_guard = SYSTEM_SETTINGS_PATCH_LOCK.lock().await;
                let (settings, result) = persist_patch(
                    &settings_read,
                    &native,
                    &context,
                    req,
                    settings_control::apply_logging_output_settings,
                )
                .await?;
                (settings.logging.output.get(), result)
            };
            let logger = Arc::clone(logging_access.current()?);
            if let Err(error) = native
                .blocking(context, (logger, output), move |(logger, output)| {
                    logger
                        .reload_output(&output)
                        .map_err(|error| WebError::InternalError(error.to_string()))
                })
                .await
            {
                result.runtime_warning = Some(format!(
                    "Runtime applied, but failed to reload logger: {error}"
                ));
            }
            Ok(WebResponse::ok(result))
        })
        .await
}

#[instrument(name = "get-logging-cleanup-settings", skip_all)]
async fn get_logging_cleanup_settings(
    settings_read: Data<SettingsRead>,
) -> WebResult<WebResponse<LoggingCleanupSettingsView>> {
    let view = settings_control::build_logging_cleanup_view(settings_read.current()?)?;
    Ok(WebResponse::ok(view))
}

#[instrument(name = "patch-logging-cleanup-settings", skip_all)]
async fn patch_logging_cleanup_settings(
    req: ValidatedJson<PatchLoggingCleanupSettingsRequest>,
    arrival: RequestArrival,
    settings_read: Data<SettingsRead>,
) -> RequestInput<WebResult<WebResponse<ApplySystemSettingsResult>>> {
    let native = arrival.clone();
    arrival
        .run_input(req.into_inner(), move |req, context| async move {
            let _patch_guard = SYSTEM_SETTINGS_PATCH_LOCK.lock().await;
            let (_settings, result) = persist_patch(
                &settings_read,
                &native,
                &context,
                req,
                settings_control::apply_logging_cleanup_settings,
            )
            .await?;
            Ok(WebResponse::ok(result))
        })
        .await
}

#[instrument(name = "list-log-files", skip_all)]
async fn list_log_files(
    arrival: RequestArrival,
    settings_read: Data<SettingsRead>,
) -> WebResult<RequestInput<WebResult<WebResponse<SystemLogsView>>>> {
    let input = arrival.fixed(SystemLogsRequest)?;
    let native = arrival.clone();
    Ok(arrival
        .run_input(input, move |SystemLogsRequest, context| async move {
            let settings = settings_read.current()?;
            let log_dir = settings
                .paths()
                .resolve(settings.logging.output.get().file.dir);
            let accounting = context.context();
            native
                .blocking(context, log_dir, move |log_dir| {
                    LogPreparation {
                        context: &accounting,
                    }
                    .list(&log_dir)
                })
                .await
        })
        .await)
}

#[instrument(name = "download-log-files", skip_all)]
async fn download_log_files(
    req: RequestJson<SystemLogDownloadRequest>,
    arrival: RequestArrival,
    settings_read: Data<SettingsRead>,
) -> RequestInput<WebResult<ZipDownload>> {
    let native = arrival.clone();
    arrival
        .run_input(req.into_inner(), move |req, context| async move {
            let settings = settings_read.current()?;
            let log_dir = settings
                .paths()
                .resolve(settings.logging.output.get().file.dir);
            let accounting = context.context();
            let (entries, filename) = native
                .blocking(
                    context.context(),
                    (req.files, log_dir),
                    move |(files, directory)| {
                        LogPreparation {
                            context: &accounting,
                        }
                        .prepare(files, directory)
                    },
                )
                .await?;
            let original = context.origin().allocation_budget().clone();
            let output = context
                .origin()
                .output_owner()
                .map_err(|_| WebError::TooManyRequests)?;
            let (tx, receiver) = zip_stream::channel(output.clone(), native.runtime().clone())
                .map_err(|_| WebError::TooManyRequests)?;
            let input = context.map(|()| (entries, tx, output.clone()));
            let (work, completed) = BlockingWork::new(&original, move || {
                move || {
                    Ok(input.map(|(entries, tx, owner)| {
                        match zip_stream::stream_zip_stored(entries, &tx, owner) {
                            Ok(()) => Ok(()),
                            Err(error) => tx.blocking_send(Err(error)),
                        }
                    }))
                }
            })
            .map_err(|_| WebError::TooManyRequests)?;
            output
                .spawn_blocking(work)
                .map_err(|_| WebError::TooManyRequests)?
                .await
                .map_err(|_| WebError::ServiceUnavailable)?;
            Ok(ZipDownload {
                filename,
                receiver,
                completed,
            })
        })
        .await
}

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/system/log_download.rs"]
mod log_download_tests;

/// The receiving storage belongs to the original accepted input through its consumers.
struct LogPreparation<'a> {
    context: &'a RequestInput<()>,
}

struct RequestedLog {
    index: usize,
    name: String,
    path: Option<PathBuf>,
}

impl LogPreparation<'_> {
    /// Move actual retained names into the existing input receipt without releasing their charge.
    fn retain_names(&self, credit: &mut ByteLease, bytes: usize) -> WebResult<()> {
        let mut names = credit.split(bytes).ok_or(WebError::ServiceUnavailable)?;
        self.context
            .storage_credit()
            .merge(&mut names)
            .map_err(input_error)
    }

    /// Reuse admitted catalog storage and preserve discovery order for equal public sort keys.
    fn list(&self, directory: &Path) -> WebResult<WebResponse<SystemLogsView>> {
        let mut scan = LogDirScan::read(directory, self.context.origin().allocation_budget())
            .map_err(|error| self.scan_error(error))?;
        scan.files.sort_unstable_by(|a, b| {
            b.modified_at_ms
                .cmp(&a.modified_at_ms)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.discovery_index.cmp(&b.discovery_index))
        });
        let bytes = scan.files.iter().map(|file| file.name.capacity()).sum();
        self.retain_names(&mut scan.names, bytes)?;
        let mut files = self
            .array::<LogFileView>(scan.files.len())
            .map_err(input_error)?;
        for file in scan.files {
            files.push(LogFileView {
                name: file.name,
                size: file.size,
                modified_at: file.modified_at_ms,
            });
        }
        Ok(WebResponse::ok(SystemLogsView { files }))
    }

    /// Preserve the original limit/cancellation failure rather than allocating a new error string.
    fn scan_error(&self, error: IoError) -> WebError {
        if matches!(
            error.kind(),
            StdErrorKind::OutOfMemory
                | StdErrorKind::WouldBlock
                | StdErrorKind::TimedOut
                | StdErrorKind::BrokenPipe
                | StdErrorKind::ConnectionAborted
        ) {
            return input_error(error);
        }
        match self.message(format_args!("Failed to scan log directory: {error}")) {
            Ok(message) => WebError::InternalError(message),
            Err(error) => error,
        }
    }

    /// Admit receiving DTO arrays before moves while actual cleanup owns its native result.
    fn cleanup(
        &self,
        settings: &Settings,
        dry_run: bool,
    ) -> WebResult<WebResponse<SystemLogCleanupView>> {
        let original = self.context.origin().allocation_budget();
        let (mut report, (mut deleted, mut protected_active)) = cleanup::cleanup_logs_once(
            settings,
            dry_run,
            original,
            |deleted_count, protected_count| {
                Ok((
                    self.array::<LogFileView>(deleted_count)?,
                    self.array::<String>(protected_count)?,
                ))
            },
        )
        .map_err(|error| match error {
            NGError::IoError(error) => self.scan_error(error),
            error => match self.message(format_args!("{error}")) {
                Ok(message) => WebError::InternalError(message),
                Err(error) => error,
            },
        })?;
        let bytes = report
            .deleted
            .iter()
            .map(|file| file.name.capacity())
            .sum::<usize>()
            + report
                .protected_active
                .iter()
                .map(String::capacity)
                .sum::<usize>();
        self.retain_names(&mut report.names, bytes)?;
        for file in report.deleted {
            deleted.push(LogFileView {
                name: file.name,
                size: file.size,
                modified_at: file.modified_at_ms,
            });
        }
        for name in report.protected_active {
            protected_active.push(name);
        }
        Ok(WebResponse::ok(SystemLogCleanupView {
            deleted,
            freed_bytes: report.freed_bytes,
            protected_active,
        }))
    }

    fn array<T>(&self, count: usize) -> StdResult<Vec<T>> {
        let layout = Layout::array::<T>(count).map_err(|_| StdErrorKind::OutOfMemory)?;
        self.context.reserve(layout.size())?;
        let mut values = Vec::new();
        values
            .try_reserve_exact(count)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if mem::size_of::<T>() != 0 && values.capacity() != count {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        Ok(values)
    }

    fn path(&self, directory: &Path, name: &OsStr) -> StdResult<PathBuf> {
        let capacity = directory
            .as_os_str()
            .as_encoded_bytes()
            .len()
            .checked_add(1)
            .and_then(|count| count.checked_add(name.as_encoded_bytes().len()))
            .ok_or(IoError::from(StdErrorKind::OutOfMemory))?;
        self.context.reserve(capacity)?;
        let mut path = PathBuf::new();
        path.try_reserve_exact(capacity)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if path.capacity() != capacity {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        path.push(directory);
        path.push(name);
        Ok(path)
    }

    fn message(&self, arguments: Arguments<'_>) -> WebResult<String> {
        let owner = self.context.origin().output_owner().map_err(input_error)?;
        let mut bytes = Buffer::new(owner).map_err(input_error)?;
        bytes.write_fmt(arguments).map_err(input_error)?;
        let value = std_str::from_utf8(bytes.as_ref()).map_err(|_| WebError::ServiceUnavailable)?;
        self.context.reserve(value.len()).map_err(input_error)?;
        let mut message = String::new();
        message
            .try_reserve_exact(value.len())
            .map_err(|_| WebError::TooManyRequests)?;
        if message.capacity() != value.len() {
            return Err(WebError::TooManyRequests);
        }
        message.push_str(value);
        Ok(message)
    }

    fn prepare(
        &self,
        requested: Vec<String>,
        log_dir: PathBuf,
    ) -> WebResult<(Vec<(String, PathBuf)>, String)> {
        if requested.is_empty() {
            return Err(WebError::BadRequest(
                self.message(format_args!("files cannot be empty"))?,
            ));
        }
        let mut names = self
            .array::<RequestedLog>(requested.len())
            .map_err(input_error)?;
        for (index, mut name) in requested.into_iter().enumerate() {
            let start = name.len() - name.trim_start().len();
            let length = name.trim().len();
            name.truncate(start + length);
            drop(name.drain(..start));
            names.push(RequestedLog {
                index,
                name,
                path: None,
            });
        }
        names.sort_unstable_by(|a, b| a.name.cmp(&b.name).then_with(|| a.index.cmp(&b.index)));
        names.dedup_by(|a, b| a.name == b.name);
        let allowed = log_files::visit_allowed_logs(&log_dir, |display, native| {
            if let Ok(index) = names.binary_search_by(|entry| entry.name.as_str().cmp(display)) {
                names[index].path = Some(self.path(&log_dir, native)?);
            }
            Ok(())
        });
        let allowed = match allowed {
            Ok(count) => count,
            Err(error)
                if matches!(
                    error.kind(),
                    StdErrorKind::OutOfMemory
                        | StdErrorKind::WouldBlock
                        | StdErrorKind::BrokenPipe
                        | StdErrorKind::ConnectionAborted
                ) =>
            {
                return Err(input_error(error));
            }
            Err(error) => {
                return Err(WebError::InternalError(
                    self.message(format_args!("Failed to scan log directory: {error}"))?,
                ));
            }
        };
        if allowed == 0 {
            return Err(WebError::NotFound(
                self.message(format_args!("No log files found"))?,
            ));
        }
        names.sort_unstable_by_key(|entry| entry.index);
        for entry in &names {
            if !log_files::is_safe_file_name(&entry.name) {
                let message = if entry.name.is_empty() {
                    self.message(format_args!("empty file name"))?
                } else {
                    self.message(format_args!("invalid file name: {}", entry.name))?
                };
                return Err(WebError::BadRequest(message));
            }
        }
        let mut entries = self
            .array::<(String, PathBuf)>(names.len())
            .map_err(input_error)?;
        for entry in names {
            let Some(path) = entry.path else {
                return Err(WebError::NotFound(
                    self.message(format_args!("Log file not found: {}", entry.name))?,
                ));
            };
            entries.push((entry.name, path));
        }
        let timestamp = Utc::now().format("%Y%m%d_%H%M%S");
        let filename = self.message(format_args!("ng-gateway-logs_{timestamp}.zip"))?;
        Ok((entries, filename))
    }
}

/// A Send response descriptor keeps the actual native completion observation alive.
pub(crate) struct ZipDownload {
    /// Existing download attachment name.
    filename: String,
    /// The original fixed-count admitted chunk queue.
    receiver: ZipReceiver,
    /// Native result publication waits for the host's real join.
    completed: BlockingResult<RequestInput<StdResult<()>>>,
}
impl Responder for ZipDownload {
    type Body = BoxBody;
    fn respond_to(self, _: &HttpRequest) -> HttpResponse<Self::Body> {
        let Self {
            filename,
            receiver,
            completed,
        } = self;
        let stream = futures_util_stream::unfold(Some((receiver, completed)), |state| async move {
            let (receiver, completed) = state?;
            if let Some(chunk) = receiver.recv().await {
                return Some((chunk, Some((receiver, completed))));
            }
            match completed.await {
                Ok(value) => match value.into_parts().value {
                    Ok(()) => None,
                    Err(error) => Some((Err(error), None)),
                },
                Err(error) => Some((Err(error), None)),
            }
        });
        let output = match Output::current() {
            Ok(output) => output,
            Err(error) => return response_error::output_failure(error),
        };
        let body = match BoxBody::try_new(BodyStream::new(stream), output.allocation_budget()) {
            Ok(body) => body,
            Err(error) => return response_error::output_failure(error),
        };
        let mut response = HttpResponse::build(StatusCode::OK)
            .insert_header((header::CONTENT_TYPE, "application/zip"))
            .insert_header((header::CONTENT_ENCODING, "identity"))
            .insert_header((header::CACHE_CONTROL, "no-transform"))
            .insert_header((
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ))
            .body(body);
        response.head_mut().output_owner = Some(output);
        response
    }
}

#[instrument(name = "cleanup-log-files", skip_all)]
async fn cleanup_log_files(
    req: RequestJson<SystemLogCleanupRequest>,
    arrival: RequestArrival,
    settings_read: Data<SettingsRead>,
) -> RequestInput<WebResult<WebResponse<SystemLogCleanupView>>> {
    let native = arrival.clone();
    arrival
        .run_input(req.into_inner(), move |req, context| async move {
            let settings = settings_read.current()?.clone();
            let accounting = context.context();
            native
                .blocking(context, req.dry_run, move |dry_run| {
                    LogPreparation {
                        context: &accounting,
                    }
                    .cleanup(&settings, dry_run)
                })
                .await
        })
        .await
}

#[cfg(test)]
mod log_preparation_tests {
    use super::*;
    use crate::ingress::owner::{Origin, Owner};
    use ng_gateway_runtime::{
        admission::{ByteBudget, ByteLease},
        cancellation::Authority,
        execution::{RuntimeContext, RuntimeOwner},
    };
    use std::{
        error::Error,
        fs::{self, File, FileTimes},
        io::{Error as IoError, ErrorKind as StdErrorKind},
        mem,
        time::{self, Duration, Instant},
    };
    use tokio::runtime::{Builder, Runtime};

    fn with_input(
        check: impl FnOnce(&ByteBudget, &RequestInput<()>) -> Result<(), Box<dyn Error>>,
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original.clone())?
                .into();
        let authority = Authority::new(original.clone())?;
        let owner = Owner::new(execution.clone(), authority.clone().into(), 1, 1)?;
        let origin = Owner::arrive(&owner, Instant::now())?;
        let context = RequestInput::new(Origin::business(&origin)?, || {
            Ok(((), ByteLease::new(original.clone())))
        })?;
        check(&original, &context)?;
        drop(context);
        drop(origin);
        runtime.block_on(owner.stop())?;
        assert!(owner.is_retired());
        drop(owner);
        drop(authority);
        drop(runtime);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }

    #[test]
    fn log_preparation_refuses_exhausted_original_domain_and_recovers() -> Result<(), Box<dyn Error>>
    {
        with_input(|original, context| {
            let directory = tempfile::tempdir()?;
            fs::write(directory.path().join("one.log"), b"data")?;
            let other = original
                .reserve(original.limit() - original.used_bytes())
                .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
            let result = LogPreparation { context }
                .prepare(vec!["one.log".to_owned()], directory.path().to_path_buf());
            assert!(result.is_err_and(|error| matches!(error, WebError::TooManyRequests)));
            drop(other);
            let before = original.used_bytes();
            let (entries, filename) = LogPreparation { context }
                .prepare(vec!["one.log".to_owned()], directory.path().to_path_buf())?;
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].0, "one.log");
            let actual = entries.capacity() * mem::size_of::<(String, PathBuf)>()
                + entries
                    .iter()
                    .map(|(name, path)| name.capacity() + path.capacity())
                    .sum::<usize>()
                + filename.capacity();
            assert!(original.used_bytes() - before >= actual - entries[0].0.capacity());
            assert!(filename.starts_with("ng-gateway-logs_") && filename.ends_with(".zip"));
            drop(entries);
            drop(filename);
            Ok(())
        })
    }

    #[test]
    fn log_preparation_preserves_trim_first_duplicate_order_and_errors(
    ) -> Result<(), Box<dyn Error>> {
        with_input(|_, context| {
            let directory = tempfile::tempdir()?;
            for name in [
                "first.log",
                "second.log",
                "unrequested.log",
                ".hidden.log",
                "plain.txt",
            ] {
                fs::write(directory.path().join(name), b"data")?;
            }
            fs::create_dir(directory.path().join("folder.log"))?;
            let (entries, _) = LogPreparation { context }.prepare(
                vec![
                    " second.log	".to_owned(),
                    "first.log".to_owned(),
                    "second.log".to_owned(),
                ],
                directory.path().to_path_buf(),
            )?;
            assert_eq!(
                entries
                    .iter()
                    .map(|entry| entry.0.as_str())
                    .collect::<Vec<_>>(),
                ["second.log", "first.log"]
            );
            drop(entries);
            for name in [".hidden.log", "../first.log", "bad\\name.log", ""] {
                assert!(LogPreparation { context }
                    .prepare(vec![name.to_owned()], directory.path().to_path_buf())
                    .is_err_and(|error| matches!(error, WebError::BadRequest(_))));
            }
            for name in ["plain.txt", "folder.log", "missing.log"] {
                assert!(LogPreparation { context }
                    .prepare(vec![name.to_owned()], directory.path().to_path_buf())
                    .is_err_and(|error| matches!(error, WebError::NotFound(_))));
            }
            let empty = tempfile::tempdir()?;
            assert!(LogPreparation { context }
                .prepare(vec!["../bad".to_owned()], empty.path().to_path_buf())
                .is_err_and(|error| matches!(error, WebError::NotFound(_))));
            Ok(())
        })
    }
    /// Real directory storage refuses before receiving factories, then the original context owns the DTO.
    #[test]
    fn log_list_refuses_full_domain_then_preserves_order_and_name_credit(
    ) -> Result<(), Box<dyn Error>> {
        with_input(|original, context| {
            let directory = tempfile::tempdir()?;
            let stamp = time::UNIX_EPOCH + Duration::from_secs(1_000_000);
            for name in [
                "second.log",
                "first.log",
                "unicode日志.log",
                ".hidden.log",
                "plain.txt",
            ] {
                let file = File::create(directory.path().join(name))?;
                file.set_len(3)?;
                file.set_times(FileTimes::new().set_modified(stamp))?;
            }
            let held = original
                .reserve(original.limit() - original.used_bytes())
                .ok_or(IoError::from(StdErrorKind::OutOfMemory))?;
            assert!(LogPreparation { context }
                .list(directory.path())
                .is_err_and(|error| matches!(error, WebError::TooManyRequests)));
            drop(held);
            let before = original.used_bytes();
            let response = LogPreparation { context }.list(directory.path())?;
            let data = response
                .data
                .ok_or(IoError::from(StdErrorKind::InvalidData))?;
            assert_eq!(
                data.files
                    .iter()
                    .map(|file| file.name.as_str())
                    .collect::<Vec<_>>(),
                ["first.log", "second.log", "unicode日志.log"]
            );
            let actual = data.files.capacity() * mem::size_of::<LogFileView>()
                + data
                    .files
                    .iter()
                    .map(|file| file.name.capacity())
                    .sum::<usize>();
            assert!(original.used_bytes() - before >= actual);
            assert!(data
                .files
                .iter()
                .all(|file| file.size == 3 && file.modified_at == 1_000_000_000));
            drop(data);
            Ok(())
        })
    }
}
