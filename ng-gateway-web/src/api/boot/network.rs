//! Network configuration REST API handlers.
//!
//! Phase 1: interface enumeration and capabilities detection.
//! Phase 2: interface IP configuration (DNS is per-interface via `IpConfig`).
//! Phase 3: Wi-Fi scanning and connection.
//! Phase 4: AP hotspot management.

use crate::extractors::ValidatedJson;
use crate::ingress::{input_error, RequestArrival, RequestJson};
use crate::{middleware::RequestContext, rbac::has_any_role};
use actix_web::{http::Method, web};
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_core::network::service::NetworkService;
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::{
    constants::SYSTEM_ADMIN_ROLE_CODE,
    domain::network::{
        ApStatus, ConfigureApRequest, ConfigureInterfaceRequest, ForgetWifiRequest,
        InterfaceNamePath, NetworkCapabilities, NetworkInterfaceDetail, NetworkInterfaceSummary,
        SavedWifiConnection, WifiConnectPreflight, WifiConnectRequest, WifiDisconnectRequest,
        WifiInterfaceQuery, WifiScanResult, WifiStaStatus, WifiUuidPath, WiredStatus,
    },
    rbac::PermRule,
    web::{input::RequestInput, WebResponse},
    PermChecker,
};
use ng_gateway_runtime::allocation::Shared;
use std::sync::Arc;
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/network";

/// Configure network routes.
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg
        // Phase 1: Discovery
        .route("/interfaces", web::get().to(list_interfaces))
        .route("/interfaces/{name}", web::get().to(get_interface))
        .route("/capabilities", web::get().to(get_capabilities))
        // Aggregated status (best-interface selection by backend)
        .route("/wired/status", web::get().to(wired_status))
        // Phase 2: Interface configuration
        .route("/interfaces/{name}", web::put().to(configure_interface))
        // Phase 3: Wi-Fi
        .route("/wifi/scan", web::get().to(scan_wifi))
        .route("/wifi/preflight", web::post().to(wifi_connect_preflight))
        .route("/wifi/connect", web::post().to(connect_wifi))
        .route("/wifi/disconnect", web::post().to(disconnect_wifi))
        .route("/wifi/status", web::get().to(wifi_status))
        .route("/wifi/saved", web::get().to(list_saved_wifi))
        .route("/wifi/saved/{uuid}", web::delete().to(forget_wifi))
        // Phase 4: AP Hotspot
        .route("/ap", web::get().to(get_ap_status))
        .route("/ap", web::put().to(configure_ap))
        .route("/ap/start", web::post().to(start_ap))
        .route("/ap/stop", web::post().to(stop_ap));
}

/// Initialize RBAC rules for network module (admin only).
#[inline]
#[instrument(name = "init-network-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    info!("Initializing network module RBAC rules...");

    let rules: [(Method, String, Box<dyn PermRule>); 16] = [
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/interfaces"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/interfaces/{{name}}"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}/interfaces/{{name}}"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/capabilities"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/wired/status"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/wifi/scan"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/wifi/preflight"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/wifi/connect"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/wifi/disconnect"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/wifi/status"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/wifi/saved"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::DELETE,
            format!("{router_prefix}{ROUTER_PREFIX}/wifi/saved/{{uuid}}"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/ap"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}/ap"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/ap/start"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/ap/stop"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
    ];

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("Network module RBAC rules initialized successfully");
    Ok(())
}

// ─── Phase 1: Discovery ───

