//! Network configuration REST API handlers.
//!
//! Phase 1: interface enumeration and capabilities detection.
//! Phase 2: interface IP configuration (DNS is per-interface via `IpConfig`).
//! Phase 3: Wi-Fi scanning and connection.
//! Phase 4: AP hotspot management.

mod projection;

use self::projection::NetworkBody;
use crate::{
    extractors::ValidatedJson,
    ingress::{RequestArrival, RequestJson},
    middleware::RequestContext,
    rbac::has_any_role,
    response::{error::WebError, WebResponse, WebResult},
};
use actix_web::{http::Method, web};
use ng_gateway_contracts::management::network::request::{
    ConfigureApRequest, ConfigureInterfaceRequest, InterfaceNamePath, IpConfigRequest,
    WifiConnectRequest, WifiDisconnectRequest, WifiInterfaceQuery, WifiUuidPath,
};
use ng_gateway_domain::{
    domain::network::{
        self as commands, ApStatus, ForgetWifiRequest, NetworkCapabilities, NetworkInterfaceDetail,
        NetworkInterfaceSummary, SavedWifiConnection, WifiConnectPreflight, WifiScanResult,
        WifiStaStatus, WiredStatus,
    },
    error::{rbac::RBACError, NGError},
    ports::network::NetworkManagement,
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
    PermChecker,
};
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/network";

type NetworkReply<T> = WebResult<RequestInput<WebResult<WebResponse<NetworkBody<T>>>>>;

/// Configure network routes.
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg
        // Phase 1: Discovery
        .route(
            "/interfaces",
            web::get().to(crate::response::handler::RetainedHandler(list_interfaces)),
        )
        .route(
            "/interfaces/{name}",
            web::get().to(crate::response::handler::RetainedHandler(get_interface)),
        )
        .route(
            "/capabilities",
            web::get().to(crate::response::handler::RetainedHandler(get_capabilities)),
        )
        // Aggregated status (best-interface selection by backend)
        .route(
            "/wired/status",
            web::get().to(crate::response::handler::RetainedHandler(wired_status)),
        )
        // Phase 2: Interface configuration
        .route(
            "/interfaces/{name}",
            web::put().to(crate::response::handler::RetainedHandler(
                configure_interface,
            )),
        )
        // Phase 3: Wi-Fi
        .route(
            "/wifi/scan",
            web::get().to(crate::response::handler::RetainedHandler(scan_wifi)),
        )
        .route(
            "/wifi/preflight",
            web::post().to(crate::response::handler::RetainedHandler(
                wifi_connect_preflight,
            )),
        )
        .route(
            "/wifi/connect",
            web::post().to(crate::response::handler::RetainedHandler(connect_wifi)),
        )
        .route(
            "/wifi/disconnect",
            web::post().to(crate::response::handler::RetainedHandler(disconnect_wifi)),
        )
        .route(
            "/wifi/status",
            web::get().to(crate::response::handler::RetainedHandler(wifi_status)),
        )
        .route(
            "/wifi/saved",
            web::get().to(crate::response::handler::RetainedHandler(list_saved_wifi)),
        )
        .route(
            "/wifi/saved/{uuid}",
            web::delete().to(crate::response::handler::RetainedHandler(forget_wifi)),
        )
        // Phase 4: AP Hotspot
        .route(
            "/ap",
            web::get().to(crate::response::handler::RetainedHandler(get_ap_status)),
        )
        .route(
            "/ap",
            web::put().to(crate::response::handler::RetainedHandler(configure_ap)),
        )
        .route(
            "/ap/start",
            web::post().to(crate::response::handler::RetainedHandler(start_ap)),
        )
        .route(
            "/ap/stop",
            web::post().to(crate::response::handler::RetainedHandler(stop_ap)),
        );
}

/// Initialize RBAC rules for network module (admin only).
#[instrument(name = "init-network-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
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
    network: web::Data<dyn NetworkManagement>,
) -> NetworkReply<Vec<NetworkInterfaceSummary>> {
    let input = arrival.fixed(())?;
    Ok(arrival
        .run_input(input, move |(), receiving| async move {
            let interfaces =
                network
                    .list_interfaces(receiving)
                    .await
                    .map_err(|error| match error {
                        NGError::NetworkAdmission(error) => error.into(),
                        error => {
                            WebError::InternalError(format!("Failed to list interfaces: {error}"))
                        }
                    })?;
            // The actual receiving credit is shared with this accepted operation's outer response.
            Ok(WebResponse::ok(NetworkBody(interfaces.into_parts().value)))
        })
        .await)
}