/// `GET /network/interfaces` — List all network interfaces.
#[instrument(name = "network-list-interfaces", skip_all)]
async fn list_interfaces(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<NetworkInterfaceSummary>>>>> {
    let input = arrival.fixed(())?;
    Ok(arrival
        .run_input(input, move |(), receiving| async move {
            let interfaces =
                network
                    .list_interfaces(receiving)
                    .await
                    .map_err(|error| match error {
                        ng_gateway_error::NGError::WebError(error) => error,
                        error => {
                            WebError::InternalError(format!("Failed to list interfaces: {error}"))
                        }
                    })?;
            // The actual receiving credit is shared with this accepted operation's outer response.
            Ok(WebResponse::ok(interfaces.into_parts().value))
        })
        .await)
}

/// `GET /network/interfaces/{name}` — Get detailed interface info.
#[instrument(name = "network-get-interface", skip(_ctx, arrival, network), fields(name = %path.name))]
async fn get_interface(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
    path: web::Path<InterfaceNamePath>,
) -> WebResult<RequestInput<WebResult<WebResponse<NetworkInterfaceDetail>>>> {
    let input = arrival.copy_input(&path.name)?;
    Ok(arrival
        .run_input(input, move |name, receiving| async move {
            let detail =
                network
                    .get_interface(&name, receiving)
                    .await
                    .map_err(|error| match error {
                        ng_gateway_error::NGError::WebError(error) => error,
                        error => WebError::NotFound(format!("Interface '{name}': {error}")),
                    })?;
            Ok(WebResponse::ok(detail.into_parts().value))
        })
        .await)
}

/// `GET /network/capabilities` — Detect platform capabilities.
#[instrument(name = "network-capabilities", skip_all)]
async fn get_capabilities(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
) -> WebResult<RequestInput<WebResult<WebResponse<NetworkCapabilities>>>> {
    let input = arrival.fixed(())?;
    Ok(arrival
        .run_input(input, move |(), context| async move {
            let caps = network
                .capabilities(context)
                .await
                .map_err(|error| match error {
                    ng_gateway_error::NGError::WebError(error) => error,
                    error => {
                        WebError::InternalError(format!("Failed to detect capabilities: {error}"))
                    }
                })?;
            Ok(WebResponse::ok(caps.into_parts().value))
        })
        .await)
}

/// `GET /network/wired/status` — Best wired interface with enriched status.
#[instrument(name = "network-wired-status", skip_all)]
async fn wired_status(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
) -> WebResult<RequestInput<WebResult<WebResponse<WiredStatus>>>> {
    let input = arrival.fixed(())?;
    Ok(arrival
        .run_input(input, move |(), receiving| async move {
            let status = network
                .wired_status(receiving)
                .await
                .map_err(|error| match error {
                    ng_gateway_error::NGError::WebError(error) => error,
                    error => {
                        WebError::InternalError(format!("Failed to get wired status: {error}"))
                    }
                })?;
            Ok(WebResponse::ok(status.into_parts().value))
        })
        .await)
}

// ─── Phase 2: Interface Configuration ───

/// `PUT /network/interfaces/{name}` — Configure interface IP settings.
#[instrument(name = "network-configure-interface", skip(_ctx, arrival, network, payload), fields(name = %path.name))]
async fn configure_interface(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
    path: web::Path<InterfaceNamePath>,
    payload: ValidatedJson<ConfigureInterfaceRequest>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    arrival
        .run_input(payload.into_inner(), move |config, context| async move {
            let config = context.map(|()| config);
            network
                .configure_interface(&path.name, &config)
                .await
                .map_err(|error| match error {
                    ng_gateway_error::NGError::WebError(error) => error,
                    error => WebError::InternalError(format!(
                        "Failed to configure interface '{}': {error}",
                        path.name
                    )),
                })?;
            Ok(WebResponse::ok(true))
        })
        .await
}

// ─── Phase 3: Wi-Fi ───

/// `GET /network/wifi/scan` — Scan for Wi-Fi access points.
#[instrument(name = "network-wifi-scan", skip(_ctx, network))]
async fn scan_wifi(
    _ctx: RequestContext,
    network: web::Data<Arc<NetworkService>>,
    query: web::Query<WifiInterfaceQuery>,
) -> WebResult<WebResponse<WifiScanResult>> {
    let result = network.scan_wifi_result(query.interface.as_deref()).await;
    Ok(WebResponse::ok(result))
}

/// `POST /network/wifi/preflight` — Pre-flight check for Wi-Fi connect.
///
/// Returns side-effect information (AP stop, connection loss) so the frontend
/// can display an appropriate confirmation dialog before calling `/wifi/connect`.
#[instrument(name = "network-wifi-preflight", skip(_ctx, arrival, network, payload))]
async fn wifi_connect_preflight(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
    payload: ValidatedJson<WifiConnectRequest>,
) -> RequestInput<WebResult<WebResponse<RequestInput<WifiConnectPreflight>>>> {
    arrival
        .run_input(payload.into_inner(), move |request, context| async move {
            let request = context.map(|()| request);
            let result =
                network
                    .wifi_connect_preflight(&request)
                    .await
                    .map_err(|error| match error {
                        ng_gateway_error::NGError::WebError(error) => error,
                        error => {
                            WebError::InternalError(format!("Wi-Fi preflight failed: {error}"))
                        }
                    })?;
            Ok(WebResponse::ok(result))
        })
        .await
}

/// `POST /network/wifi/connect` — Connect to a Wi-Fi network.
///
/// When AP is running in exclusive mode, this orchestrates: stop AP → connect STA →
/// optionally restore AP on a virtual interface if concurrent mode is supported.
#[instrument(name = "network-wifi-connect", skip(_ctx, arrival, network, payload))]
async fn connect_wifi(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
    payload: ValidatedJson<WifiConnectRequest>,
) -> RequestInput<WebResult<WebResponse<WifiStaStatus>>> {
    arrival
        .run_input(payload.into_inner(), move |request, context| async move {
            let original = context.origin().allocation_budget().clone();
            let request = Shared::try_new(&original, move || context.map(|()| request))
                .map_err(input_error)?;
            let status = network
                .connect_wifi(request)
                .await
                .map_err(|error| match error {
                    ng_gateway_error::NGError::WebError(error) => error,
                    ng_gateway_error::NGError::DataAdmission => WebError::TooManyRequests,
                    error => WebError::BadRequest(format!("Wi-Fi connect failed: {error}")),
                })?;
            Ok(WebResponse::ok(status.into_parts().value))
        })
        .await
}

/// `POST /network/wifi/disconnect` — Disconnect Wi-Fi STA.
///
/// Accepts a JSON body with optional `interfaceName` and `disableAutoconnect`.
/// After disconnection, evaluates AP restore as a fallback management channel.
#[instrument(
    name = "network-wifi-disconnect",
    skip(_ctx, arrival, network, payload)
)]
async fn disconnect_wifi(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
    payload: RequestJson<WifiDisconnectRequest>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    arrival
        .run_input(payload.into_inner(), move |request, context| async move {
            let original = context.origin().allocation_budget().clone();
            let request = Shared::try_new(&original, move || context.map(|()| request))
                .map_err(input_error)?;
            network
                .disconnect_wifi(request)
                .await
                .map_err(|error| match error {
                    ng_gateway_error::NGError::WebError(error) => error,
                    error => WebError::InternalError(format!("Wi-Fi disconnect failed: {error}")),
                })?;
            Ok(WebResponse::ok(true))
        })
        .await
}