/// `GET /network/interfaces/{name}` — Get detailed interface info.
#[instrument(name = "network-get-interface", skip(_ctx, arrival, network), fields(name = %path.name))]
async fn get_interface(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<dyn NetworkManagement>,
    path: web::Path<InterfaceNamePath>,
) -> WebResult<RequestInput<WebResult<WebResponse<NetworkBody<NetworkInterfaceDetail>>>>> {
    let input = arrival.copy_input(&path.name)?;
    Ok(arrival
        .run_input(input, move |name, receiving| async move {
            let detail =
                network
                    .get_interface(&name, receiving)
                    .await
                    .map_err(|error| match error {
                        NGError::NetworkAdmission(error) => error.into(),
                        error => WebError::NotFound(format!("Interface '{name}': {error}")),
                    })?;
            Ok(WebResponse::ok(NetworkBody(detail.into_parts().value)))
        })
        .await)
}

/// `GET /network/capabilities` — Detect platform capabilities.
#[instrument(name = "network-capabilities", skip_all)]
async fn get_capabilities(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<dyn NetworkManagement>,
) -> WebResult<RequestInput<WebResult<WebResponse<NetworkBody<NetworkCapabilities>>>>> {
    let input = arrival.fixed(())?;
    Ok(arrival
        .run_input(input, move |(), context| async move {
            let caps = network
                .capabilities(context)
                .await
                .map_err(|error| match error {
                    NGError::NetworkAdmission(error) => error.into(),
                    error => {
                        WebError::InternalError(format!("Failed to detect capabilities: {error}"))
                    }
                })?;
            Ok(WebResponse::ok(NetworkBody(caps.into_parts().value)))
        })
        .await)
}

/// `GET /network/wired/status` — Best wired interface with enriched status.
#[instrument(name = "network-wired-status", skip_all)]
async fn wired_status(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<dyn NetworkManagement>,
) -> WebResult<RequestInput<WebResult<WebResponse<NetworkBody<WiredStatus>>>>> {
    let input = arrival.fixed(())?;
    Ok(arrival
        .run_input(input, move |(), receiving| async move {
            let status = network
                .wired_status(receiving)
                .await
                .map_err(|error| match error {
                    NGError::NetworkAdmission(error) => error.into(),
                    error => {
                        WebError::InternalError(format!("Failed to get wired status: {error}"))
                    }
                })?;
            Ok(WebResponse::ok(NetworkBody(status.into_parts().value)))
        })
        .await)
}

// ─── Phase 2: Interface Configuration ───

/// Move a decoded addressing selection into the platform command.
fn ip_command(request: IpConfigRequest) -> commands::IpConfig {
    match request {
        IpConfigRequest::Dhcp {
            dns,
            search_domains,
        } => commands::IpConfig::Dhcp {
            dns,
            search_domains,
        },
        IpConfigRequest::Static(config) => commands::IpConfig::Static {
            config: commands::StaticIpConfig {
                ip_address: config.ip_address,
                prefix_length: config.prefix_length,
                gateway: config.gateway,
                dns: config.dns,
                search_domains: config.search_domains,
            },
        },
        IpConfigRequest::Disabled {} => commands::IpConfig::Disabled,
    }
}

/// Reuse the already admitted credential and configuration backing.
fn wifi_command(request: WifiConnectRequest) -> commands::WifiConnectRequest {
    commands::WifiConnectRequest {
        ssid: request.ssid,
        password: request.password,
        bssid: request.bssid,
        hidden: request.hidden,
        interface_name: request.interface_name,
        ip_config: request.ip_config.map(ip_command),
    }
}