/// `GET /network/wifi/status` — Get Wi-Fi STA connection status.
#[instrument(name = "network-wifi-status", skip(_ctx, arrival, network))]
async fn wifi_status(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
    query: web::Query<WifiInterfaceQuery>,
) -> WebResult<RequestInput<WebResult<WebResponse<WifiStaStatus>>>> {
    let input = arrival.copy_input(&query.interface)?;
    Ok(arrival
        .run_input(input, move |interface, receiving| async move {
            let status = network
                .wifi_sta_status(interface.as_deref(), receiving)
                .await
                .map_err(|error| match error {
                    ng_gateway_error::NGError::WebError(error) => error,
                    error => {
                        WebError::InternalError(format!("Failed to get Wi-Fi status: {error}"))
                    }
                })?;
            Ok(WebResponse::ok(status.into_parts().value))
        })
        .await)
}

/// `GET /network/wifi/saved` — List saved Wi-Fi connection profiles.
#[instrument(name = "network-wifi-saved", skip_all)]
async fn list_saved_wifi(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<SavedWifiConnection>>>>> {
    let input = arrival.fixed(())?;
    Ok(arrival
        .run_input(input, move |(), receiving| async move {
            let saved = network
                .list_saved_wifi_connections(receiving)
                .await
                .map_err(|error| match error {
                    ng_gateway_error::NGError::WebError(error) => error,
                    error => {
                        WebError::InternalError(format!("Failed to list saved Wi-Fi: {error}"))
                    }
                })?;
            Ok(WebResponse::ok(saved.into_parts().value))
        })
        .await)
}

/// `DELETE /network/wifi/saved/{uuid}` — Forget a saved Wi-Fi connection.
#[instrument(name = "network-wifi-forget", skip(_ctx, arrival, network), fields(uuid = %path.uuid))]
async fn forget_wifi(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
    path: web::Path<WifiUuidPath>,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = arrival
        .copy_input(&path.uuid)?
        .map(|uuid| ForgetWifiRequest { uuid });
    Ok(arrival
        .run_input(input, move |request, context| async move {
            let original = context.origin().allocation_budget().clone();
            let request = Shared::try_new(&original, move || context.map(|()| request))
                .map_err(input_error)?;
            network
                .forget_wifi(request)
                .await
                .map_err(|error| match error {
                    ng_gateway_error::NGError::WebError(error) => error,
                    error => WebError::InternalError(format!("Failed to forget Wi-Fi: {error}")),
                })?;
            Ok(WebResponse::ok(true))
        })
        .await)
}

// ─── Phase 4: AP Hotspot ───

/// `GET /network/ap` — Get AP hotspot status.
#[instrument(name = "network-ap-status", skip_all)]
async fn get_ap_status(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
) -> WebResult<RequestInput<WebResult<WebResponse<ApStatus>>>> {
    let input = arrival.fixed(())?;
    Ok(arrival
        .run_input(input, move |(), context| async move {
            let status = network
                .ap_status(&context)
                .await
                .map_err(|error| match error {
                    ng_gateway_error::NGError::WebError(error) => error,
                    error => WebError::InternalError(format!("Failed to get AP status: {error}")),
                })?;
            Ok(WebResponse::ok(status))
        })
        .await)
}

/// `PUT /network/ap` — Configure AP hotspot.
#[instrument(name = "network-configure-ap", skip(_ctx, arrival, network, payload))]
async fn configure_ap(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
    payload: ValidatedJson<ConfigureApRequest>,
) -> RequestInput<WebResult<WebResponse<ApStatus>>> {
    arrival
        .run_input(payload.into_inner(), move |config, context| async move {
            let config = context.map(|()| config);
            let status = network
                .configure_ap(config)
                .await
                .map_err(|error| match error {
                    ng_gateway_error::NGError::WebError(error) => error,
                    error => WebError::InternalError(format!("Failed to configure AP: {error}")),
                })?;
            Ok(WebResponse::ok(status))
        })
        .await
}

/// `POST /network/ap/start` — Start the AP hotspot.
///
/// In exclusive mode (single card, no STA+AP concurrency), this will disconnect
/// the current Wi-Fi STA connection before starting the AP.
#[instrument(name = "network-start-ap", skip_all)]
async fn start_ap(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
) -> WebResult<RequestInput<WebResult<WebResponse<ApStatus>>>> {
    info!("AP start requested");
    let input = arrival.fixed(())?;
    Ok(arrival
        .run_input(input, move |(), context| async move {
            let status = network
                .start_ap(context)
                .await
                .map_err(|error| match error {
                    ng_gateway_error::NGError::WebError(error) => error,
                    error => WebError::InternalError(format!("Failed to start AP: {error}")),
                })?;
            Ok(WebResponse::ok(status))
        })
        .await)
}

/// `POST /network/ap/stop` — Stop the AP hotspot.
#[instrument(name = "network-stop-ap", skip_all)]
async fn stop_ap(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<Arc<NetworkService>>,
) -> WebResult<RequestInput<WebResult<WebResponse<ApStatus>>>> {
    info!("AP stop requested");
    let input = arrival.fixed(())?;
    Ok(arrival
        .run_input(input, move |(), context| async move {
            let status = network
                .stop_ap(context)
                .await
                .map_err(|error| match error {
                    ng_gateway_error::NGError::WebError(error) => error,
                    error => WebError::InternalError(format!("Failed to stop AP: {error}")),
                })?;
            Ok(WebResponse::ok(status))
        })
        .await)
}