/// `PUT /network/interfaces/{name}` — Configure interface IP settings.
#[instrument(name = "network-configure-interface", skip(_ctx, arrival, network, payload), fields(name = %path.name))]
async fn configure_interface(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<dyn NetworkManagement>,
    path: web::Path<InterfaceNamePath>,
    payload: ValidatedJson<ConfigureInterfaceRequest>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = payload
        .into_inner()
        .map(|input| commands::ConfigureInterfaceRequest {
            ip_config: ip_command(input.ip_config),
        });
    arrival
        .run_input(input, move |config, context| async move {
            let config = context.map(|()| config);
            network
                .configure_interface(&path.name, &config)
                .await
                .map_err(|error| match error {
                    NGError::NetworkAdmission(error) => error.into(),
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
#[instrument(name = "network-wifi-scan", skip_all)]
async fn scan_wifi(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<dyn NetworkManagement>,
    query: web::Query<WifiInterfaceQuery>,
) -> WebResult<RequestInput<WebResult<WebResponse<NetworkBody<WifiScanResult>>>>> {
    let input = arrival.copy_input(&query.interface)?;
    Ok(arrival
        .run_input(input, move |interface, receiving| async move {
            let result = network
                .scan_wifi_result(interface.as_deref(), receiving)
                .await?;
            Ok(WebResponse::ok(NetworkBody(result.into_parts().value)))
        })
        .await)
}

/// `POST /network/wifi/preflight` — Pre-flight check for Wi-Fi connect.
///
/// Returns side-effect information (AP stop, connection loss) so the frontend
/// can display an appropriate confirmation dialog before calling `/wifi/connect`.
#[instrument(name = "network-wifi-preflight", skip(_ctx, arrival, network, payload))]
async fn wifi_connect_preflight(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<dyn NetworkManagement>,
    payload: ValidatedJson<WifiConnectRequest>,
) -> RequestInput<WebResult<WebResponse<RequestInput<NetworkBody<WifiConnectPreflight>>>>> {
    arrival
        .run_input(
            payload.into_inner().map(wifi_command),
            move |request, context| async move {
                let request = context.map(|()| request);
                let result = network
                    .wifi_connect_preflight(&request)
                    .await
                    .map_err(|error| match error {
                        NGError::NetworkAdmission(error) => error.into(),
                        error => {
                            WebError::InternalError(format!("Wi-Fi preflight failed: {error}"))
                        }
                    })?;
                Ok(WebResponse::ok(result.map(NetworkBody)))
            },
        )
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
    network: web::Data<dyn NetworkManagement>,
    payload: ValidatedJson<WifiConnectRequest>,
) -> RequestInput<WebResult<WebResponse<NetworkBody<WifiStaStatus>>>> {
    arrival
        .run_input(
            payload.into_inner().map(wifi_command),
            move |request, context| async move {
                let request = context.map(|()| request);
                let status = network
                    .connect_wifi(request)
                    .await
                    .map_err(|error| match error {
                        NGError::NetworkAdmission(error) => error.into(),
                        NGError::DataAdmission => WebError::TooManyRequests,
                        error => WebError::BadRequest(format!("Wi-Fi connect failed: {error}")),
                    })?;
                Ok(WebResponse::ok(NetworkBody(status.into_parts().value)))
            },
        )
        .await
}

/// `POST /network/wifi/disconnect` — Disconnect Wi-Fi STA.
///
/// Accepts the optional interface and the requested automatic connection policy.
/// After disconnection, evaluates AP restore as a fallback management channel.
#[instrument(
    name = "network-wifi-disconnect",
    skip(_ctx, arrival, network, payload)
)]
async fn disconnect_wifi(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<dyn NetworkManagement>,
    payload: RequestJson<WifiDisconnectRequest>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = payload
        .into_inner()
        .map(|request| commands::WifiDisconnectRequest {
            interface_name: request.interface_name,
            disable_autoconnect: request.disable_autoconnect,
        });
    arrival
        .run_input(input, move |request, context| async move {
            let request = context.map(|()| request);
            network
                .disconnect_wifi(request)
                .await
                .map_err(|error| match error {
                    NGError::NetworkAdmission(error) => error.into(),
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
    network: web::Data<dyn NetworkManagement>,
    query: web::Query<WifiInterfaceQuery>,
) -> WebResult<RequestInput<WebResult<WebResponse<NetworkBody<WifiStaStatus>>>>> {
    let input = arrival.copy_input(&query.interface)?;
    Ok(arrival
        .run_input(input, move |interface, receiving| async move {
            let status = network
                .wifi_sta_status(interface.as_deref(), receiving)
                .await
                .map_err(|error| match error {
                    NGError::NetworkAdmission(error) => error.into(),
                    error => {
                        WebError::InternalError(format!("Failed to get Wi-Fi status: {error}"))
                    }
                })?;
            Ok(WebResponse::ok(NetworkBody(status.into_parts().value)))
        })
        .await)
}

/// `GET /network/wifi/saved` — List saved Wi-Fi connection profiles.
#[instrument(name = "network-wifi-saved", skip_all)]
async fn list_saved_wifi(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<dyn NetworkManagement>,
) -> NetworkReply<Vec<SavedWifiConnection>> {
    let input = arrival.fixed(())?;
    Ok(arrival
        .run_input(input, move |(), receiving| async move {
            let saved = network
                .list_saved_wifi_connections(receiving)
                .await
                .map_err(|error| match error {
                    NGError::NetworkAdmission(error) => error.into(),
                    error => {
                        WebError::InternalError(format!("Failed to list saved Wi-Fi: {error}"))
                    }
                })?;
            Ok(WebResponse::ok(NetworkBody(saved.into_parts().value)))
        })
        .await)
}

/// `DELETE /network/wifi/saved/{uuid}` — Forget a saved Wi-Fi connection.
#[instrument(name = "network-wifi-forget", skip(_ctx, arrival, network), fields(uuid = %path.uuid))]
async fn forget_wifi(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<dyn NetworkManagement>,
    path: web::Path<WifiUuidPath>,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = arrival
        .copy_input(&path.uuid)?
        .map(|uuid| ForgetWifiRequest { uuid });
    Ok(arrival
        .run_input(input, move |request, context| async move {
            let request = context.map(|()| request);
            network
                .forget_wifi(request)
                .await
                .map_err(|error| match error {
                    NGError::NetworkAdmission(error) => error.into(),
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
    network: web::Data<dyn NetworkManagement>,
) -> WebResult<RequestInput<WebResult<WebResponse<NetworkBody<ApStatus>>>>> {
    let input = arrival.fixed(())?;
    Ok(arrival
        .run_input(input, move |(), context| async move {
            let status = network
                .ap_status(&context)
                .await
                .map_err(|error| match error {
                    NGError::NetworkAdmission(error) => error.into(),
                    error => WebError::InternalError(format!("Failed to get AP status: {error}")),
                })?;
            Ok(WebResponse::ok(NetworkBody(status)))
        })
        .await)
}

/// `PUT /network/ap` — Configure AP hotspot.
#[instrument(name = "network-configure-ap", skip(_ctx, arrival, network, payload))]
async fn configure_ap(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<dyn NetworkManagement>,
    payload: ValidatedJson<ConfigureApRequest>,
) -> RequestInput<WebResult<WebResponse<NetworkBody<ApStatus>>>> {
    let input = payload
        .into_inner()
        .map(|request| commands::ConfigureApRequest {
            ssid: request.ssid,
            password: request.password,
            channel: request.channel,
            country_code: request.country_code,
            restart: request.restart,
        });
    arrival
        .run_input(input, move |config, context| async move {
            let config = context.map(|()| config);
            let status = network
                .configure_ap(config)
                .await
                .map_err(|error| match error {
                    NGError::NetworkAdmission(error) => error.into(),
                    error => WebError::InternalError(format!("Failed to configure AP: {error}")),
                })?;
            Ok(WebResponse::ok(NetworkBody(status)))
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
    network: web::Data<dyn NetworkManagement>,
) -> WebResult<RequestInput<WebResult<WebResponse<NetworkBody<ApStatus>>>>> {
    info!("AP start requested");
    let input = arrival.fixed(())?;
    Ok(arrival
        .run_input(input, move |(), context| async move {
            let status = network
                .start_ap(context)
                .await
                .map_err(|error| match error {
                    NGError::NetworkAdmission(error) => error.into(),
                    error => WebError::InternalError(format!("Failed to start AP: {error}")),
                })?;
            Ok(WebResponse::ok(NetworkBody(status)))
        })
        .await)
}

/// `POST /network/ap/stop` — Stop the AP hotspot.
#[instrument(name = "network-stop-ap", skip_all)]
async fn stop_ap(
    _ctx: RequestContext,
    arrival: RequestArrival,
    network: web::Data<dyn NetworkManagement>,
) -> WebResult<RequestInput<WebResult<WebResponse<NetworkBody<ApStatus>>>>> {
    info!("AP stop requested");
    let input = arrival.fixed(())?;
    Ok(arrival
        .run_input(input, move |(), context| async move {
            let status = network
                .stop_ap(context)
                .await
                .map_err(|error| match error {
                    NGError::NetworkAdmission(error) => error.into(),
                    error => WebError::InternalError(format!("Failed to stop AP: {error}")),
                })?;
            Ok(WebResponse::ok(NetworkBody(status)))
        })
        .await)
}
