//! Linux network manager using NetworkManager D-Bus API (`zbus`).
//!
//! This is the primary production implementation providing full network management:
//! - Interface enumeration via `org.freedesktop.NetworkManager.GetDevices()`
//! - Wi-Fi scanning via `Device.Wireless.RequestScan()` + `GetAllAccessPoints()`
//! - Wi-Fi connection via `AddAndActivateConnection()`
//! - Interface configuration via connection profile updates
//! - AP hotspot management (Phase 4)
//!
//! All D-Bus operations are asynchronous via `zbus` + tokio runtime.

use super::{
    autoconnect::{AutoconnectJournal, PendingProfile},
    bus::NativeBus,
    hostapd::Client,
    ipv4_input::Ipv4Input,
    restore_input::RestoreInput,
    settings_data::{self, Ipv4Fingerprint, SavedConnections},
    settings_reply::{DecodeFailure, NativeReply, ReservedSettings, SettingsReply},
};
use crate::network::{
    ap_config::{self, current::CurrentApFiles, AP_CONFIG_DIR},
    ap_manager::ApServiceManager,
    capability::{
        aggregate_sta_ap_capability, detect_phy_capabilities, determine_ap_mode, resolve_phy_name,
    },
    platform::{
        nm_dbus::{
            active_conn_state, ap_sec, conn, dbus_method, device_state, device_type, iface,
            key_mgmt, method, object_path, prop, settings_path, wifi_mode,
        },
        PlatformNetworkManager,
    },
    receiving::NetworkFields,
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::network::{
        ApAction, ApMode, ApStatus, ConfigureApRequest, ForgetWifiRequest, InterfaceKind, IpConfig,
        IpMethod, Ipv4AddressInfo, Ipv4Config, Ipv6AddressInfo, Ipv6Config, LinkState,
        NetworkCapabilities, NetworkInterfaceDetail, NetworkInterfaceSummary, PlatformSupport,
        SavedWifiConnection, StaticIpConfig, WifiAccessPoint, WifiBand, WifiConnectPreflight,
        WifiConnectRequest, WifiDisconnectRequest, WifiMode, WifiSecurity, WifiStaStatus,
    },
    error::{network::NetworkError, NGError, NGResult},
    web::input::RequestInput,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Buffer, PreparedShared, Shared},
};
use std::{
    collections::{HashMap, HashSet},
    env,
    net::{IpAddr, Ipv4Addr},
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, sync::RwLock, time::sleep};
use tracing::{debug, info, warn};
use zbus::{proxy, ObjectPath, OwnedObjectPath, OwnedVariant, Variant};

// ─── D-Bus Proxy Definitions ───
//
// Note: `#[proxy]` macro attributes require string literals — we cannot
// use `iface::*` constants inside the macro invocation.

/// Proxy for `org.freedesktop.NetworkManager` root interface.
#[proxy(
    interface = "org.freedesktop.NetworkManager",
    default_service = "org.freedesktop.NetworkManager",
    default_path = "/org/freedesktop/NetworkManager"
)]
trait NetworkManager {
    fn get_devices(&self) -> zbus::Result<Vec<OwnedObjectPath>>;

    #[zbus(name = "ActivateConnection")]
    fn activate_connection(
        &self,
        connection: &ObjectPath<'_>,
        device: &ObjectPath<'_>,
        specific_object: &ObjectPath<'_>,
    ) -> zbus::Result<OwnedObjectPath>;

    #[zbus(name = "AddAndActivateConnection")]
    fn add_and_activate_connection(
        &self,
        connection: HashMap<&str, HashMap<&str, Variant<'_>>>,
        device: &ObjectPath<'_>,
        specific_object: &ObjectPath<'_>,
    ) -> zbus::Result<(OwnedObjectPath, OwnedObjectPath)>;

    #[zbus(name = "DeactivateConnection")]
    fn deactivate_connection(&self, active_connection: &ObjectPath<'_>) -> zbus::Result<()>;

    #[zbus(name = "GetDeviceByIpIface")]
    fn device_by_interface(&self, iface: &str) -> zbus::Result<OwnedObjectPath>;

    #[zbus(property)]
    fn version(&self) -> zbus::Result<String>;
}

/// Proxy for generic D-Bus properties access.
#[proxy(
    interface = "org.freedesktop.DBus.Properties",
    default_service = "org.freedesktop.NetworkManager"
)]
trait NMProperties {
    fn get(&self, interface_name: &str, property_name: &str) -> zbus::Result<OwnedVariant>;

    fn get_all(&self, interface_name: &str) -> zbus::Result<HashMap<String, OwnedVariant>>;
}

// ─── Linux-specific path and protocol constants ───

/// sysfs paths and statistic counter names.
mod sysfs {
    pub const NET_DIR: &str = "/sys/class/net";
    pub const STATISTICS_DIR: &str = "statistics";
    pub const RX_BYTES: &str = "rx_bytes";
    pub const TX_BYTES: &str = "tx_bytes";
    pub const RX_PACKETS: &str = "rx_packets";
    pub const TX_PACKETS: &str = "tx_packets";
    pub const RX_ERRORS: &str = "rx_errors";
    pub const TX_ERRORS: &str = "tx_errors";

    /// Build the full sysfs stat path for a given interface and counter.
    pub fn stat_path(iface: &str, stat: &str) -> String {
        format!("{NET_DIR}/{iface}/{STATISTICS_DIR}/{stat}")
    }
}

/// Runtime state directory for persisting transient data across restarts.
const RUNTIME_STATE_DIR: &str = "/run/ng-gateway";

/// File used to persist the stashed STA connection across gateway restarts.
const STA_RESTORE_PATH: &str = "/run/ng-gateway/sta-restore.json";
const AUTOCONNECT_RESTORE_PATH: &str = "/run/ng-gateway/sta-autoconnect-restore.json";
const AUTOCONNECT_RESTORE_TEMP: &str = "/run/ng-gateway/sta-autoconnect-restore.tmp";

/// Stashed STA connection info for restore-after-stop-AP in exclusive mode.
///
/// When starting AP in exclusive mode we disconnect STA; we save the NM connection
/// and device paths so we can reactivate via `ActivateConnection` when the user stops AP.
/// This is also persisted to disk so that a gateway restart does not lose the restore info.
///
/// In addition to the bare routing info, we capture a lightweight IPv4 fingerprint
/// from the NM profile at stash time. This is **not** a second source of truth —
/// the NM profile remains canonical — but it lets the restore path verify that the
/// connection was re-established with the expected IP strategy (static vs DHCP) and,
/// if not, trigger a corrective re-activation.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct StashedStaConnection {
    /// Settings connection path (org.freedesktop.NetworkManager.Settings.Connection).
    connection_path: String,
    /// Wi-Fi device path (org.freedesktop.NetworkManager.Device).
    device_path: String,
    /// Stable NM profile UUID — survives NM restarts and object-path renumbering.
    /// Used as a fallback locator when `connection_path` becomes stale.
    #[serde(default)]
    connection_uuid: Option<String>,
    /// Lightweight IPv4 fingerprint captured at stash time.
    /// Used for post-restore verification only — never written back to NM.
    #[serde(default)]
    ipv4_fingerprint: Option<Ipv4Fingerprint>,
}

impl StashedStaConnection {
    /// Persist to `/run/ng-gateway/sta-restore.json`.
    async fn persist(&self, original: &ByteBudget) -> NGResult<()> {
        struct Count(usize);
        impl std::io::Write for Count {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 = self
                    .0
                    .checked_add(bytes.len())
                    .ok_or(std::io::ErrorKind::OutOfMemory)?;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut count = Count(0);
        if let Err(error) = serde_json::to_writer(&mut count, self) {
            warn!(error = %error, "Failed to serialize STA restore info");
            return Ok(());
        }
        let _wire = original
            .reserve(count.0)
            .ok_or_else(|| NGError::network_admission(std::io::ErrorKind::OutOfMemory.into()))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(count.0)
            .map_err(|_| NGError::network_admission(std::io::ErrorKind::OutOfMemory.into()))?;
        if bytes.capacity() != count.0 {
            return Err(NGError::network_admission(
                std::io::ErrorKind::OutOfMemory.into(),
            ));
        }
        if let Err(error) = serde_json::to_writer(&mut bytes, self) {
            warn!(error = %error, "Failed to serialize STA restore info");
            return Ok(());
        }
        if let Err(error) = tokio::fs::create_dir_all(RUNTIME_STATE_DIR).await {
            warn!(error = %error, "Failed to create runtime state dir");
            return Ok(());
        }
        if let Err(error) = tokio::fs::write(STA_RESTORE_PATH, &bytes).await {
            warn!(error = %error, "Failed to persist STA restore info");
        }
        Ok(())
    }

    /// Load from disk (best-effort).
    async fn load(
        original: &ByteBudget,
        path: &Path,
    ) -> NGResult<Option<Shared<BackingOwner<Self, DataLease>>>> {
        let mut options = tokio::fs::OpenOptions::new();
        options.read(true);
        options.custom_flags(nix::libc::O_NONBLOCK);
        let mut file = match options.open(path).await {
            Ok(file) => file,
            Err(_) => return Ok(None),
        };
        let metadata = match file.metadata().await {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => return Ok(None),
        };
        let len = usize::try_from(metadata.len())
            .map_err(|_| NGError::network_admission(std::io::ErrorKind::OutOfMemory.into()))?;
        let maximum = len
            .checked_add(1)
            .ok_or_else(|| NGError::network_admission(std::io::ErrorKind::OutOfMemory.into()))?;
        let _working = original
            .reserve(maximum)
            .ok_or_else(|| NGError::network_admission(std::io::ErrorKind::OutOfMemory.into()))?;
        let retained = len
            .checked_mul(2)
            .and_then(|bytes| bytes.checked_add(std::mem::size_of::<Self>()))
            .ok_or_else(|| NGError::network_admission(std::io::ErrorKind::OutOfMemory.into()))?;
        let receiving = original
            .reserve(retained)
            .ok_or_else(|| NGError::network_admission(std::io::ErrorKind::OutOfMemory.into()))?;
        let prepared = PreparedShared::try_new(original).map_err(NGError::network_admission)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(maximum)
            .map_err(|_| NGError::network_admission(std::io::ErrorKind::OutOfMemory.into()))?;
        if bytes.capacity() != maximum {
            return Err(NGError::network_admission(
                std::io::ErrorKind::OutOfMemory.into(),
            ));
        }
        bytes.resize(maximum, 0);
        let mut read = 0;
        while read < maximum {
            match file.read(&mut bytes[read..]).await {
                Ok(0) => break,
                Ok(count) => read += count,
                Err(_) => return Ok(None),
            }
        }
        if read > len {
            return Err(NGError::network_admission(
                std::io::ErrorKind::OutOfMemory.into(),
            ));
        }
        let model = match serde_json::from_slice::<Self>(&bytes[..read]) {
            Ok(model) => model,
            Err(_) => return Ok(None),
        };
        prepared
            .initialize(BackingOwner::new(model, DataLease::from(receiving)))
            .map(Some)
            .map_err(NGError::network_admission)
    }

    /// Remove the persisted file.
    async fn remove() {
        let _ = tokio::fs::remove_file(STA_RESTORE_PATH).await;
    }
}

/// Linux network manager backed by NetworkManager D-Bus.
#[derive(Clone)]
pub struct LinuxNetworkManager {
    state: Shared<LinuxNetworkState>,
}

struct LinuxNetworkState {
    dbus_conn: NativeBus,
    /// Only existing bounded native jobs lock these synchronous operation/recovery guards.
    operation: Mutex<()>,
    autoconnect: tokio::sync::Mutex<AutoconnectJournal>,
    /// Original Web process data domain, shared with actual request receiving.
    original: ByteBudget,
    /// Validated deadlines and intent path are owned by the original process domain.
    probe: BackingOwner<ng_gateway_domain::settings::NetworkProbeSettings, ByteLease>,
    /// Scalar status limits travel by value; native work uses the original input domain.
    status: ng_gateway_domain::settings::NetworkStatusSettings,
    /// Service path data remains admitted in the original process; limits are startup-only.
    services: BackingOwner<ng_gateway_domain::settings::NetworkServiceSettings, ByteLease>,
    /// In exclusive mode, STA is disconnected before AP start; this holds the connection
    /// info for restore when the user stops AP.
    stashed_sta_for_restore: RwLock<Option<Shared<BackingOwner<StashedStaConnection, DataLease>>>>,
    /// Whether the most recent exclusive-mode STA restore attempt failed.
    ///
    /// Exposed via `ApStatus.sta_restore_failed` so the frontend can guide the
    /// user when AP stop succeeded but Wi-Fi management-channel recovery did not.
    sta_restore_failed: RwLock<bool>,
    /// Cached AP mode to avoid re-running expensive `detect_capabilities` on every
    /// `ap_status` call. Updated whenever `detect_capabilities` runs.
    cached_ap_mode: RwLock<Option<ApMode>>,
}

impl LinuxNetworkManager {
    /// Create a new instance by connecting to the system D-Bus.
    ///
    /// On startup, attempts to load any persisted STA restore info from a previous
    /// session (covers gateway restart while AP was running in exclusive mode).
    pub async fn new(
        original: ByteBudget,
        startup: &ng_gateway_domain::lifecycle::StartupContext,
        probe: &ng_gateway_domain::settings::NetworkProbeSettings,
        status: ng_gateway_domain::settings::NetworkStatusSettings,
        services: &ng_gateway_domain::settings::NetworkServiceSettings,
        bus: ng_gateway_domain::settings::NetworkBusSettings,
    ) -> NGResult<Self> {
        probe.validate()?;
        status.validate()?;
        services.validate()?;
        let mut service_credit = ByteLease::new(original.clone());
        let services = ng_gateway_domain::settings::NetworkServiceSettings {
            timeout_ms: services.timeout_ms,
            cleanup_timeout_ms: services.cleanup_timeout_ms,
            max_response_bytes: services.max_response_bytes,
            max_pending_events: services.max_pending_events,
            intent_path: settings_data::text(&mut service_credit, &services.intent_path)
                .map_err(NGError::network_admission)?,
        };
        let services = BackingOwner::new(services, service_credit);
        let mut probe_credit = ByteLease::new(original.clone());
        let probe = ng_gateway_domain::settings::NetworkProbeSettings {
            timeout_ms: probe.timeout_ms,
            cleanup_timeout_ms: probe.cleanup_timeout_ms,
            intent_path: settings_data::text(&mut probe_credit, &probe.intent_path)
                .map_err(NGError::network_admission)?,
        };
        let probe = BackingOwner::new(probe, probe_credit);
        let address = zbus::Address::system()
            .map_err(|_| NetworkError::DBusError("Invalid native system bus address".into()))?;
        let dbus_conn = NativeBus::connect(&original, startup, bus, address).await?;

        let stashed = StashedStaConnection::load(&original, Path::new(STA_RESTORE_PATH)).await?;
        if stashed.is_some() {
            info!("Loaded persisted STA restore info from previous session");
        }

        info!("Connected to system D-Bus for NetworkManager");
        let recovery_pending = match tokio::fs::metadata(AUTOCONNECT_RESTORE_PATH).await {
            Ok(metadata) => metadata.len() != 2,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                warn!(error = %error, "Cannot inspect pending autoconnect recovery");
                true
            }
        };
        let storage = original.clone();
        let state = Shared::try_new(&storage, move || LinuxNetworkState {
            dbus_conn,
            operation: Mutex::new(()),
            autoconnect: tokio::sync::Mutex::new(AutoconnectJournal::new(&original)),
            original,
            probe,
            status,
            services,
            stashed_sta_for_restore: RwLock::new(stashed),
            sta_restore_failed: RwLock::new(recovery_pending),
            cached_ap_mode: RwLock::new(None),
        })
        .map_err(NGError::network_admission)?;
        Ok(Self { state })
    }

    /// Read only inside the accepted native callback; internal AP operations do not nest slots.
    async fn read_capabilities(
        &self,
        receiving: &RequestInput<()>,
    ) -> NGResult<RequestInput<NetworkCapabilities>> {
        receiving.check().map_err(NGError::network_admission)?;
        if !receiving
            .origin()
            .allocation_budget()
            .is_same_domain(&self.state.original)
        {
            return Err(NGError::network_admission(
                std::io::ErrorKind::InvalidInput.into(),
            ));
        }
        let original = receiving.origin().allocation_budget();
        let version = self
            .state
            .dbus_conn
            .call_method(
                Some(iface::NM),
                object_path::ROOT,
                Some(iface::PROPERTIES),
                dbus_method::GET,
                &(iface::NM, prop::VERSION),
            )
            .await;
        receiving.check().map_err(NGError::network_admission)?;
        let nm_version = match version {
            Ok(reply) => match NativeReply::<OwnedVariant>::receive(original, &reply.body())? {
                Some(value) => match value.downcast_ref::<&str>() {
                    Ok(text) => Some(
                        receiving
                            .derive(|| {
                                let mut credit = ByteLease::new(original.clone());
                                let value = settings_data::text(&mut credit, text)?;
                                Ok((value, credit))
                            })
                            .map_err(NGError::network_admission)?
                            .into_parts()
                            .value,
                    ),
                    Err(_) => None,
                },
                None => None,
            },
            Err(_) => None,
        };
        let nm_available = nm_version.is_some();
        let mut wireless_interfaces = Vec::new();
        if nm_available {
            receiving.check().map_err(NGError::network_admission)?;
            let devices = self
                .state
                .dbus_conn
                .call_method(
                    Some(iface::NM),
                    object_path::ROOT,
                    Some(iface::NM),
                    dbus_method::GET_DEVICES,
                    &(),
                )
                .await;
            receiving.check().map_err(NGError::network_admission)?;
            let devices = match devices {
                Ok(reply) => NativeReply::<Vec<OwnedObjectPath>>::receive(original, &reply.body())?,
                Err(_) => None,
            };
            if let Some(devices) = devices {
                // Count/receive paths before allocation; admit the complete possible output rows.
                let mut rows = ng_gateway_runtime::allocation::Buffer::try_with_capacity(
                    original,
                    devices.len(),
                )
                .map_err(NGError::network_admission)?;
                for path in devices.iter() {
                    receiving.check().map_err(NGError::network_admission)?;
                    let properties = self
                        .state
                        .dbus_conn
                        .call_method(
                            Some(iface::NM),
                            path.as_str(),
                            Some(iface::PROPERTIES),
                            dbus_method::GET_ALL,
                            &(iface::DEVICE),
                        )
                        .await;
                    receiving.check().map_err(NGError::network_admission)?;
                    let properties = match properties {
                        Ok(reply) => NativeReply::<HashMap<String, OwnedVariant>>::receive(
                            original,
                            &reply.body(),
                        )?,
                        Err(_) => None,
                    };
                    let Some(properties) = properties else {
                        continue;
                    };
                    if properties
                        .get(prop::DEVICE_TYPE)
                        .and_then(|value| value.downcast_ref::<u32>().ok())
                        != Some(device_type::WIFI)
                    {
                        continue;
                    }
                    let name = properties
                        .get(prop::INTERFACE)
                        .and_then(|value| value.downcast_ref::<&str>().ok())
                        .unwrap_or_default();
                    if let Some(phy) = resolve_phy_name(receiving, name)? {
                        if let Some(cap) =
                            detect_phy_capabilities(receiving, name, &phy, &self.state.probe)
                                .await?
                        {
                            rows.try_push_with(|| cap)
                                .map_err(NGError::network_admission)?;
                        }
                    }
                }
                wireless_interfaces = rows
                    .transfer(receiving.storage_credit())
                    .map_err(NGError::network_admission)?;
            }
        }

        let has_wifi = !wireless_interfaces.is_empty();
        let sta_ap = aggregate_sta_ap_capability(&wireless_interfaces);
        let ap_mode = determine_ap_mode(&wireless_interfaces, sta_ap);
        let can_manage_ap = !matches!(ap_mode, ApMode::Unavailable);

        receiving
            .reserve("linux".len() + env::consts::ARCH.len())
            .map_err(NGError::network_admission)?;
        let value = NetworkCapabilities {
            platform: if nm_available {
                PlatformSupport::Full
            } else {
                PlatformSupport::Unavailable
            },
            os: "linux".to_string(),
            arch: env::consts::ARCH.to_string(),
            network_manager_available: nm_available,
            network_manager_version: nm_version,
            can_configure_interfaces: nm_available,
            can_scan_wifi: nm_available && has_wifi,
            can_connect_wifi: nm_available && has_wifi,
            can_manage_ap,
            ap_mode,
            sta_ap_capability: sta_ap,
            wireless_interfaces,
        };
        let result = receiving.context().map(|()| value);
        let mut cached = self.state.cached_ap_mode.write().await;
        receiving.check().map_err(NGError::network_admission)?;
        *cached = Some(ap_mode);
        Ok(result)
    }

    /// Inspect AP status inside an already accepted native operation without recursive ownership.
    async fn read_ap_status(&self, context: &RequestInput<()>) -> NGResult<ApStatus> {
        context.check().map_err(NGError::network_admission)?;
        // Use locally cached ap_mode to avoid expensive detect_capabilities on every call.
        // Falls back to a fresh detection if no cached value exists.
        let ap_mode = {
            let cached = self.state.cached_ap_mode.read().await;
            match *cached {
                Some(mode) => mode,
                None => {
                    drop(cached);
                    let caps = match self.read_capabilities(context).await {
                        Ok(caps) => Some(caps),
                        Err(
                            error @ (NGError::NetworkAdmission(_)
                            | NGError::DataAdmission
                            | NGError::ApFile(_)
                            | NGError::ApChange(_)
                            | NGError::ApService(_)
                            | NGError::ApServiceFault(_)
                            | NGError::NetworkProbe(_)
                            | NGError::ServiceUnavailable),
                        ) => return Err(error),
                        Err(_) => None,
                    };
                    caps.map(|c| c.ap_mode).unwrap_or(ApMode::Unavailable)
                }
            }
        };
        let sta_will_disconnect = ap_mode == ApMode::Exclusive;
        let sta_restore_failed = *self.state.sta_restore_failed.read().await;

        let mut mgr =
            ApServiceManager::receive(context, &self.state.dbus_conn, &self.state.services)?;
        let svc_status = mgr.status().await?;

        context.check().map_err(NGError::network_admission)?;
        if !svc_status.ap_broadcasting() {
            return Ok(ApStatus {
                active: false,
                interface_name: None,
                ssid: None,
                band: None,
                channel: None,
                frequency: None,
                security: None,
                connected_clients: None,
                ip_address: None,
                prefix_length: None,
                ap_mode,
                sta_will_disconnect,
                sta_restore_failed,
            });
        }

        let current = CurrentApFiles::read(context, AP_CONFIG_DIR)?;
        let mut status = current
            .status(context, ap_mode, sta_restore_failed)
            .map_err(NGError::network_admission)?
            .into_parts()
            .value;
        drop(current);
        status.connected_clients = Client::read(
            context,
            status.interface_name.as_deref().unwrap_or_default(),
            self.state.status,
        )
        .await?;
        context.check().map_err(NGError::network_admission)?;
        Ok(status)
    }

    async fn start_ap_inner(&self, context: &RequestInput<()>) -> NGResult<ApStatus> {
        self.recover_pending_autoconnect().await?;
        info!("Starting AP hotspot...");

        let mut mgr =
            ApServiceManager::receive(context, &self.state.dbus_conn, &self.state.services)?;
        let caps = self.read_capabilities(context).await?;
        if !caps.can_manage_ap {
            return Err(NetworkError::ApError(
                "AP management is not available on this hardware".into(),
            )
            .into());
        }

        self.synchronize_ap_files(context, &caps).await?;

        let is_exclusive = caps.ap_mode == ApMode::Exclusive;

        // In exclusive mode, stash the current STA connection info so we can
        // restore it when the user stops AP later. We do NOT disconnect STA
        // here — ap-setup.sh handles the full interface lifecycle:
        //   release from NM → down → set type __ap → up → assign IP
        // Doing a D-Bus DeactivateConnection here would race with the shell
        // script's nmcli operations and leave the interface in an inconsistent
        // state.
        if is_exclusive {
            let mut restore_failed = self.state.sta_restore_failed.write().await;
            *restore_failed = false;
            drop(restore_failed);

            info!("Exclusive mode: stashing STA connection for later restore");
            if let Some(stashed) = self.stash_active_sta_connection().await? {
                stashed.persist(&self.state.original).await?;
                let mut guard = self.state.stashed_sta_for_restore.write().await;
                *guard = Some(stashed);
            }
        }

        match mgr.start_all().await {
            Ok(()) => {
                info!("AP hotspot started");
                let status = match self.read_ap_status(context).await {
                    Ok(status) => status,
                    Err(primary) => {
                        mgr.rollback().await?;
                        return Err(primary);
                    }
                };
                if let Err(primary) = mgr.commit().await {
                    mgr.rollback().await?;
                    return Err(primary);
                }
                Ok(status)
            }
            Err(e) => {
                tracing::error!(error = %e, "AP service stack failed to start");
                if let Err(cleanup) = mgr.rollback().await {
                    *self.state.sta_restore_failed.write().await = true;
                    return Err(cleanup);
                }
                if is_exclusive {
                    warn!("Rolling back confirmed AP scope and restoring STA");
                    // Force interface back to managed mode via the teardown script,
                    // then restore the previous STA connection.
                    if let Err(cleanup) = self.force_restore_wifi_interface(context).await {
                        *self.state.sta_restore_failed.write().await = true;
                        warn!(error = %cleanup, "Interface rollback did not complete; native ownership remains fenced");
                        return Err(e);
                    }
                    if let Err(restore_error) = self.restore_stashed_sta_connection(context).await {
                        warn!(error = %restore_error, "STA rollback failed after AP startup failure");
                    }
                }
                Err(e)
            }
        }
    }

    async fn stop_ap_inner(&self, context: &RequestInput<()>) -> NGResult<ApStatus> {
        self.recover_pending_autoconnect().await?;
        info!("Stopping AP hotspot...");

        let mut mgr =
            ApServiceManager::receive(context, &self.state.dbus_conn, &self.state.services)?;
        mgr.stop_all().await?;
        mgr.commit().await?;

        // In exclusive mode, restore the previously disconnected STA connection
        // and clean up the persisted restore file.
        //
        // ap-teardown.sh (ExecStop) handles low-level restoration: switching the
        // interface back to managed type and handing it to NM. We wait briefly
        // for NM to re-discover the interface, then activate the stashed connection.
        self.restore_stashed_sta_connection(context).await?;

        info!("AP hotspot stopped");
        self.read_ap_status(context).await
    }

    /// Create the NM root proxy.
    async fn nm_proxy(&self) -> NGResult<NetworkManagerProxy<'_>> {
        NetworkManagerProxy::new(&self.state.dbus_conn)
            .await
            .map_err(|e| NetworkError::NetworkManagerUnavailable(e.to_string()).into())
    }

    /// Create a properties proxy for a given object path.
    async fn props_proxy(&self, path: &ObjectPath<'_>) -> NGResult<NMPropertiesProxy<'_>> {
        NMPropertiesProxy::builder(&self.state.dbus_conn)
            .path(path.to_owned())
            .build()
            .await
            .map_err(|e| {
                NetworkError::DBusError(format!("Failed to create props proxy: {e}")).into()
            })
    }

    /// Read a single property via the generic Properties interface.
    async fn get_property(
        &self,
        path: &ObjectPath<'_>,
        iface: &str,
        prop: &str,
    ) -> NGResult<OwnedVariant> {
        let proxy = self.props_proxy(path).await?;
        proxy.get(iface, prop).await.map_err(|e| {
            NetworkError::DBusError(format!("Failed to read {iface}.{prop}: {e}")).into()
        })
    }

    /// Receive an optional GetAll reply under the scan's original byte budget.
    async fn received_properties(
        &self,
        path: &ObjectPath<'_>,
        interface: &str,
        receiving: &RequestInput<()>,
    ) -> NGResult<Option<NativeReply<HashMap<String, OwnedVariant>>>> {
        receiving.check().map_err(NGError::network_admission)?;
        let reply = self
            .state
            .dbus_conn
            .call_method(
                Some(iface::NM),
                path.as_str(),
                Some(iface::PROPERTIES),
                dbus_method::GET_ALL,
                &(interface),
            )
            .await;
        receiving.check().map_err(NGError::network_admission)?;
        match reply {
            Ok(reply) => {
                NativeReply::receive(receiving.origin().allocation_budget(), &reply.body())
            }
            Err(error) => {
                debug!(%path, %interface, %error, "NetworkManager properties unavailable during Wi-Fi scan");
                Ok(None)
            }
        }
    }

    /// Read all properties of an interface on an object.
    async fn get_all_properties(
        &self,
        path: &ObjectPath<'_>,
        iface: &str,
    ) -> NGResult<HashMap<String, OwnedVariant>> {
        let proxy = self.props_proxy(path).await?;
        proxy.get_all(iface).await.map_err(|e| {
            NetworkError::DBusError(format!("Failed to read all props of {iface}: {e}")).into()
        })
    }

    /// Build a `NetworkInterfaceSummary` from a NM device object path.
    async fn build_interface_summary(
        &self,
        device_path: &OwnedObjectPath,
    ) -> NGResult<Option<NetworkInterfaceSummary>> {
        let device_path_ref = ObjectPath::try_from(device_path.as_str())
            .map_err(|e| NetworkError::DBusError(format!("Invalid device path: {e}")))?;
        let dev_props = self
            .get_all_properties(&device_path_ref, iface::DEVICE)
            .await?;

        let iface_name = prop::<String>(&dev_props, prop::INTERFACE).unwrap_or_default();
        if iface_name.is_empty() {
            return Ok(None);
        }

        let device_type = prop::<u32>(&dev_props, prop::DEVICE_TYPE).unwrap_or(0);
        let kind = nm_device_kind(device_type);

        // Skip loopback and unrecognized virtual interfaces.
        if kind == InterfaceKind::Loopback {
            return Ok(None);
        }

        let state = prop::<u32>(&dev_props, prop::STATE).unwrap_or(0);
        let link_state = nm_link_state(state);

        let mac_address = prop::<String>(&dev_props, prop::HW_ADDRESS);
        let speed_mbps = prop::<u32>(&dev_props, prop::SPEED).filter(|&s| s > 0);
        let _mtu = prop::<u32>(&dev_props, prop::MTU);
        let _driver = prop::<String>(&dev_props, prop::DRIVER);

        // IPv4 config
        let ipv4 = if state == device_state::ACTIVATED {
            match self.read_ipv4_config(&dev_props).await {
                Err(error @ NGError::NetworkAdmission(_)) => return Err(error),
                native => native.ok(),
            }
        } else {
            None
        };

        // IPv6 config
        let ipv6 = if state == device_state::ACTIVATED {
            match self.read_ipv6_config(&dev_props).await {
                Err(error @ NGError::NetworkAdmission(_)) => return Err(error),
                native => native.ok(),
            }
        } else {
            None
        };

        // Wi-Fi specific properties
        let (wifi_mode, connected_ssid, ap_ssid, signal_dbm, signal_quality) =
            if kind == InterfaceKind::Wifi && state >= device_state::DISCONNECTED {
                self.read_wifi_info(&device_path_ref, state)
                    .await
                    .unwrap_or_default()
            } else {
                Default::default()
            };

        // Traffic stats from /sys/class/net
        let (rx_bytes, tx_bytes) = read_sysfs_traffic(&iface_name).await;

        Ok(Some(NetworkInterfaceSummary {
            name: iface_name,
            display_name: None,
            kind,
            link_state,
            mac_address,
            ipv4,
            ipv6,
            wifi_mode,
            connected_ssid,
            ap_ssid,
            signal_dbm,
            signal_quality,
            speed_mbps,
            rx_bytes,
            tx_bytes,
        }))
    }

    /// Read IPv4 configuration from the device's Ip4Config object.
    ///
    /// Resolves the actual IP method (DHCP / Static / Disabled) from the active
    /// NM connection profile rather than guessing.
    async fn read_ipv4_config(
        &self,
        dev_props: &HashMap<String, OwnedVariant>,
    ) -> NGResult<Ipv4Config> {
        let config_path = prop_object_path(dev_props, prop::IP4_CONFIG)
            .ok_or(NetworkError::ConfigError("No Ip4Config path".to_string()))?;

        if config_path.as_str() == "/" {
            return Err(NetworkError::ConfigError("Ip4Config is /".to_string()).into());
        }

        let config_path_ref = ObjectPath::try_from(config_path.as_str())
            .map_err(|e| NetworkError::DBusError(format!("Invalid Ip4Config path: {e}")))?;

        let ip4_props = self
            .get_all_properties(&config_path_ref, iface::IP4_CONFIG)
            .await?;

        let addresses = parse_nm_ip4_addresses(&ip4_props);
        let gateway =
            prop::<String>(&ip4_props, prop::GATEWAY).and_then(|s| s.parse::<IpAddr>().ok());
        let dns = parse_nm_nameservers(&ip4_props);
        let search_domains = parse_nm_search_domains(&ip4_props);

        let method = self.resolve_ip_method(dev_props, conn::IPV4).await?;

        Ok(Ipv4Config {
            addresses,
            gateway,
            dns,
            search_domains,
            method,
        })
    }

    /// Read IPv6 configuration from the device's Ip6Config object.
    async fn read_ipv6_config(
        &self,
        dev_props: &HashMap<String, OwnedVariant>,
    ) -> NGResult<Ipv6Config> {
        let config_path = prop_object_path(dev_props, prop::IP6_CONFIG)
            .ok_or(NetworkError::ConfigError("No Ip6Config path".to_string()))?;

        if config_path.as_str() == "/" {
            return Err(NetworkError::ConfigError("Ip6Config is /".to_string()).into());
        }

        let config_path_ref = ObjectPath::try_from(config_path.as_str())
            .map_err(|e| NetworkError::DBusError(format!("Invalid Ip6Config path: {e}")))?;

        let ip6_props = self
            .get_all_properties(&config_path_ref, iface::IP6_CONFIG)
            .await?;

        let addresses = parse_nm_ip6_addresses(&ip6_props);
        let gateway =
            prop::<String>(&ip6_props, prop::GATEWAY).and_then(|s| s.parse::<IpAddr>().ok());
        let dns = parse_nm_nameservers(&ip6_props);

        let method = self.resolve_ip_method(dev_props, conn::IPV6).await?;

        Ok(Ipv6Config {
            addresses,
            gateway,
            dns,
            method,
        })
    }

    /// Resolve the actual IP method from the device's active NM connection profile.
    ///
    /// Reads `ActiveConnection` → `Connection` (settings path) → `GetSettings()` →
    /// `ipv4.method` / `ipv6.method` to determine the real method.
    async fn resolve_ip_method(
        &self,
        dev_props: &HashMap<String, OwnedVariant>,
        section: &str,
    ) -> NGResult<IpMethod> {
        let active_conn_path = match prop_object_path(dev_props, prop::ACTIVE_CONNECTION)
            .filter(|p| !p.is_empty() && p != "/")
        {
            Some(p) => p,
            None => return Ok(IpMethod::Dhcp),
        };

        let active_ref = match ObjectPath::try_from(active_conn_path.as_str()) {
            Ok(p) => p,
            Err(_) => return Ok(IpMethod::Dhcp),
        };

        let active_props = self
            .get_all_properties(&active_ref, iface::ACTIVE_CONN)
            .await
            .unwrap_or_default();

        let settings_path = match prop_object_path(&active_props, prop::CONNECTION)
            .filter(|p| !p.is_empty() && p != "/")
        {
            Some(p) => p,
            None => return Ok(IpMethod::Dhcp),
        };

        let Ok(settings_ref) = ObjectPath::try_from(settings_path.as_str()) else {
            return Ok(IpMethod::Dhcp);
        };
        let settings = self.get_connection_settings(&settings_ref).await?;
        let method_str = settings
            .as_ref()
            .and_then(|settings| settings.get(section))
            .and_then(|section| section.get(conn::METHOD))
            .and_then(|value| value.downcast_ref::<&str>().ok());
        Ok(match method_str {
            Some(method::MANUAL) => IpMethod::Static,
            Some(method::DISABLED) => IpMethod::Disabled,
            _ => IpMethod::Dhcp,
        })
    }

    /// Read Wi-Fi specific information (mode, SSID, signal) for a wireless device.
    async fn read_wifi_info(
        &self,
        device_path: &ObjectPath<'_>,
        device_state: u32,
    ) -> NGResult<(
        Option<WifiMode>,
        Option<String>,
        Option<String>,
        Option<i32>,
        Option<u8>,
    )> {
        let wifi_props = self
            .get_all_properties(device_path, iface::DEVICE_WIRELESS)
            .await?;

        let mode = prop::<u32>(&wifi_props, prop::MODE).map(nm_wifi_mode);

        let mut connected_ssid = None;
        let mut signal_dbm = None;
        let mut signal_quality = None;

        if device_state == device_state::ACTIVATED {
            if let Some(active_ap_path) = prop_object_path(&wifi_props, prop::ACTIVE_ACCESS_POINT) {
                if active_ap_path.as_str() != "/" {
                    let ap_path_ref = ObjectPath::try_from(active_ap_path.as_str())
                        .map_err(|e| NetworkError::DBusError(format!("Invalid AP path: {e}")))?;
                    let ap_props = self
                        .get_all_properties(&ap_path_ref, iface::ACCESS_POINT)
                        .await?;

                    connected_ssid = prop_byte_array(&ap_props, prop::SSID)
                        .map(|bytes| String::from_utf8_lossy(&bytes).to_string());

                    let strength = prop::<u8>(&ap_props, prop::STRENGTH).unwrap_or(0);
                    signal_quality = Some(strength);
                    signal_dbm = Some(quality_to_rssi(strength));
                }
            }
        }

        Ok((mode, connected_ssid, None, signal_dbm, signal_quality))
    }

    /// Find the first wireless device's object path.
    async fn find_wireless_device(
        &self,
        interface_name: Option<&str>,
    ) -> NGResult<OwnedObjectPath> {
        let nm = self.nm_proxy().await?;
        let devices = nm
            .get_devices()
            .await
            .map_err(|e| NetworkError::DBusError(format!("GetDevices failed: {e}")))?;

        for dev_path in &devices {
            let dev_path_ref = ObjectPath::try_from(dev_path.as_str())
                .map_err(|e| NetworkError::DBusError(format!("Invalid device path: {e}")))?;
            let dev_props = self
                .get_all_properties(&dev_path_ref, iface::DEVICE)
                .await?;

            let device_type = prop::<u32>(&dev_props, prop::DEVICE_TYPE).unwrap_or(0);
            if device_type != device_type::WIFI {
                continue;
            }

            if let Some(target) = interface_name {
                let name = prop::<String>(&dev_props, prop::INTERFACE).unwrap_or_default();
                if name != target {
                    continue;
                }
            }

            return Ok(dev_path.clone());
        }

        Err(
            NetworkError::InterfaceNotFound(interface_name.unwrap_or("(any wireless)").to_string())
                .into(),
        )
    }

    /// Clean up a failed/timed-out Wi-Fi connection attempt.
    ///
    /// Deactivates the active connection and deletes the settings profile so NM
    /// doesn't accumulate orphaned entries.
    async fn cleanup_connection_profile(
        &self,
        active_conn_path: &OwnedObjectPath,
        settings_path: &OwnedObjectPath,
    ) {
        // Deactivate the active connection (best-effort).
        if let Ok(nm) = self.nm_proxy().await {
            if let Ok(active_ref) = ObjectPath::try_from(active_conn_path.as_str()) {
                let _ = nm.deactivate_connection(&active_ref).await;
            }
        }

        // Delete the connection profile via Settings.Connection.Delete (best-effort).
        let _ = self
            .state
            .dbus_conn
            .call_method(
                Some(iface::NM),
                settings_path.as_str(),
                Some(iface::SETTINGS_CONN),
                dbus_method::DELETE,
                &(),
            )
            .await;
    }

    /// Find an existing NM connection profile (settings path) for the given interface.
    ///
    /// Two-tier lookup:
    /// 1. **Active connection** — fast O(1) read from the device's `ActiveConnection`
    ///    D-Bus property. Sufficient when the device is in `ACTIVATED` state.
    /// 2. **Saved profiles** — enumerate `Settings.ListConnections`, filter by
    ///    `connection.interface-name`, and pick the most recently used profile
    ///    (highest `connection.timestamp`). Handles transient NM states where the
    ///    active connection object is unavailable (DHCP renegotiation, state
    ///    transitions, etc.).
    async fn find_connection_for_interface(&self, iface_name: &str) -> NGResult<Option<String>> {
        if let Some(path) = self.active_device_connection(iface_name).await {
            return Ok(Some(path));
        }

        debug!(
            interface = iface_name,
            "No active connection, searching saved profiles"
        );
        self.saved_interface_connection(iface_name).await
    }

    /// Tier-1: resolve settings path from the device's current active connection.
    async fn active_device_connection(&self, iface_name: &str) -> Option<String> {
        let nm = self.nm_proxy().await.ok()?;
        let device_path = nm.device_by_interface(iface_name).await.ok()?;
        let dev_path_ref = ObjectPath::try_from(device_path.as_str()).ok()?;
        let dev_props = self
            .get_all_properties(&dev_path_ref, iface::DEVICE)
            .await
            .ok()?;

        let active_conn_path = prop_object_path(&dev_props, prop::ACTIVE_CONNECTION)
            .filter(|p| !p.is_empty() && p != "/")?;

        let active_ref = ObjectPath::try_from(active_conn_path.as_str()).ok()?;
        let active_props = self
            .get_all_properties(&active_ref, iface::ACTIVE_CONN)
            .await
            .ok()?;

        prop_object_path(&active_props, prop::CONNECTION).filter(|p| !p.is_empty() && p != "/")
    }

    /// Tier-2: search all saved NM profiles by `connection.interface-name`.
    ///
    /// When multiple profiles match (e.g. a WiFi interface that has connected to
    /// several networks), picks the one with the highest `connection.timestamp`
    /// (most recently used).
    async fn saved_interface_connection(&self, iface_name: &str) -> NGResult<Option<String>> {
        let conn_paths: Vec<OwnedObjectPath> = match self
            .state
            .dbus_conn
            .call_method(
                Some(iface::NM),
                settings_path::ROOT,
                Some(iface::SETTINGS),
                dbus_method::LIST_CONNECTIONS,
                &(),
            )
            .await
            .ok()
            .and_then(|reply| reply.body().deserialize::<Vec<OwnedObjectPath>>().ok())
        {
            Some(paths) => paths,
            None => return Ok(None),
        };

        let mut best: Option<(String, u64)> = None;

        for conn_path in &conn_paths {
            let conn_ref = match ObjectPath::try_from(conn_path.as_str()) {
                Ok(p) => p,
                Err(_) => continue,
            };

            let settings = match self.get_connection_settings(&conn_ref).await? {
                Some(s) => s,
                None => continue,
            };

            let conn_section = match settings.get(conn::CONNECTION) {
                Some(s) => s,
                None => continue,
            };

            if settings_str(conn_section, conn::INTERFACE_NAME).as_deref() != Some(iface_name) {
                continue;
            }

            let ts = settings_u64(conn_section, conn::TIMESTAMP).unwrap_or(0);
            if best.as_ref().is_none_or(|(_, prev_ts)| ts > *prev_ts) {
                best = Some((conn_path.to_string(), ts));
            }
        }

        if let Some((ref path, _)) = best {
            debug!(
                interface = iface_name,
                path = %path,
                "Found saved connection profile"
            );
        }

        Ok(best.map(|(path, _)| path))
    }

    /// Stash the current active STA connection for later restore (exclusive mode only).
    ///
    /// Reads the ActiveConnection from the Wi-Fi device, then the Connection property
    /// (settings path) from that ActiveConnection. Also captures:
    /// - The stable NM profile UUID (survives NM restarts / object-path renumbering).
    /// - A lightweight IPv4 fingerprint from the profile for post-restore verification.
    ///
    /// Returns `None` if no active connection.
    async fn stash_active_sta_connection(
        &self,
    ) -> NGResult<Option<Shared<BackingOwner<StashedStaConnection, DataLease>>>> {
        let Some((dev_path, connection_path, connection_uuid)) = (async {
            let dev_path = self.find_wireless_device(None).await.ok()?;
            let dev_path_ref = ObjectPath::try_from(dev_path.as_str()).ok()?;
            let dev_props = self
                .get_all_properties(&dev_path_ref, iface::DEVICE)
                .await
                .ok()?;

            let active_conn_path = prop_object_path(&dev_props, prop::ACTIVE_CONNECTION)
                .filter(|p| !p.is_empty() && p != "/")?;

            let active_conn_ref = ObjectPath::try_from(active_conn_path.as_str()).ok()?;
            let active_props = self
                .get_all_properties(&active_conn_ref, iface::ACTIVE_CONN)
                .await
                .ok()?;

            let connection_path = prop_object_path(&active_props, prop::CONNECTION)
                .filter(|p| !p.is_empty() && p != "/")?;

            // Capture the stable UUID from the active connection properties.
            let connection_uuid = prop::<String>(&active_props, prop::UUID);
            Some((dev_path, connection_path, connection_uuid))
        })
        .await
        else {
            return Ok(None);
        };

        // Read the NM profile's ipv4 section to build a verification fingerprint.
        let ipv4_fingerprint = self.read_ipv4_fingerprint(&connection_path).await?;

        if let Some(ref fp) = ipv4_fingerprint {
            info!(
                method = %fp.method,
                address = ?fp.address,
                uuid = ?connection_uuid,
                "Stashed STA connection with IPv4 fingerprint"
            );
        }

        let prepared =
            PreparedShared::try_new(&self.state.original).map_err(NGError::network_admission)?;
        let mut credit = ByteLease::new(self.state.original.clone());
        let connection_path = settings_data::text(&mut credit, &connection_path)
            .map_err(NGError::network_admission)?;
        let device_path = settings_data::text(&mut credit, dev_path.as_str())
            .map_err(NGError::network_admission)?;
        let connection_uuid = connection_uuid
            .as_deref()
            .map(|value| settings_data::text(&mut credit, value))
            .transpose()
            .map_err(NGError::network_admission)?;
        let receiving = DataLease::from(credit);
        let ipv4_fingerprint = ipv4_fingerprint
            .map(|value| value.transfer(&receiving))
            .transpose()
            .map_err(NGError::network_admission)?;
        prepared
            .initialize(BackingOwner::new(
                StashedStaConnection {
                    connection_path,
                    device_path,
                    connection_uuid,
                    ipv4_fingerprint,
                },
                receiving,
            ))
            .map(Some)
            .map_err(NGError::network_admission)
    }

    /// Read the IPv4 fingerprint from an NM connection profile (settings path).
    ///
    /// This reads the persisted profile via `GetSettings()`, not the runtime IP
    /// configuration — so it reflects the user's intended configuration rather
    /// than whatever the kernel currently has assigned.
    async fn read_ipv4_fingerprint(
        &self,
        settings_path: &str,
    ) -> NGResult<Option<BackingOwner<Ipv4Fingerprint, ByteLease>>> {
        let Ok(conn_ref) = ObjectPath::try_from(settings_path) else {
            return Ok(None);
        };
        let Some(settings) = self.get_connection_settings(&conn_ref).await? else {
            return Ok(None);
        };
        let Some(ipv4_section) = settings.get(conn::IPV4) else {
            return Ok(None);
        };

        let method = settings_text(ipv4_section, conn::METHOD).unwrap_or(method::AUTO);
        let (address, gateway) = if method == method::MANUAL {
            (
                parse_settings_address_data(ipv4_section),
                settings_text(ipv4_section, conn::GATEWAY),
            )
        } else {
            (None, None)
        };
        Ipv4Fingerprint::receive(&self.state.original, method, address, gateway)
            .map(Some)
            .map_err(NGError::network_admission)
    }

    /// Temporarily disable autoconnect on competing Wi-Fi profiles for an interface.
    ///
    /// This narrows the remaining race window after `managed yes`: even if
    /// NetworkManager notices the device before our explicit `ActivateConnection`,
    /// competing profiles on the same interface are prevented from opportunistically
    /// claiming the device.
    ///
    /// Returns the list of profiles whose autoconnect state was modified, so the
    /// caller can restore them after the restore transaction finishes.
    async fn suppress_competing_wifi_autoconnect(
        &self,
        iface_name: &str,
        stashed: &StashedStaConnection,
        journal: &mut AutoconnectJournal,
    ) -> NGResult<()> {
        let conn_paths: Vec<OwnedObjectPath> = match self
            .state
            .dbus_conn
            .call_method(
                Some(iface::NM),
                settings_path::ROOT,
                Some(iface::SETTINGS),
                dbus_method::LIST_CONNECTIONS,
                &(),
            )
            .await
            .ok()
            .and_then(|reply| reply.body().deserialize::<Vec<OwnedObjectPath>>().ok())
        {
            Some(paths) => paths,
            None => return Ok(()),
        };

        for conn_path in &conn_paths {
            let conn_ref = match ObjectPath::try_from(conn_path.as_str()) {
                Ok(p) => p,
                Err(_) => continue,
            };
            let Some(settings) = self.get_connection_settings(&conn_ref).await? else {
                continue;
            };
            let conn_section = match settings.get(conn::CONNECTION) {
                Some(s) => s,
                None => continue,
            };

            if settings_str(conn_section, conn::TYPE).as_deref() != Some(conn::WIFI) {
                continue;
            }

            let settings_path = conn_path.as_str();
            let conn_uuid = settings_text(conn_section, conn::UUID);

            if settings_path == stashed.connection_path
                || conn_uuid == stashed.connection_uuid.as_deref()
            {
                continue;
            }

            let profile_iface = settings_text(conn_section, conn::INTERFACE_NAME);
            if profile_iface.is_some_and(|name| name != iface_name) {
                continue;
            }

            let autoconnect = settings_bool(conn_section, conn::AUTOCONNECT).unwrap_or(true);
            if !autoconnect {
                continue;
            }

            // Reserve every path/flag/decoder before the corresponding native update.
            // The next native read is still fresh; this observed map is retired, never replayed.
            let uuid = conn_uuid
                .map(|value| {
                    let mut credit = ByteLease::new(self.state.original.clone());
                    settings_data::text(&mut credit, value)
                        .map(|value| BackingOwner::new(value, credit))
                })
                .transpose()
                .map_err(NGError::network_admission)?;
            journal
                .add(
                    settings_path,
                    uuid.as_ref().map(|value| value.as_str()),
                    true,
                    settings,
                )
                .map_err(NGError::network_admission)?;
        }
        journal
            .prepare_write()
            .map_err(NGError::network_admission)?;
        journal
            .persist(
                Path::new(AUTOCONNECT_RESTORE_PATH),
                Path::new(AUTOCONNECT_RESTORE_TEMP),
                Path::new(RUNTIME_STATE_DIR),
            )
            .map_err(NGError::network_admission)?;
        for index in 0..journal.len() {
            let profile = journal.profile(index);
            if !profile.pending() {
                continue;
            }
            if let Err(error) = self
                .update_pending_autoconnect(journal, &profile, false)
                .await
            {
                *self.state.sta_restore_failed.write().await = true;
                let cleanup = self.restore_autoconnect_suppressions(journal).await;
                if let Err(cleanup) = cleanup {
                    warn!(error = %cleanup, "Autoconnect rollback after suppression failed");
                }
                return Err(error);
            }
        }
        Ok(())
    }

    /// Restore autoconnect flags previously suppressed during STA restore.
    async fn restore_autoconnect_suppressions(
        &self,
        journal: &mut AutoconnectJournal,
    ) -> NGResult<()> {
        let mut failure = None;
        for index in 0..journal.len() {
            let profile = journal.profile(index);
            if !profile.pending() {
                continue;
            }
            match self
                .update_pending_autoconnect(journal, &profile, profile.previous_autoconnect)
                .await
            {
                Ok(()) => {
                    profile.acknowledge();
                    if let Err(error) = journal.persist(
                        Path::new(AUTOCONNECT_RESTORE_PATH),
                        Path::new(AUTOCONNECT_RESTORE_TEMP),
                        Path::new(RUNTIME_STATE_DIR),
                    ) {
                        profile.retry();
                        if failure.is_none() {
                            failure = Some(NGError::network_admission(error));
                        }
                    }
                }
                Err(error) => {
                    warn!(path = %profile.settings_path, error = %error, "Failed to restore suppressed autoconnect; recovery intent retained");
                    if failure.is_none() {
                        failure = Some(error);
                    }
                }
            }
        }
        journal.retire_completed();
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn recover_pending_autoconnect(&self) -> NGResult<()> {
        let mut journal = self.state.autoconnect.lock().await;
        if let Err(error) = journal
            .load(Path::new(AUTOCONNECT_RESTORE_PATH))
            .and_then(|()| journal.prepare_write())
        {
            *self.state.sta_restore_failed.write().await = true;
            return Err(NGError::network_admission(error));
        }
        if !journal.has_pending() {
            return Ok(());
        }
        let recovered = self.restore_autoconnect_suppressions(&mut journal).await;
        *self.state.sta_restore_failed.write().await = recovered.is_err() || journal.has_pending();
        recovered
    }

    async fn update_pending_autoconnect(
        &self,
        journal: &mut AutoconnectJournal,
        profile: &Shared<PendingProfile>,
        value: bool,
    ) -> NGResult<()> {
        let receiving = Shared::map(profile.clone(), |profile| &profile.receiving);
        let current = self
            .read_pending_settings(&profile.settings_path, receiving.clone())
            .await?;
        let mut current = match current {
            Some(current)
                if profile.connection_uuid.as_deref().is_none_or(|uuid| {
                    current
                        .get(conn::CONNECTION)
                        .and_then(|section| settings_text(section, conn::UUID))
                        == Some(uuid)
                }) =>
            {
                current
            }
            _ => {
                let uuid = profile
                    .connection_uuid
                    .as_deref()
                    .ok_or(NGError::ServiceUnavailable)?;
                let path = self
                    .saved_connection_by_uuid(uuid)
                    .await?
                    .ok_or(NGError::ServiceUnavailable)?;
                let current = self
                    .read_pending_settings(&path, receiving)
                    .await?
                    .ok_or(NGError::ServiceUnavailable)?;
                if current
                    .get(conn::CONNECTION)
                    .and_then(|section| settings_text(section, conn::UUID))
                    != Some(uuid)
                {
                    return Err(NGError::ServiceUnavailable);
                }
                journal
                    .persist(
                        Path::new(AUTOCONNECT_RESTORE_PATH),
                        Path::new(AUTOCONNECT_RESTORE_TEMP),
                        Path::new(RUNTIME_STATE_DIR),
                    )
                    .map_err(NGError::network_admission)?;
                return self.write_pending_autoconnect(&path, current, value).await;
            }
        };
        journal
            .persist(
                Path::new(AUTOCONNECT_RESTORE_PATH),
                Path::new(AUTOCONNECT_RESTORE_TEMP),
                Path::new(RUNTIME_STATE_DIR),
            )
            .map_err(NGError::network_admission)?;
        current
            .set_autoconnect(value)
            .map_err(NGError::network_admission)?;
        self.dbus_conn_pending_update(&profile.settings_path, &current)
            .await
    }

    async fn read_pending_settings(
        &self,
        path: &str,
        receiving: Shared<DataLease>,
    ) -> NGResult<Option<ReservedSettings>> {
        let reply = self
            .state
            .dbus_conn
            .call_method(
                Some(iface::NM),
                path,
                Some(iface::SETTINGS_CONN),
                dbus_method::GET_SETTINGS,
                &(),
            )
            .await;
        match reply {
            Ok(reply) => SettingsReply::receive_reserved(receiving, &reply.body()),
            Err(error) => {
                warn!(error = %error, "Fresh pending autoconnect settings read failed");
                Ok(None)
            }
        }
    }

    async fn write_pending_autoconnect(
        &self,
        path: &str,
        mut current: ReservedSettings,
        value: bool,
    ) -> NGResult<()> {
        current
            .set_autoconnect(value)
            .map_err(NGError::network_admission)?;
        self.dbus_conn_pending_update(path, &current).await
    }

    async fn dbus_conn_pending_update(
        &self,
        path: &str,
        current: &ReservedSettings,
    ) -> NGResult<()> {
        self.state
            .dbus_conn
            .call_method(
                Some(iface::NM),
                path,
                Some(iface::SETTINGS_CONN),
                dbus_method::UPDATE,
                &(&**current,),
            )
            .await
            .map(|_| ())
            .map_err(|error| {
                warn!(error = %error, "Pending autoconnect update not acknowledged");
                NGError::ServiceUnavailable
            })
    }

    /// Attempt to restore AP on a virtual interface after STA connection succeeds.
    ///
    /// This transitions the AP from exclusive mode to concurrent mode by:
    /// 1. Updating `ap-env` to use a virtual AP interface (`{sta_iface}_ap`)
    /// 2. Setting `AP_EXCLUSIVE=false`
    /// 3. Restarting the AP service stack
    async fn try_restore_ap_concurrent(&self, context: &RequestInput<()>) -> NGResult<()> {
        context.check().map_err(NGError::network_admission)?;
        let original = context.origin().allocation_budget().clone();
        if !original.is_same_domain(&self.state.original) {
            return Err(NGError::ServiceUnavailable);
        }
        let manager = self.clone();
        let input = Shared::try_new(&original, || context.context().map(|()| manager))
            .map_err(NGError::network_admission)?;
        let completed = super::native_input(input, |input| {
            let context = input.context();
            let _operation = input
                .state
                .operation
                .lock()
                .map_err(|_| NGError::ServiceUnavailable)?;
            let runtime =
                tokio::runtime::Handle::try_current().map_err(|_| NGError::ServiceUnavailable)?;
            let caps = runtime.block_on(input.read_capabilities(&context))?;
            let snapshot =
                ap_config::update::ApSynchronization::read(&context, AP_CONFIG_DIR, &caps)?;
            let channels = runtime.block_on(
                crate::network::capability::detect_ap_usable_channels(&context, snapshot.phy()?),
            )?;
            let prepared = snapshot.prepare_for_service(&channels)?;
            let mut mgr =
                ApServiceManager::receive(&context, &input.state.dbus_conn, &input.state.services)?;
            let applied = prepared.apply(&context)?;
            runtime.block_on(async {
                if let Err(primary) = mgr.start_all().await {
                    return Err(applied.fail_after(primary, mgr.rollback()).await);
                }
                if let Err(primary) = prepared.check_input(&context) {
                    return Err(applied.fail_after(primary, mgr.rollback()).await);
                }
                applied.commit()?;
                mgr.commit().await?;
                let mut cached = input.state.cached_ap_mode.write().await;
                context.check().map_err(NGError::network_admission)?;
                *cached = Some(caps.ap_mode);
                Ok(())
            })
        })
        .await?;
        drop(completed);
        Ok(())
    }

    /// Restore a previously stashed STA connection after stopping (or failing to start) AP.
    ///
    /// Orchestrates a controlled restore sequence that avoids the NM autoconnect race:
    ///
    /// 1. Run `ap-teardown.sh` with `DEFER_NM_HANDOFF=true` — this does L2/L3
    ///    cleanup (type change, IP flush, link up) but does NOT hand the interface
    ///    back to NetworkManager.
    /// 2. Explicitly hand the interface to NM (`nmcli device set managed yes`).
    /// 3. Wait for NM to discover the interface.
    /// 4. Call `ActivateConnection` with the stashed profile path (fallback to UUID).
    /// 5. Wait for the connection to reach `ACTIVATED` state.
    /// 6. Verify that the active connection's IPv4 configuration matches the
    ///    stashed fingerprint. If mismatched (e.g. NM somehow used a different
    ///    profile or the profile was reverted to DHCP), attempt corrective
    ///    re-activation.
    ///
    /// Called from both `stop_ap` and the `start_ap` failure rollback path.
    async fn restore_stashed_sta_connection(&self, context: &RequestInput<()>) -> NGResult<()> {
        let stashed = self.state.stashed_sta_for_restore.read().await.clone();
        let Some(s) = stashed else { return Ok(()) };

        info!(
            connection_path = %s.connection_path,
            uuid = ?s.connection_uuid,
            expected_ipv4 = ?s.ipv4_fingerprint,
            "Restoring stashed STA connection"
        );

        // ── Step 1: L2/L3 teardown (NM handoff deferred) ──
        let input = RestoreInput::read(context, AP_CONFIG_DIR)?;
        let sta_iface = &input.sta_interface;
        let original = context.origin().allocation_budget();
        let environment = input
            .environment(original)
            .map_err(NGError::network_admission)?;
        let owner = context
            .origin()
            .output_owner()
            .map_err(NGError::network_admission)?;

        let mut journal = self.state.autoconnect.lock().await;
        journal
            .load(Path::new(AUTOCONNECT_RESTORE_PATH))
            .map_err(NGError::network_admission)?;
        journal
            .prepare_write()
            .map_err(NGError::network_admission)?;
        if !sta_iface.is_empty() {
            if let Err(error) = self
                .suppress_competing_wifi_autoconnect(sta_iface, &s, &mut journal)
                .await
            {
                *self.state.sta_restore_failed.write().await = true;
                return Err(error);
            }
        }

        let teardown = if !sta_iface.is_empty() {
            super::command_batch::read_child(
                context,
                &owner,
                "/opt/ng-gateway/scripts/ap-teardown.sh",
                &[],
                &environment,
            )
            .await
            .map(drop)
        } else {
            Ok(())
        };

        // ── Step 2: Hand interface to NM and activate atomically ──
        //
        // To eliminate the autoconnect race, we:
        //   a) Set the device managed
        //   b) Poll device state until NM transitions it to at least DISCONNECTED
        //   c) Immediately fire ActivateConnection — no fixed sleep gap for NM
        //      to opportunistically autoconnect a different profile
        let activate_result = if let Err(error) = teardown {
            Err(error)
        } else if !sta_iface.is_empty() {
            match super::command_batch::read_child(
                context,
                &owner,
                "nmcli",
                &["device", "set", sta_iface, "managed", "yes"],
                &[],
            )
            .await
            .map(drop)
            {
                Ok(()) => {
                    self.poll_device_ready(sta_iface, Duration::from_secs(5))
                        .await;
                    match context.check() {
                        Ok(()) => self.activate_stashed_connection(&s).await,
                        Err(error) => Err(NGError::network_admission(error)),
                    }
                }
                Err(error) => Err(error),
            }
        } else {
            Err("No STA interface name available".into())
        };

        let mut refusal = None;
        let mut restored = false;
        match activate_result {
            Ok(()) => {
                info!("STA connection activation requested — waiting for connection");

                // Poll until the connection reaches ACTIVATED state (DHCP lease
                // acquired or static IP assigned) rather than a fixed sleep.
                let activated = self
                    .poll_connection_activated(sta_iface, Duration::from_secs(15))
                    .await;

                if !activated {
                    warn!("Connection did not reach ACTIVATED state within timeout");
                }

                // ── Step 4: Post-restore verification ──
                let verified = match self.verify_sta_restore(&s, sta_iface, context).await {
                    Ok(verified) => verified,
                    Err(error) => {
                        refusal = Some(error);
                        false
                    }
                };

                if activated && verified {
                    restored = true;
                    // Completion is published only after all known autoconnect intents are cleared durably.
                } else {
                    let mut restore_failed = self.state.sta_restore_failed.write().await;
                    *restore_failed = true;
                }
            }
            Err(e) => {
                warn!(
                    error = %e,
                    uuid = ?s.connection_uuid,
                    "Failed to restore STA connection — device may need manual WiFi reconnection"
                );
                let mut restore_failed = self.state.sta_restore_failed.write().await;
                *restore_failed = true;
                refusal = Some(e);
            }
        }

        let cleanup = self.restore_autoconnect_suppressions(&mut journal).await;
        if cleanup.is_err() || journal.has_pending() {
            *self.state.sta_restore_failed.write().await = true;
        } else if restored {
            *self.state.stashed_sta_for_restore.write().await = None;
            StashedStaConnection::remove().await;
            *self.state.sta_restore_failed.write().await = false;
        }
        if let Some(error) = refusal {
            if let Err(cleanup) = cleanup {
                warn!(error = %cleanup, "Autoconnect restore also failed after STA refusal");
            }
            return Err(error);
        }
        cleanup
    }

    /// Attempt to activate the stashed NM connection profile.
    ///
    /// Tries `connection_path` first; if that fails (stale object path after NM
    /// restart), falls back to resolving the profile by UUID.
    async fn activate_stashed_connection(&self, s: &StashedStaConnection) -> NGResult<()> {
        let dev_ref = ObjectPath::try_from(s.device_path.as_str())
            .map_err(|e| format!("Invalid device path: {e}"))?;
        let root = ObjectPath::try_from("/").map_err(|e| format!("Invalid root path: {e}"))?;
        let nm = self
            .nm_proxy()
            .await
            .map_err(|e| format!("NM proxy: {e}"))?;

        // Primary attempt: use the stashed connection_path directly.
        let conn_ref = ObjectPath::try_from(s.connection_path.as_str());
        if let Ok(ref conn_path) = conn_ref {
            match nm.activate_connection(conn_path, &dev_ref, &root).await {
                Ok(_) => return Ok(()),
                Err(e) => {
                    warn!(
                        error = %e,
                        path = %s.connection_path,
                        "ActivateConnection via stashed path failed — trying UUID fallback"
                    );
                }
            }
        }

        // Fallback: resolve by UUID (survives NM restart / path renumbering).
        let uuid = s
            .connection_uuid
            .as_deref()
            .ok_or("No UUID available for fallback")?;

        let resolved_path = self
            .saved_connection_by_uuid(uuid)
            .await?
            .ok_or(format!("No saved profile found for UUID {uuid}"))?;

        let resolved_ref = ObjectPath::try_from(resolved_path.as_str())
            .map_err(|e| format!("Invalid resolved path: {e}"))?;

        nm.activate_connection(&resolved_ref, &dev_ref, &root)
            .await
            .map_err(|e| format!("ActivateConnection via UUID fallback: {e}"))?;

        info!(uuid = uuid, "Restored STA via UUID fallback");
        Ok(())
    }

    /// Find a saved NM connection profile by UUID.
    async fn saved_connection_by_uuid(&self, target_uuid: &str) -> NGResult<Option<String>> {
        let conn_paths: Vec<OwnedObjectPath> = match self
            .state
            .dbus_conn
            .call_method(
                Some(iface::NM),
                settings_path::ROOT,
                Some(iface::SETTINGS),
                dbus_method::LIST_CONNECTIONS,
                &(),
            )
            .await
            .ok()
            .and_then(|reply| reply.body().deserialize::<Vec<OwnedObjectPath>>().ok())
        {
            Some(paths) => paths,
            None => return Ok(None),
        };

        for conn_path in &conn_paths {
            let conn_ref = match ObjectPath::try_from(conn_path.as_str()) {
                Ok(p) => p,
                Err(_) => continue,
            };
            let settings = match self.get_connection_settings(&conn_ref).await? {
                Some(s) => s,
                None => continue,
            };
            let conn_section = match settings.get(conn::CONNECTION) {
                Some(s) => s,
                None => continue,
            };
            if settings_str(conn_section, conn::UUID).as_deref() == Some(target_uuid) {
                return Ok(Some(conn_path.to_string()));
            }
        }
        Ok(None)
    }

    /// Verify that the restored STA connection matches the stashed IPv4 fingerprint.
    ///
    /// If a mismatch is detected (wrong profile activated, or profile IPv4 settings
    /// reverted), logs a detailed warning with both expected and actual values and
    /// returns whether the restore outcome is acceptable.
    async fn verify_sta_restore(
        &self,
        stashed: &StashedStaConnection,
        sta_iface: &str,
        context: &RequestInput<()>,
    ) -> NGResult<bool> {
        let expected_fp = match &stashed.ipv4_fingerprint {
            Some(fp) => fp,
            None => {
                debug!("No IPv4 fingerprint stashed — skipping post-restore verification");
                return Ok(true);
            }
        };

        // Read the currently active connection's profile to compare.
        let actual_fp = match self.read_active_ipv4_fingerprint(sta_iface).await? {
            Some(fp) => fp,
            None => {
                warn!(
                    interface = sta_iface,
                    "Cannot read active connection IPv4 config — post-restore verification skipped"
                );
                return Ok(false);
            }
        };

        if *expected_fp == *actual_fp {
            info!(
                method = %actual_fp.method,
                address = ?actual_fp.address,
                "Post-restore verification passed — IPv4 config matches stashed fingerprint"
            );
            return Ok(true);
        }

        // Mismatch detected — log details for diagnostics.
        warn!(
            expected_method = %expected_fp.method,
            expected_address = ?expected_fp.address,
            expected_gateway = ?expected_fp.gateway,
            actual_method = %actual_fp.method,
            actual_address = ?actual_fp.address,
            actual_gateway = ?actual_fp.gateway,
            "Post-restore IPv4 mismatch — active connection does not match stashed profile"
        );

        // Attempt corrective re-activation: resolve the profile (with UUID fallback)
        // to confirm its IPv4 settings are still intact, then force re-activate.
        let profile_fp = self.resolve_profile_fingerprint(stashed).await?;
        if profile_fp.as_deref() == Some(expected_fp) {
            info!("Stashed NM profile still has correct IPv4 settings — attempting corrective re-activation");
            context.check().map_err(NGError::network_admission)?;
            match self.activate_stashed_connection(stashed).await {
                Err(error @ NGError::NetworkAdmission(_)) => return Err(error),
                Err(error) => {
                    warn!(error = %error, "Corrective STA re-activation failed");
                }
                Ok(()) => {
                    self.poll_connection_activated(sta_iface, Duration::from_secs(15))
                        .await;
                    if let Some(recheck) = self.read_active_ipv4_fingerprint(sta_iface).await? {
                        if *recheck == *expected_fp {
                            info!("Corrective re-activation succeeded — IPv4 config restored");
                            return Ok(true);
                        }
                        warn!(
                            actual_method = %recheck.method,
                            actual_address = ?recheck.address,
                            "Corrective re-activation did not fix the mismatch"
                        );
                    }
                }
            }
        } else {
            warn!(
                profile_fp = ?profile_fp.as_deref(),
                "NM profile IPv4 settings differ from stashed fingerprint — profile may have been modified externally"
            );
        }

        Ok(false)
    }

    /// Resolve the IPv4 fingerprint of a stashed profile, with UUID fallback.
    ///
    /// First tries the stashed `connection_path`. If that fails (e.g. NM restarted
    /// and object paths were renumbered), falls back to locating the profile by UUID
    /// and reading its fingerprint. This keeps the verification path consistent with
    /// the activation path that already supports UUID fallback.
    async fn resolve_profile_fingerprint(
        &self,
        stashed: &StashedStaConnection,
    ) -> NGResult<Option<BackingOwner<Ipv4Fingerprint, ByteLease>>> {
        if let Some(fp) = self.read_ipv4_fingerprint(&stashed.connection_path).await? {
            return Ok(Some(fp));
        }

        // connection_path stale — try UUID fallback.
        let Some(uuid) = stashed.connection_uuid.as_deref() else {
            return Ok(None);
        };
        let Some(resolved_path) = self.saved_connection_by_uuid(uuid).await? else {
            return Ok(None);
        };
        debug!(uuid = uuid, path = %resolved_path, "Resolved profile via UUID for fingerprint check");
        self.read_ipv4_fingerprint(&resolved_path).await
    }

    /// Read the IPv4 fingerprint of the currently active connection on a given interface.
    ///
    /// This reads the persisted NM profile (via `GetSettings`) of whatever connection
    /// is currently active on the device, giving us the *configured* method rather
    /// than the runtime IP state.
    async fn read_active_ipv4_fingerprint(
        &self,
        iface_name: &str,
    ) -> NGResult<Option<BackingOwner<Ipv4Fingerprint, ByteLease>>> {
        let Some(settings_path) = self.active_device_connection(iface_name).await else {
            return Ok(None);
        };
        self.read_ipv4_fingerprint(&settings_path).await
    }

    /// Poll until NM recognizes a device and it reaches at least `DISCONNECTED` state.
    ///
    /// After `nmcli device set <iface> managed yes`, NM needs a moment to transition
    /// the device from `UNMANAGED` → `UNAVAILABLE` → `DISCONNECTED`. We poll with
    /// exponential backoff (100ms → 200ms → 400ms, capped at 500ms) instead of a
    /// fixed sleep, and fire `ActivateConnection` the instant the device is ready.
    /// This eliminates the autoconnect window that a fixed sleep would create.
    async fn poll_device_ready(&self, iface_name: &str, timeout: Duration) {
        let start = Instant::now();
        let mut interval = Duration::from_millis(100);

        loop {
            if let Some(state) = self.read_device_state(iface_name).await {
                if state >= device_state::DISCONNECTED {
                    debug!(
                        iface = iface_name,
                        state = state,
                        elapsed_ms = start.elapsed().as_millis() as u64,
                        "Device reached ready state"
                    );
                    return;
                }
            }

            if start.elapsed() >= timeout {
                warn!(
                    iface = iface_name,
                    "Timeout waiting for device to become ready — proceeding anyway"
                );
                return;
            }

            sleep(interval).await;
            interval = (interval * 2).min(Duration::from_millis(500));
        }
    }

    /// Poll until the active connection on a device reaches `ACTIVATED` state.
    ///
    /// Used after `ActivateConnection` to wait for the connection to fully establish
    /// (DHCP lease acquired or static IP assigned) before running post-restore
    /// verification.
    async fn poll_connection_activated(&self, iface_name: &str, timeout: Duration) -> bool {
        let start = Instant::now();
        let mut interval = Duration::from_millis(200);

        loop {
            if let Some(state) = self.read_device_state(iface_name).await {
                if state == device_state::ACTIVATED {
                    debug!(
                        iface = iface_name,
                        elapsed_ms = start.elapsed().as_millis() as u64,
                        "Connection reached ACTIVATED state"
                    );
                    return true;
                }
            }

            if start.elapsed() >= timeout {
                warn!(
                    iface = iface_name,
                    "Timeout waiting for connection to activate"
                );
                return false;
            }

            sleep(interval).await;
            interval = (interval * 2).min(Duration::from_millis(1000));
        }
    }

    /// Read the NM device state for an interface by name.
    async fn read_device_state(&self, iface_name: &str) -> Option<u32> {
        let nm = self.nm_proxy().await.ok()?;
        let dev_path = nm.device_by_interface(iface_name).await.ok()?;
        let dev_ref = ObjectPath::try_from(dev_path.as_str()).ok()?;
        let props = self
            .get_all_properties(&dev_ref, iface::DEVICE)
            .await
            .ok()?;
        prop::<u32>(&props, prop::STATE)
    }

    /// Restore only the recorded AP owner; an unowned/replaced native interface stays fenced.
    ///
    /// The same teardown contract is used by systemd and direct failure recovery. It retains
    /// the accepted wdev/ifindex/phy instead of authorizing a second path by interface name.
    async fn force_restore_wifi_interface(&self, context: &RequestInput<()>) -> NGResult<()> {
        let input = RestoreInput::read(context, AP_CONFIG_DIR)?;
        let owner = context
            .origin()
            .output_owner()
            .map_err(NGError::network_admission)?;
        let environment = input
            .environment(context.origin().allocation_budget())
            .map_err(NGError::network_admission)?;
        super::command_batch::read_child(
            context,
            &owner,
            "/opt/ng-gateway/scripts/ap-teardown.sh",
            &[],
            &environment,
        )
        .await
        .map(drop)
    }

    /// Core Wi-Fi disconnect logic without AP restore evaluation.
    ///
    /// Separated from the trait method so that internal callers (e.g. `start_ap`)
    /// can disconnect STA without triggering `evaluate_and_restore_ap`, which would
    /// race with the AP startup sequence.
    async fn disconnect_wifi_inner(
        &self,
        interface_name: Option<&str>,
        disable_autoconnect: bool,
    ) -> NGResult<()> {
        let dev_path = self.find_wireless_device(interface_name).await?;
        let dev_path_ref = ObjectPath::try_from(dev_path.as_str())
            .map_err(|e| NetworkError::DBusError(format!("Invalid device path: {e}")))?;

        let dev_props = self
            .get_all_properties(&dev_path_ref, iface::DEVICE)
            .await?;

        let active_conn =
            prop_object_path(&dev_props, prop::ACTIVE_CONNECTION).filter(|p| p != "/");

        if let Some(conn_path) = &active_conn {
            let settings_path = {
                let active_ref = ObjectPath::try_from(conn_path.as_str()).ok();
                if let Some(ref active_ref) = active_ref {
                    let active_props = self
                        .get_all_properties(active_ref, iface::ACTIVE_CONN)
                        .await
                        .ok();
                    active_props.and_then(|p| {
                        prop_object_path(&p, prop::CONNECTION).filter(|s| !s.is_empty() && s != "/")
                    })
                } else {
                    None
                }
            };

            let nm = self.nm_proxy().await?;
            let conn_path_ref = ObjectPath::try_from(conn_path.as_str())
                .map_err(|e| NetworkError::DBusError(format!("Invalid connection path: {e}")))?;
            nm.deactivate_connection(&conn_path_ref)
                .await
                .map_err(|e| NetworkError::WifiError(format!("Failed to deactivate: {e}")))?;
            info!("Wi-Fi disconnected");

            if disable_autoconnect {
                if let Some(ref sp) = settings_path {
                    self.set_connection_autoconnect(sp, false).await?;
                }
            }
        } else {
            debug!("No active Wi-Fi connection to disconnect");
        }

        Ok(())
    }

    /// Update the `autoconnect` flag on a saved NM connection profile.
    ///
    /// Reads current settings via `GetSettings`, modifies `connection.autoconnect`,
    /// then writes back via `Update`.
    async fn set_connection_autoconnect(
        &self,
        settings_path: &str,
        autoconnect: bool,
    ) -> NGResult<()> {
        let current = match ObjectPath::try_from(settings_path) {
            Ok(path) => self.get_connection_settings(&path).await?,
            Err(_) => None,
        };
        let Some(current) = current else {
            warn!("Failed to read connection settings for autoconnect update");
            return Ok(());
        };
        // Admit additional public key/record capacity before constructing a missing section.
        let _receiving = self
            .state
            .original
            .reserve(
                conn::CONNECTION.len()
                    + conn::AUTOCONNECT.len()
                    + std::mem::size_of::<(String, HashMap<String, OwnedVariant>)>()
                    + std::mem::size_of::<(String, OwnedVariant)>(),
            )
            .ok_or_else(|| NGError::network_admission(std::io::ErrorKind::OutOfMemory.into()))?;
        let current = current
            .modify(|values| {
                let section = values.entry(conn::CONNECTION.to_string()).or_default();
                section.insert(
                    conn::AUTOCONNECT.to_string(),
                    OwnedVariant::from(autoconnect),
                );
                Ok(())
            })
            .map_err(NGError::network_admission)?;
        if let Err(e) = self
            .state
            .dbus_conn
            .call_method(
                Some(iface::NM),
                settings_path,
                Some(iface::SETTINGS_CONN),
                dbus_method::UPDATE,
                &(&*current,),
            )
            .await
        {
            warn!(error = %e, "Failed to update autoconnect flag");
        } else {
            debug!(
                autoconnect = autoconnect,
                path = settings_path,
                "Updated connection autoconnect"
            );
        }
        Ok(())
    }

    /// Outside callers register one whole AP transition with the existing native owner and mutex.
    async fn change_ap_services(
        &self,
        context: &RequestInput<()>,
        action: ApAction,
    ) -> NGResult<()> {
        context.check().map_err(NGError::network_admission)?;
        let original = context.origin().allocation_budget().clone();
        if !original.is_same_domain(&self.state.original) {
            return Err(NGError::ServiceUnavailable);
        }
        let manager = self.clone();
        let input = Shared::try_new(&original, || context.context().map(|()| (manager, action)))
            .map_err(NGError::network_admission)?;
        let completed = super::native_input(input, |input| {
            let context = input.context();
            let manager = &input.0;
            let _operation = manager
                .state
                .operation
                .lock()
                .map_err(|_| NGError::ServiceUnavailable)?;
            let runtime =
                tokio::runtime::Handle::try_current().map_err(|_| NGError::ServiceUnavailable)?;
            runtime.block_on(async {
                let mut mgr = ApServiceManager::receive(
                    &context,
                    &manager.state.dbus_conn,
                    &manager.state.services,
                )?;
                let result = match input.1 {
                    ApAction::Start => mgr.start_all().await,
                    ApAction::Stop => mgr.stop_all().await,
                };
                if let Err(primary) = result {
                    mgr.rollback().await?;
                    return Err(primary);
                }
                mgr.commit().await
            })
        })
        .await?;
        drop(completed);
        Ok(())
    }

    /// AP fallback observes real STA/service state and all file/service work in one accepted owner.
    async fn evaluate_and_restore_ap(&self, context: &RequestInput<()>) -> NGResult<()> {
        context.check().map_err(NGError::network_admission)?;
        let original = context.origin().allocation_budget().clone();
        if !original.is_same_domain(&self.state.original) {
            return Err(NGError::ServiceUnavailable);
        }
        let manager = self.clone();
        let input = Shared::try_new(&original, || context.context().map(|()| manager))
            .map_err(NGError::network_admission)?;
        let completed = super::native_input(input, |input| {
            let context = input.context();
            let _operation = input
                .state
                .operation
                .lock()
                .map_err(|_| NGError::ServiceUnavailable)?;
            let runtime =
                tokio::runtime::Handle::try_current().map_err(|_| NGError::ServiceUnavailable)?;
            runtime.block_on(async {
                let cached = *input.state.cached_ap_mode.read().await;
                if cached == Some(ApMode::Unavailable) || input.has_any_active_sta().await? {
                    return Ok(());
                }
                let mut mgr = ApServiceManager::receive(
                    &context,
                    &input.state.dbus_conn,
                    &input.state.services,
                )?;
                if mgr.status().await?.ap_broadcasting() {
                    return Ok(());
                }
                let caps = input.read_capabilities(&context).await?;
                if !caps.can_manage_ap {
                    return Ok(());
                }
                input.synchronize_ap_files(&context, &caps).await?;
                if let Err(primary) = mgr.start_all().await {
                    mgr.rollback().await?;
                    return Err(primary);
                }
                mgr.commit().await
            })
        })
        .await?;
        drop(completed);
        Ok(())
    }

    /// An unknown NM observation cannot authorize exclusive AP takeover of a possible STA link.
    async fn has_any_active_sta(&self) -> NGResult<bool> {
        let nm = self.nm_proxy().await?;
        let devices = nm
            .get_devices()
            .await
            .map_err(|_| NGError::ServiceUnavailable)?;
        for path in &devices {
            let path =
                ObjectPath::try_from(path.as_str()).map_err(|_| NGError::ServiceUnavailable)?;
            let props = self.get_all_properties(&path, iface::DEVICE).await?;
            let kind = prop::<u32>(&props, prop::DEVICE_TYPE).ok_or(NGError::ServiceUnavailable)?;
            if kind != device_type::WIFI {
                continue;
            }
            let state = prop::<u32>(&props, prop::STATE).ok_or(NGError::ServiceUnavailable)?;
            if state == device_state::ACTIVATED {
                let wifi = self
                    .get_all_properties(&path, iface::DEVICE_WIRELESS)
                    .await?;
                let mode = prop::<u32>(&wifi, prop::MODE).ok_or(NGError::ServiceUnavailable)?;
                // NetworkManager NM_802_11_MODE_INFRA = 2.
                if mode == 2 {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Collect UUIDs of all currently active NM connections.
    async fn collect_active_connection_uuids(&self) -> HashSet<String> {
        let mut uuids = HashSet::new();
        let nm = match self.nm_proxy().await {
            Ok(nm) => nm,
            Err(_) => return uuids,
        };

        let devices = nm.get_devices().await.unwrap_or_default();
        for dev_path in &devices {
            let dev_path_ref = match ObjectPath::try_from(dev_path.as_str()) {
                Ok(p) => p,
                Err(_) => continue,
            };
            let dev_props = self
                .get_all_properties(&dev_path_ref, iface::DEVICE)
                .await
                .unwrap_or_default();

            let active_conn_path = prop_object_path(&dev_props, prop::ACTIVE_CONNECTION)
                .filter(|p| !p.is_empty() && p != "/");

            if let Some(active_path) = active_conn_path {
                let active_ref = match ObjectPath::try_from(active_path.as_str()) {
                    Ok(p) => p,
                    Err(_) => continue,
                };
                let active_props = self
                    .get_all_properties(&active_ref, iface::ACTIVE_CONN)
                    .await
                    .unwrap_or_default();

                if let Some(uuid) = prop::<String>(&active_props, prop::UUID) {
                    uuids.insert(uuid);
                }
            }
        }
        uuids
    }

    /// Read NM connection settings via `GetSettings()`.
    async fn get_connection_settings(
        &self,
        conn_path: &ObjectPath<'_>,
    ) -> NGResult<Option<SettingsReply>> {
        let reply = match self
            .state
            .dbus_conn
            .call_method(
                Some(iface::NM),
                conn_path.as_str(),
                Some(iface::SETTINGS_CONN),
                dbus_method::GET_SETTINGS,
                &(),
            )
            .await
        {
            Ok(reply) => reply,
            Err(_) => return Ok(None),
        };
        SettingsReply::receive(&self.state.original, &reply.body())
    }

    /// Find the active connection path for a given UUID.
    async fn active_connection_by_uuid(&self, uuid: &str) -> Option<String> {
        let nm = self.nm_proxy().await.ok()?;
        let devices = nm.get_devices().await.unwrap_or_default();

        for dev_path in &devices {
            let dev_path_ref = match ObjectPath::try_from(dev_path.as_str()) {
                Ok(p) => p,
                Err(_) => continue,
            };
            let dev_props = self
                .get_all_properties(&dev_path_ref, iface::DEVICE)
                .await
                .unwrap_or_default();

            let active_conn_path = prop_object_path(&dev_props, prop::ACTIVE_CONNECTION)
                .filter(|p| !p.is_empty() && p != "/");

            if let Some(ref active_path) = active_conn_path {
                let active_ref = match ObjectPath::try_from(active_path.as_str()) {
                    Ok(p) => p,
                    Err(_) => continue,
                };
                let active_props = self
                    .get_all_properties(&active_ref, iface::ACTIVE_CONN)
                    .await
                    .unwrap_or_default();

                if prop::<String>(&active_props, prop::UUID).as_deref() == Some(uuid) {
                    return Some(active_path.clone());
                }
            }
        }
        None
    }

    /// Already accepted AP callbacks reuse their original native slot and operation lock.
    async fn synchronize_ap_files(
        &self,
        context: &RequestInput<()>,
        caps: &NetworkCapabilities,
    ) -> NGResult<()> {
        let snapshot = ap_config::update::ApSynchronization::read(context, AP_CONFIG_DIR, caps)?;
        let channels =
            crate::network::capability::detect_ap_usable_channels(context, snapshot.phy()?).await?;
        if let Some(prepared) = snapshot.prepare(&channels)? {
            let applied = prepared.apply(context)?;
            if let Err(primary) = prepared.check_input(context) {
                return Err(applied.fail(primary));
            }
            applied.commit()?;
            info!(mode=?caps.ap_mode,"AP configuration generation synchronized");
        }
        Ok(())
    }
}

#[async_trait]
impl PlatformNetworkManager for LinuxNetworkManager {
    async fn retire(&self, deadline: Instant) -> NGResult<()> {
        self.state.dbus_conn.retire(deadline).await
    }

    async fn list_interfaces(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<NetworkInterfaceSummary>>> {
        receiving.check().map_err(NGError::network_admission)?;
        let value: NGResult<_> = async {
            let nm = self.nm_proxy().await?;
            let devices = nm
                .get_devices()
                .await
                .map_err(|e| NetworkError::DBusError(format!("GetDevices failed: {e}")))?;

            // Query all devices concurrently for maximum throughput.
            let futures: Vec<_> = devices
                .iter()
                .map(|dev_path| self.build_interface_summary(dev_path))
                .collect();

            let results = futures::future::join_all(futures).await;

            let mut interfaces = Vec::with_capacity(results.len());
            for result in results {
                match result {
                    Ok(Some(summary)) => interfaces.push(summary),
                    Ok(None) => {}
                    Err(error @ NGError::NetworkAdmission(_)) => return Err(error),
                    Err(e) => {
                        warn!("Failed to read device: {e}");
                    }
                }
            }

            // Sort: Ethernet first, then Wi-Fi, then others.
            interfaces.sort_unstable_by_key(|i| match i.kind {
                InterfaceKind::Ethernet => 0,
                InterfaceKind::Wifi => 1,
                InterfaceKind::Bridge => 2,
                _ => 3,
            });

            Ok(interfaces)
        }
        .await;
        let value = value?;
        Ok(receiving.map(|()| value))
    }

    async fn get_interface(
        &self,
        name: &str,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<NetworkInterfaceDetail>> {
        receiving.check().map_err(NGError::network_admission)?;
        let value: NGResult<_> = async {
            let nm = self.nm_proxy().await?;

            // Resolve device path directly by interface name (O(1) via NM D-Bus).
            let dev_path = nm
                .device_by_interface(name)
                .await
                .map_err(|_| NetworkError::InterfaceNotFound(name.to_string()))?;

            let dev_path_ref = ObjectPath::try_from(dev_path.as_str())
                .map_err(|e| NetworkError::DBusError(format!("Invalid device path: {e}")))?;

            let summary = self
                .build_interface_summary(&dev_path)
                .await?
                .ok_or(NetworkError::InterfaceNotFound(name.to_string()))?;

            let dev_props = self
                .get_all_properties(&dev_path_ref, iface::DEVICE)
                .await?;

            let mtu = prop::<u32>(&dev_props, prop::MTU);
            let driver = prop::<String>(&dev_props, prop::DRIVER);
            let firmware_version =
                prop::<String>(&dev_props, "FirmwareVersion").filter(|v| !v.is_empty());

            // Read NM connection UUID from active connection if present.
            let active_connection_path = prop_object_path(&dev_props, prop::ACTIVE_CONNECTION)
                .filter(|p| !p.is_empty() && p != "/");

            let nm_connection_uuid = if let Some(active_path) = active_connection_path {
                let active_ref = ObjectPath::try_from(active_path.as_str()).ok();
                if let Some(active_ref) = active_ref {
                    self.get_all_properties(&active_ref, iface::ACTIVE_CONN)
                        .await
                        .ok()
                        .and_then(|props| prop::<String>(&props, prop::UUID))
                } else {
                    None
                }
            } else {
                None
            };

            let (rx_packets, tx_packets, rx_errors, tx_errors) = read_sysfs_counters(name).await;

            Ok(NetworkInterfaceDetail {
                summary,
                nm_connection_uuid,
                mtu,
                driver,
                firmware_version,
                rx_packets,
                tx_packets,
                rx_errors,
                tx_errors,
            })
        }
        .await;
        let value = value?;
        Ok(receiving.map(|()| value))
    }

    async fn detect_capabilities(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<NetworkCapabilities>> {
        receiving.check().map_err(NGError::network_admission)?;
        let original = receiving.origin().allocation_budget().clone();
        if !original.is_same_domain(&self.state.original) {
            return Err(NGError::network_admission(
                std::io::ErrorKind::InvalidInput.into(),
            ));
        }
        let manager = self.clone();
        let request = Shared::try_new(&original, move || receiving.map(|()| manager))
            .map_err(NGError::network_admission)?;
        super::native_input(request, |request| {
            let runtime =
                tokio::runtime::Handle::try_current().map_err(|_| NGError::ServiceUnavailable)?;
            let context = request.context();
            let _operation = request
                .state
                .operation
                .lock()
                .map_err(|_| NGError::ServiceUnavailable)?;
            let caps = runtime.block_on(request.read_capabilities(&context))?;
            Ok(caps.into_parts().value)
        })
        .await
    }

    async fn configure_interface(
        &self,
        name: &str,
        ip_config: &IpConfig,
        context: &RequestInput<()>,
    ) -> NGResult<()> {
        info!(interface = name, method = ?ip_config.method(), "Configuring interface");

        let nm = self.nm_proxy().await?;

        let device_path = nm
            .device_by_interface(name)
            .await
            .map_err(|_| NetworkError::InterfaceNotFound(name.to_string()))?;

        let dev_path_ref = ObjectPath::try_from(device_path.as_str())
            .map_err(|e| NetworkError::DBusError(format!("Invalid device path: {e}")))?;
        let dev_props = self
            .get_all_properties(&dev_path_ref, iface::DEVICE)
            .await
            .unwrap_or_default();
        let device_type = prop::<u32>(&dev_props, prop::DEVICE_TYPE).unwrap_or(0);
        let is_wifi = device_type == device_type::WIFI;

        let ip_strings =
            Ipv4Input::receive(context, ip_config).map_err(NGError::network_admission)?;

        // ── Path A: update an existing connection profile ──
        //
        // For WiFi this is the *only* valid path — a bare WiFi connection without
        // SSID/security is invalid.  For wired interfaces this is the preferred
        // path when a profile already exists.
        if let Some(settings_path) = self.find_connection_for_interface(name).await? {
            debug!(interface = name, path = %settings_path, "Updating existing NM connection");

            let settings_ref = ObjectPath::try_from(settings_path.as_str())
                .map_err(|e| NetworkError::DBusError(format!("Invalid path: {e}")))?;

            // NM Update() replaces ALL settings — GetSettings first, merge our
            // ipv4 changes, then Update.  This preserves WiFi-specific sections
            // (802-11-wireless, 802-11-wireless-security) intact.
            let current = self.get_connection_settings(&settings_ref).await?.ok_or(
                NetworkError::ConfigError(format!(
                    "Failed to read existing connection settings for {name}"
                )),
            )?;

            let ipv4_owned = build_ipv4_settings_owned(ip_config, &ip_strings)?;
            let current = current
                .modify(|values| {
                    context.reserve(conn::IPV4.len())?;
                    values.insert(conn::IPV4.to_string(), ipv4_owned);
                    Ok(())
                })
                .map_err(NGError::network_admission)?;

            self.state
                .dbus_conn
                .call_method(
                    Some(iface::NM),
                    settings_path.as_str(),
                    Some(iface::SETTINGS_CONN),
                    dbus_method::UPDATE,
                    &(&*current,),
                )
                .await
                .map_err(|e| {
                    NetworkError::ConfigError(format!(
                        "Failed to update connection profile for {name}: {e}"
                    ))
                })?;

            let device_ref = ObjectPath::try_from(device_path.as_str())
                .map_err(|e| NetworkError::DBusError(format!("Invalid path: {e}")))?;
            let root = ObjectPath::try_from("/")
                .map_err(|e| NetworkError::DBusError(format!("Invalid path: {e}")))?;

            nm.activate_connection(&settings_ref, &device_ref, &root)
                .await
                .map_err(|e| {
                    NetworkError::ConfigError(format!(
                        "Failed to reactivate connection for {name}: {e}"
                    ))
                })?;

            info!(
                interface = name,
                "Interface configuration updated and reactivated"
            );
            return Ok(());
        }

        // ── Path B: WiFi with no saved profile — hard reject ──
        if is_wifi {
            return Err(NetworkError::ConfigError(format!(
                "No existing connection profile found for WiFi interface '{name}'. \
                 Connect to a WiFi network first, then configure its IP settings."
            ))
            .into());
        }

        // ── Path C: wired first-time configuration — create new profile ──
        let conn_id = Ipv4Input::text(context, format_args!("{name}-config"))
            .map_err(NGError::network_admission)?;
        let mut conn_settings: HashMap<&str, HashMap<&str, Variant<'_>>> = HashMap::new();

        let mut connection: HashMap<&str, Variant<'_>> = HashMap::new();
        connection.insert(conn::ID, Variant::from(conn_id.as_str()));
        connection.insert(conn::TYPE, Variant::from(conn::ETHERNET));
        connection.insert(conn::INTERFACE_NAME, Variant::from(name));
        connection.insert(conn::AUTOCONNECT, Variant::from(true));
        conn_settings.insert(conn::CONNECTION, connection);

        let ipv4 = build_nm_ipv4_settings(ip_config, &ip_strings)?;
        conn_settings.insert(conn::IPV4, ipv4);

        let mut ipv6: HashMap<&str, Variant<'_>> = HashMap::new();
        ipv6.insert(conn::METHOD, Variant::from(method::AUTO));
        conn_settings.insert(conn::IPV6, ipv6);

        let device_path_ref = ObjectPath::try_from(device_path.as_str())
            .map_err(|e| NetworkError::DBusError(format!("Invalid device path: {e}")))?;
        let root_path = ObjectPath::try_from("/")
            .map_err(|e| NetworkError::DBusError(format!("Invalid root path: {e}")))?;

        nm.add_and_activate_connection(conn_settings, &device_path_ref, &root_path)
            .await
            .map_err(|e| {
                NetworkError::ConfigError(format!("Failed to apply configuration for {name}: {e}"))
            })?;

        info!(
            interface = name,
            "Interface configuration created and applied"
        );
        Ok(())
    }

    async fn scan_wifi(
        &self,
        interface_name: Option<&str>,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<WifiAccessPoint>>> {
        receiving.check().map_err(NGError::network_admission)?;
        let dev_path = self.find_wireless_device(interface_name).await?;
        let dev_path_ref = ObjectPath::try_from(dev_path.as_str())
            .map_err(|e| NetworkError::DBusError(format!("Invalid device path: {e}")))?;

        // Guard: check device state before attempting scan.
        // When the wireless device is UNAVAILABLE (e.g. hostapd holds the radio in
        // AP mode) or UNMANAGED, NM will reject RequestScan with NotAllowed.
        // Return an empty list instead of propagating a confusing error to the caller.
        let dev_state = self
            .received_properties(&dev_path_ref, iface::DEVICE, &receiving)
            .await?
            .as_deref()
            .and_then(|properties| prop::<u32>(properties, prop::STATE))
            .unwrap_or(0);

        if dev_state < device_state::DISCONNECTED {
            debug!(
                state = dev_state,
                "Wi-Fi device not ready for scanning (UNAVAILABLE/UNMANAGED), returning empty list"
            );
            return Ok(receiving.map(|()| Vec::new()));
        }

        let scan_options: HashMap<&str, Variant<'_>> = HashMap::new();
        let wireless_iface = iface::DEVICE_WIRELESS;

        let proxy = self.props_proxy(&dev_path_ref).await?;
        receiving.check().map_err(NGError::network_admission)?;
        let _: () = proxy
            .inner()
            .connection()
            .call_method(
                Some(iface::NM),
                dev_path.as_str(),
                Some(wireless_iface),
                dbus_method::REQUEST_SCAN,
                &(scan_options,),
            )
            .await
            .map(|m| m.body().deserialize::<()>().unwrap_or(()))
            .map_err(|e| NetworkError::WifiScanFailed(format!("RequestScan failed: {e}")))?;

        // Poll for scan completion with adaptive backoff instead of a fixed 2s sleep.
        // NM updates LastScan timestamp when the scan finishes; we poll until it changes
        // or a timeout is reached.
        let scan_timeout = Duration::from_secs(5);
        let scan_start = Instant::now();
        let mut poll_interval = Duration::from_millis(200);

        let last_scan_before: i64 = self
            .get_property(&dev_path_ref, wireless_iface, prop::LAST_SCAN)
            .await
            .ok()
            .and_then(|v| v.downcast_ref::<i64>().ok())
            .unwrap_or(-1);

        loop {
            sleep(poll_interval).await;
            receiving.check().map_err(NGError::network_admission)?;

            let last_scan_now: i64 = self
                .get_property(&dev_path_ref, wireless_iface, prop::LAST_SCAN)
                .await
                .ok()
                .and_then(|v| v.downcast_ref::<i64>().ok())
                .unwrap_or(-1);

            if last_scan_now > last_scan_before {
                break;
            }
            if scan_start.elapsed() >= scan_timeout {
                debug!("Wi-Fi scan poll timed out, reading available results");
                break;
            }
            // Exponential backoff: 200ms → 400ms → 800ms (capped)
            poll_interval = (poll_interval * 2).min(Duration::from_millis(800));
        }

        // Read access points.
        let reply = proxy
            .inner()
            .connection()
            .call_method(
                Some(iface::NM),
                dev_path.as_str(),
                Some(wireless_iface),
                dbus_method::GET_ALL_ACCESS_POINTS,
                &(),
            )
            .await
            .map_err(|e| NetworkError::WifiScanFailed(format!("GetAllAccessPoints failed: {e}")))?;
        receiving.check().map_err(NGError::network_admission)?;
        let body = reply.body();
        let ap_paths = NativeReply::<Vec<OwnedObjectPath>>::decode(
            receiving.origin().allocation_budget(),
            body.data(),
            body.signature(),
        )
        .map_err(|error| match error {
            DecodeFailure::Capacity => {
                NGError::network_admission(std::io::ErrorKind::OutOfMemory.into())
            }
            DecodeFailure::Native(error) => {
                NetworkError::WifiScanFailed(format!("Failed to deserialize AP list: {error}"))
                    .into()
            }
        })?;
        drop(body);
        drop(reply);

        let wifi_props = self
            .received_properties(&dev_path_ref, wireless_iface, &receiving)
            .await?;
        let active_ap = wifi_props
            .as_deref()
            .and_then(|properties| properties.get(prop::ACTIVE_ACCESS_POINT))
            .and_then(|value| value.downcast_ref::<&ObjectPath>().ok())
            .filter(|path| path.as_str() != "/");

        let mut results =
            Buffer::try_with_capacity(receiving.origin().allocation_budget(), ap_paths.len())
                .map_err(NGError::network_admission)?;

        for ap_path in ap_paths.iter() {
            receiving.check().map_err(NGError::network_admission)?;
            let ap_path_ref = match ObjectPath::try_from(ap_path.as_str()) {
                Ok(p) => p,
                Err(_) => continue,
            };

            let Some(ap_props) = self
                .received_properties(&ap_path_ref, iface::ACCESS_POINT, &receiving)
                .await?
            else {
                continue;
            };

            let ssid = match ap_props
                .get(prop::SSID)
                .and_then(|value| value.downcast_ref::<&zbus::Array>().ok())
            {
                Some(array) => {
                    let mut bytes = Buffer::try_with_capacity(
                        receiving.origin().allocation_budget(),
                        array.len(),
                    )
                    .map_err(NGError::network_admission)?;
                    for byte in array
                        .iter()
                        .filter_map(|value| value.downcast_ref::<u8>().ok())
                    {
                        bytes
                            .try_push_with(|| byte)
                            .map_err(NGError::network_admission)?;
                    }
                    receiving
                        .storage_credit()
                        .format(format_args!("{}", settings_data::SsidBytes(&bytes)))
                        .map_err(NGError::network_admission)?
                }
                None => String::new(),
            };
            if ssid.is_empty() {
                continue;
            }
            let address = ap_props
                .get(prop::HW_ADDRESS)
                .and_then(|value| value.downcast_ref::<&str>().ok())
                .unwrap_or_default();
            let bssid = receiving
                .storage_credit()
                .format(format_args!("{address}"))
                .map_err(NGError::network_admission)?;
            let strength = prop::<u8>(&ap_props, prop::STRENGTH).unwrap_or(0);
            let frequency = prop::<u32>(&ap_props, prop::FREQUENCY).unwrap_or(0);
            let max_bitrate = prop::<u32>(&ap_props, prop::MAX_BITRATE);
            let flags = prop::<u32>(&ap_props, prop::FLAGS).unwrap_or(0);
            let wpa_flags = prop::<u32>(&ap_props, prop::WPA_FLAGS).unwrap_or(0);
            let rsn_flags = prop::<u32>(&ap_props, prop::RSN_FLAGS).unwrap_or(0);

            let channel = frequency_to_channel(frequency);
            let band = frequency_to_band(frequency);
            let security = derive_security(flags, wpa_flags, rsn_flags);

            let is_connected = active_ap
                .as_ref()
                .is_some_and(|active| active.as_str() == ap_path.as_str());

            results
                .try_push_with(|| WifiAccessPoint {
                    ssid,
                    bssid,
                    security,
                    band,
                    channel,
                    frequency,
                    signal_dbm: quality_to_rssi(strength),
                    signal_quality: strength,
                    max_bitrate_kbps: max_bitrate,
                    is_connected,
                })
                .map_err(NGError::network_admission)?;
        }

        receiving.check().map_err(NGError::network_admission)?;
        let mut results = results
            .transfer(receiving.storage_credit())
            .map_err(NGError::network_admission)?;
        // Sorting each SSID by strength before deduplication keeps its strongest observation.
        results.sort_unstable_by(|a, b| {
            a.ssid
                .cmp(&b.ssid)
                .then(b.signal_quality.cmp(&a.signal_quality))
        });
        results.dedup_by(|a, b| a.ssid == b.ssid);
        results.sort_unstable_by_key(|ap| std::cmp::Reverse(ap.signal_quality));

        Ok(receiving.map(|()| results))
    }

    async fn wifi_connect_preflight(
        &self,
        request: &RequestInput<WifiConnectRequest>,
    ) -> NGResult<RequestInput<WifiConnectPreflight>> {
        let caps = self.detect_capabilities(request.context()).await?;
        let ap_status = match self.ap_status(&request.context()).await {
            Ok(status) => status,
            Err(
                error @ (NGError::NetworkAdmission(_)
                | NGError::DataAdmission
                | NGError::ApFile(_)
                | NGError::ApChange(_)
                | NGError::ApService(_)
                | NGError::ApServiceFault(_)
                | NGError::NetworkProbe(_)
                | NGError::ServiceUnavailable),
            ) => return Err(error),
            Err(_) => ApStatus {
                active: false,
                interface_name: None,
                ssid: None,
                band: None,
                channel: None,
                frequency: None,
                security: None,
                connected_clients: None,
                ip_address: None,
                prefix_length: None,
                ap_mode: caps.ap_mode,
                sta_will_disconnect: false,
                sta_restore_failed: false,
            },
        };

        let ap_running = ap_status.active;
        let is_exclusive = caps.ap_mode == ApMode::Exclusive;

        let ap_will_stop = ap_running && is_exclusive;
        let connection_will_be_lost = ap_will_stop;

        // Probe whether we can restore AP on a virtual interface after STA connects.
        let ap_can_restore = if ap_will_stop {
            caps.wireless_interfaces
                .iter()
                .any(|i| i.supports_sta_ap_concurrent)
        } else {
            false
        };

        let warnings: &[&str] = match (ap_will_stop, ap_can_restore) {
            (true, true) => &["AP hotspot will briefly stop during the switch. \
                 It will be automatically restored on a virtual interface after \
                 Wi-Fi connection succeeds."],
            (true, false) => &[
                "AP hotspot will be stopped to free the wireless interface. \
                 You will lose your current connection to the gateway. \
                 After connecting, access the gateway via the new Wi-Fi \
                 network's IP address.",
            ],
            (false, _) => &[],
        };
        NetworkFields::preflight(
            request,
            ap_will_stop,
            connection_will_be_lost,
            ap_can_restore,
            warnings,
        )
        .map_err(NGError::network_admission)
    }

    async fn connect_wifi(
        &self,
        request: Shared<RequestInput<WifiConnectRequest>>,
    ) -> NGResult<RequestInput<WifiStaStatus>> {
        info!(ssid = %request.ssid, "Connecting to Wi-Fi network");

        let ssid_bytes = request
            .derive(|| {
                let count = request.ssid.len();
                let credit = request
                    .origin()
                    .allocation_budget()
                    .reserve(count)
                    .ok_or(std::io::ErrorKind::OutOfMemory)?;
                let mut bytes = Vec::new();
                bytes
                    .try_reserve_exact(count)
                    .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
                if bytes.capacity() != count {
                    return Err(std::io::ErrorKind::OutOfMemory.into());
                }
                bytes.extend_from_slice(request.ssid.as_bytes());
                Ok((bytes, credit))
            })
            .map_err(NGError::network_admission)?;

        let default_ip_config = IpConfig::Dhcp {
            dns: None,
            search_domains: None,
        };
        let effective_ip_config = request.ip_config.as_ref().unwrap_or(&default_ip_config);
        let context = request.context();
        let ip_strings = Ipv4Input::receive(&context, effective_ip_config)
            .map_err(NGError::network_admission)?;
        let ipv4 = build_nm_ipv4_settings(effective_ip_config, &ip_strings)?;

        // ─── Orchestrate AP stop if needed (exclusive mode) ───
        let preflight = self.wifi_connect_preflight(&request).await?;
        if preflight.ap_will_stop {
            info!("AP is running in exclusive mode — stopping AP before STA connect");
            self.change_ap_services(&context, ApAction::Stop).await?;
        }

        let dev_path = self
            .find_wireless_device(request.interface_name.as_deref())
            .await?;
        let dev_path_ref = ObjectPath::try_from(dev_path.as_str())
            .map_err(|e| NetworkError::DBusError(format!("Invalid device path: {e}")))?;
        let dev_props = self
            .get_all_properties(&dev_path_ref, iface::DEVICE)
            .await
            .unwrap_or_default();
        let iface_name = prop::<String>(&dev_props, prop::INTERFACE).unwrap_or_default();

        let nm = self.nm_proxy().await?;

        // Build NM connection settings for 802-11-wireless.
        let mut conn_settings: HashMap<&str, HashMap<&str, Variant<'_>>> = HashMap::new();

        let mut connection: HashMap<&str, Variant<'_>> = HashMap::new();
        connection.insert(conn::ID, Variant::from(request.ssid.as_str()));
        connection.insert(conn::TYPE, Variant::from(conn::WIFI));
        connection.insert(conn::AUTOCONNECT, Variant::from(true));
        conn_settings.insert(conn::CONNECTION, connection);

        let mut wireless: HashMap<&str, Variant<'_>> = HashMap::new();
        let ssid_bytes = ssid_bytes.into_parts().value;
        wireless.insert(conn::WIFI_SSID, Variant::from(ssid_bytes));
        wireless.insert(conn::WIFI_MODE, Variant::from(wifi_mode::INFRASTRUCTURE));
        if request.hidden.unwrap_or(false) {
            wireless.insert(conn::WIFI_HIDDEN, Variant::from(true));
        }
        if let Some(bssid) = &request.bssid {
            wireless.insert(conn::WIFI_BSSID, Variant::from(bssid.as_str()));
        }
        conn_settings.insert(conn::WIFI, wireless);

        if let Some(password) = &request.password {
            if !password.is_empty() {
                let mut security: HashMap<&str, Variant<'_>> = HashMap::new();
                security.insert(conn::KEY_MGMT, Variant::from(key_mgmt::WPA_PSK));
                security.insert(conn::PSK, Variant::from(password.as_str()));
                conn_settings.insert(conn::WIFI_SECURITY, security);
            }
        }

        conn_settings.insert(conn::IPV4, ipv4);

        let mut ipv6: HashMap<&str, Variant<'_>> = HashMap::new();
        ipv6.insert(conn::METHOD, Variant::from(method::AUTO));
        conn_settings.insert(conn::IPV6, ipv6);

        let root_path = ObjectPath::try_from("/")
            .map_err(|e| NetworkError::DBusError(format!("Invalid root path: {e}")))?;

        let (conn_settings_path, active_conn_path) = nm
            .add_and_activate_connection(conn_settings, &dev_path_ref, &root_path)
            .await
            .map_err(|e| {
                NetworkError::WifiError(format!("Failed to connect to '{}': {e}", request.ssid))
            })?;

        // Poll connection state until activated or failed.
        let timeout_secs: u64 = 30;
        let start = Instant::now();
        let active_path_ref = ObjectPath::try_from(active_conn_path.as_str())
            .map_err(|e| NetworkError::DBusError(format!("Invalid active conn path: {e}")))?;
        let mut saw_connect_progress = false;

        let result = loop {
            if start.elapsed() > Duration::from_secs(timeout_secs) {
                break Err(NetworkError::WifiError(format!(
                    "WIFI_TIMEOUT: connection to '{}' timed out after {}s",
                    request.ssid, timeout_secs
                )));
            }

            let state = self
                .get_property(&active_path_ref, iface::ACTIVE_CONN, prop::STATE)
                .await
                .ok()
                .and_then(|v| v.downcast_ref::<u32>().ok())
                .unwrap_or(0);
            let dev_state = self
                .get_property(&dev_path_ref, iface::DEVICE, prop::STATE)
                .await
                .ok()
                .and_then(|v| v.downcast_ref::<u32>().ok())
                .unwrap_or(0);

            if dev_state >= device_state::PREPARE && dev_state != device_state::FAILED {
                saw_connect_progress = true;
            }

            match state {
                active_conn_state::ACTIVATED => {
                    info!(ssid = %request.ssid, "Wi-Fi connection established");
                    break Ok(());
                }
                active_conn_state::DEACTIVATED => {
                    break Err(NetworkError::WifiError(format!(
                        "WIFI_ASSOCIATION_FAILED: connection to '{}' was rejected or failed",
                        request.ssid
                    )));
                }
                _ => {
                    if dev_state == device_state::FAILED {
                        break Err(NetworkError::WifiError(format!(
                            "WIFI_AUTH_FAILED: connection to '{}' failed during authentication or association",
                            request.ssid
                        )));
                    }

                    if saw_connect_progress && dev_state == device_state::DISCONNECTED {
                        break Err(NetworkError::WifiError(format!(
                            "WIFI_HANDSHAKE_FAILED: connection to '{}' failed before activation (device returned to disconnected state on {})",
                            request.ssid,
                            iface_name
                        )));
                    }

                    sleep(Duration::from_millis(500)).await;
                }
            }
        };

        // On failure or timeout, clean up the NM connection profile and — critically
        // — if we stopped AP to attempt the connection, restart it so the user can
        // still reach the gateway via the AP hotspot.
        if let Err(e) = result {
            warn!(error = %e, "Wi-Fi connection failed, cleaning up NM connection profile");
            self.cleanup_connection_profile(&active_conn_path, &conn_settings_path)
                .await;

            if preflight.ap_will_stop {
                warn!("STA connection failed after AP was stopped — restarting AP as fallback");
                if let Err(ap_err) = self.change_ap_services(&context, ApAction::Start).await {
                    warn!(error = %ap_err, "Failed to restart AP fallback after STA failure");
                } else {
                    info!("AP restarted as fallback — gateway is reachable via AP hotspot");
                }
            }

            return Err(e.into());
        }

        // ─── Post-connect AP handling ───
        if preflight.ap_will_stop {
            if preflight.ap_can_restore {
                // Hardware supports concurrent STA+AP (e.g. Realtek via virtual interface).
                info!("STA connected — restoring AP on virtual interface");
                self.try_restore_ap_concurrent(&request.context()).await?;
            } else {
                // True exclusive mode — AP stays off, STA is now the management channel.
                info!(
                    "STA connected in exclusive mode — AP remains off. \
                     Gateway is now reachable via the new Wi-Fi network."
                );
            }
        }

        self.wifi_sta_status(request.interface_name.as_deref(), request.context())
            .await
    }

    async fn disconnect_wifi(
        &self,
        request: Shared<RequestInput<WifiDisconnectRequest>>,
    ) -> NGResult<()> {
        info!("Disconnecting Wi-Fi STA");

        self.disconnect_wifi_inner(
            request.interface_name.as_deref(),
            request.disable_autoconnect,
        )
        .await?;

        // Evaluate AP restore only for user-initiated disconnects (via API).
        // Internal callers (e.g. start_ap) manage AP lifecycle themselves.
        self.evaluate_and_restore_ap(&request.context()).await?;

        Ok(())
    }

    async fn list_saved_wifi_connections(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<SavedWifiConnection>>> {
        receiving.check().map_err(NGError::network_admission)?;
        let value: NGResult<_> = async {
            if !self
                .state
                .original
                .is_same_domain(receiving.origin().allocation_budget())
            {
                return Err(NGError::network_admission(
                    std::io::ErrorKind::InvalidInput.into(),
                ));
            }
            let conn_paths: Vec<OwnedObjectPath> = self
                .state
                .dbus_conn
                .call_method(
                    Some(iface::NM),
                    settings_path::ROOT,
                    Some(iface::SETTINGS),
                    dbus_method::LIST_CONNECTIONS,
                    &(),
                )
                .await
                .map_err(|e| NetworkError::DBusError(format!("ListConnections failed: {e}")))?
                .body()
                .deserialize::<Vec<OwnedObjectPath>>()
                .map_err(|e| {
                    NetworkError::DBusError(format!("ListConnections parse failed: {e}"))
                })?;

            let active_uuids = self.collect_active_connection_uuids().await;
            let mut saved = SavedConnections::new(&self.state.original);
            for conn_path in &conn_paths {
                let conn_ref = match ObjectPath::try_from(conn_path.as_str()) {
                    Ok(path) => path,
                    Err(_) => continue,
                };
                let Some(settings) = self.get_connection_settings(&conn_ref).await? else {
                    continue;
                };
                let Some(connection) = settings.get(conn::CONNECTION) else {
                    continue;
                };
                if settings_text(connection, conn::TYPE) != Some(conn::WIFI) {
                    continue;
                }
                let Some(uuid) = settings_text(connection, conn::UUID) else {
                    continue;
                };
                let Some(ssid_array) = settings
                    .get(conn::WIFI)
                    .and_then(|section| section.get(conn::WIFI_SSID))
                    .and_then(|value| value.downcast_ref::<&zbus::Array>().ok())
                else {
                    continue;
                };
                if !ssid_array
                    .iter()
                    .any(|value| value.downcast_ref::<u8>().is_ok())
                {
                    continue;
                }
                saved.reserve_row().map_err(NGError::network_admission)?;
                let uuid = saved.text(uuid).map_err(NGError::network_admission)?;
                let ssid = saved
                    .native_ssid(ssid_array)
                    .map_err(NGError::network_admission)?;
                let autoconnect = settings_bool(connection, conn::AUTOCONNECT).unwrap_or(true);
                let timestamp = settings_u64(connection, conn::TIMESTAMP);
                let security = settings
                    .get(conn::WIFI_SECURITY)
                    .and_then(|section| settings_text(section, conn::KEY_MGMT))
                    .map(|value| match value {
                        "wpa-psk" => WifiSecurity::Wpa2Psk,
                        "sae" => WifiSecurity::Wpa3Sae,
                        "wpa-eap" | "wpa-eap-suite-b-192" => WifiSecurity::Wpa2Enterprise,
                        "ieee8021x" => WifiSecurity::WpaEnterprise,
                        "none" => WifiSecurity::Open,
                        _ => WifiSecurity::Unknown,
                    })
                    .unwrap_or(WifiSecurity::Open);
                let ipv4 = settings.get(conn::IPV4);
                let method = ipv4.and_then(|section| settings_text(section, conn::METHOD));
                let ip_config = match method {
                    Some(method::MANUAL) => {
                        let (ip_address, prefix_length) = ipv4
                            .and_then(parse_settings_address_data)
                            .unwrap_or((IpAddr::V4(Ipv4Addr::UNSPECIFIED), 24));
                        let gateway = ipv4
                            .and_then(|section| settings_text(section, conn::GATEWAY))
                            .and_then(|value| value.parse::<IpAddr>().ok());
                        let dns = ipv4
                            .and_then(|section| section.get(conn::DNS))
                            .and_then(|value| value.downcast_ref::<&zbus::Array>().ok())
                            .map(|values| saved.native_dns(values))
                            .transpose()
                            .map_err(NGError::network_admission)?
                            .filter(|values| !values.is_empty());
                        let search_domains = ipv4
                            .and_then(|section| section.get(conn::DNS_SEARCH))
                            .and_then(|value| value.downcast_ref::<&zbus::Array>().ok())
                            .map(|values| saved.native_domains(values))
                            .transpose()
                            .map_err(NGError::network_admission)?
                            .filter(|values| !values.is_empty());
                        IpConfig::Static {
                            config: StaticIpConfig {
                                ip_address,
                                prefix_length,
                                gateway,
                                dns,
                                search_domains,
                            },
                        }
                    }
                    Some(method::DISABLED) => IpConfig::Disabled,
                    _ => IpConfig::Dhcp {
                        dns: None,
                        search_domains: None,
                    },
                };
                let is_active = active_uuids.contains(&uuid);
                saved
                    .push(SavedWifiConnection {
                        uuid,
                        ssid,
                        is_active,
                        autoconnect,
                        security,
                        ip_config,
                        last_connected: timestamp,
                    })
                    .map_err(NGError::network_admission)?;
            }
            saved.sort_linux();
            saved
                .finish(receiving.storage_credit())
                .map_err(NGError::network_admission)
        }
        .await;
        let value = value?;
        Ok(receiving.map(|()| value))
    }

    async fn forget_wifi(&self, request: Shared<RequestInput<ForgetWifiRequest>>) -> NGResult<()> {
        info!(uuid = %request.uuid, "Forgetting saved Wi-Fi connection");

        let conn_paths: Vec<OwnedObjectPath> = self
            .state
            .dbus_conn
            .call_method(
                Some(iface::NM),
                settings_path::ROOT,
                Some(iface::SETTINGS),
                dbus_method::LIST_CONNECTIONS,
                &(),
            )
            .await
            .map_err(|e| NetworkError::DBusError(format!("ListConnections failed: {e}")))?
            .body()
            .deserialize::<Vec<OwnedObjectPath>>()
            .map_err(|e| NetworkError::DBusError(format!("ListConnections parse failed: {e}")))?;

        let mut target_path: Option<String> = None;
        let mut target_ssid = String::new();

        for conn_path in &conn_paths {
            let conn_path_ref = match ObjectPath::try_from(conn_path.as_str()) {
                Ok(p) => p,
                Err(_) => continue,
            };

            let settings = match self.get_connection_settings(&conn_path_ref).await? {
                Some(s) => s,
                None => continue,
            };

            let conn_section = match settings.get(conn::CONNECTION) {
                Some(s) => s,
                None => continue,
            };

            let conn_type = settings_str(conn_section, conn::TYPE);
            if conn_type.as_deref() != Some(conn::WIFI) {
                continue;
            }

            let uuid = settings_str(conn_section, conn::UUID);

            if uuid.as_deref() == Some(&request.uuid) {
                target_path = Some(conn_path.to_string());
                let ssid = settings_text(conn_section, conn::ID).unwrap_or(&request.uuid);
                target_ssid = request
                    .derive(|| {
                        let mut credit =
                            ByteLease::new(request.origin().allocation_budget().clone());
                        let copy = settings_data::text(&mut credit, ssid)?;
                        // Preserve capacity for the same field while native error Display builds its receiving String.
                        if !credit.grow(ssid.len()) {
                            return Err(std::io::ErrorKind::OutOfMemory.into());
                        }
                        Ok((copy, credit))
                    })
                    .map_err(NGError::network_admission)?
                    .into_parts()
                    .value;
                break;
            }
        }

        let settings_path =
            target_path.ok_or(NetworkError::WifiConnectionNotFound(request.uuid.clone()))?;

        // If the connection is currently active, deactivate it first.
        let nm = self.nm_proxy().await?;
        if let Some(active_path) = self.active_connection_by_uuid(&request.uuid).await {
            let active_ref = ObjectPath::try_from(active_path.as_str())
                .map_err(|e| NetworkError::DBusError(format!("Invalid path: {e}")))?;
            if let Err(e) = nm.deactivate_connection(&active_ref).await {
                return Err(NetworkError::WifiForgetFailed {
                    ssid: target_ssid,
                    reason: format!("Deactivation failed: {e}"),
                }
                .into());
            }
            info!(ssid = %target_ssid, "Deactivated active connection before deletion");
        }

        // Delete the connection profile.
        if let Err(error) = self
            .state
            .dbus_conn
            .call_method(
                Some(iface::NM),
                settings_path.as_str(),
                Some(iface::SETTINGS_CONN),
                dbus_method::DELETE,
                &(),
            )
            .await
        {
            return Err(NetworkError::WifiForgetFailed {
                ssid: target_ssid,
                reason: format!("Delete failed: {error}"),
            }
            .into());
        }

        info!(ssid = %target_ssid, uuid = %request.uuid, "Wi-Fi connection profile deleted");

        self.evaluate_and_restore_ap(&request.context()).await?;

        Ok(())
    }

    async fn wifi_sta_status(
        &self,
        interface_name: Option<&str>,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<WifiStaStatus>> {
        receiving.check().map_err(NGError::network_admission)?;
        let value: NGResult<_> = async {
            let dev_path = match self.find_wireless_device(interface_name).await {
                Ok(p) => p,
                Err(_) => {
                    return Ok(WifiStaStatus::default());
                }
            };

            let dev_path_ref = ObjectPath::try_from(dev_path.as_str())
                .map_err(|e| NetworkError::DBusError(format!("Invalid device path: {e}")))?;

            let dev_props = self
                .get_all_properties(&dev_path_ref, iface::DEVICE)
                .await?;

            let iface_name = prop::<String>(&dev_props, prop::INTERFACE);
            let state = prop::<u32>(&dev_props, prop::STATE).unwrap_or(0);
            let speed = prop::<u32>(&dev_props, prop::SPEED);

            if state != device_state::ACTIVATED {
                return Ok(WifiStaStatus {
                    interface_name: iface_name,
                    speed_mbps: speed,
                    ..Default::default()
                });
            }

            // Read active AP properties.
            let wifi_props = self
                .get_all_properties(&dev_path_ref, iface::DEVICE_WIRELESS)
                .await
                .unwrap_or_default();

            let (ssid, bssid, security, band, channel, frequency, signal_dbm, signal_quality) =
                if let Some(ap_path) =
                    prop_object_path(&wifi_props, prop::ACTIVE_ACCESS_POINT).filter(|p| p != "/")
                {
                    let ap_path_ref = ObjectPath::try_from(ap_path.as_str())
                        .map_err(|e| NetworkError::DBusError(format!("Invalid AP path: {e}")))?;
                    let ap_props = self
                        .get_all_properties(&ap_path_ref, iface::ACCESS_POINT)
                        .await
                        .unwrap_or_default();

                    let ssid = prop_byte_array(&ap_props, prop::SSID)
                        .map(|b| String::from_utf8_lossy(&b).to_string());
                    let bssid = prop::<String>(&ap_props, prop::HW_ADDRESS);
                    let strength = prop::<u8>(&ap_props, prop::STRENGTH).unwrap_or(0);
                    let freq = prop::<u32>(&ap_props, prop::FREQUENCY).unwrap_or(0);
                    let flags = prop::<u32>(&ap_props, prop::FLAGS).unwrap_or(0);
                    let wpa_flags = prop::<u32>(&ap_props, prop::WPA_FLAGS).unwrap_or(0);
                    let rsn_flags = prop::<u32>(&ap_props, prop::RSN_FLAGS).unwrap_or(0);

                    (
                        ssid,
                        bssid,
                        Some(derive_security(flags, wpa_flags, rsn_flags)),
                        Some(frequency_to_band(freq)),
                        Some(frequency_to_channel(freq)),
                        Some(freq),
                        Some(quality_to_rssi(strength)),
                        Some(strength),
                    )
                } else {
                    (None, None, None, None, None, None, None, None)
                };

            // Read IP configuration.
            let ip4 = match self.read_ipv4_config(&dev_props).await {
                Err(error @ NGError::NetworkAdmission(_)) => return Err(error),
                native => native.ok(),
            };
            let ip_address = ip4
                .as_ref()
                .and_then(|c| c.addresses.first())
                .map(|a| a.address);
            let gateway = ip4.as_ref().and_then(|c| c.gateway);
            let dns = ip4.as_ref().map(|c| c.dns.clone()).unwrap_or_default();

            Ok(WifiStaStatus {
                connected: true,
                interface_name: iface_name,
                ssid,
                bssid,
                security,
                band,
                channel,
                frequency,
                signal_dbm,
                signal_quality,
                ip_address,
                gateway,
                dns,
                speed_mbps: speed,
                connected_secs: None,
            })
        }
        .await;
        let value = value?;
        Ok(receiving.map(|()| value))
    }

    async fn ap_status(&self, context: &RequestInput<()>) -> NGResult<ApStatus> {
        context.check().map_err(NGError::network_admission)?;
        let original = context.origin().allocation_budget().clone();
        if !original.is_same_domain(&self.state.original) {
            return Err(NGError::network_admission(
                std::io::ErrorKind::InvalidInput.into(),
            ));
        }
        let manager = self.clone();
        let context = context.context();
        let request = Shared::try_new(&original, move || context.map(|()| manager))
            .map_err(NGError::network_admission)?;
        let result = super::native_input(request, |request| {
            let runtime =
                tokio::runtime::Handle::try_current().map_err(|_| NGError::ServiceUnavailable)?;
            let context = request.context();
            let _operation = request
                .state
                .operation
                .lock()
                .map_err(|_| NGError::ServiceUnavailable)?;
            runtime.block_on(request.read_ap_status(&context))
        })
        .await?;
        Ok(result.into_parts().value)
    }

    async fn start_ap(&self, context: RequestInput<()>) -> NGResult<ApStatus> {
        let original = context.origin().allocation_budget().clone();
        if !original.is_same_domain(&self.state.original) {
            return Err(NGError::network_admission(
                std::io::ErrorKind::InvalidInput.into(),
            ));
        }
        let manager = self.clone();
        let request = Shared::try_new(&original, move || context.map(|()| manager))
            .map_err(NGError::network_admission)?;
        let completed = super::native_input(request, |request| {
            request.check().map_err(NGError::network_admission)?;
            let runtime =
                tokio::runtime::Handle::try_current().map_err(|_| NGError::ServiceUnavailable)?;
            let context = request.context();
            let _operation = request
                .state
                .operation
                .lock()
                .map_err(|_| NGError::ServiceUnavailable)?;
            request.check().map_err(NGError::network_admission)?;
            runtime.block_on(request.start_ap_inner(&context))
        })
        .await?;
        Ok(completed.into_parts().value)
    }

    async fn stop_ap(&self, context: RequestInput<()>) -> NGResult<ApStatus> {
        let original = context.origin().allocation_budget().clone();
        if !original.is_same_domain(&self.state.original) {
            return Err(NGError::network_admission(
                std::io::ErrorKind::InvalidInput.into(),
            ));
        }
        let manager = self.clone();
        let request = Shared::try_new(&original, move || context.map(|()| manager))
            .map_err(NGError::network_admission)?;
        let completed = super::native_input(request, |request| {
            request.check().map_err(NGError::network_admission)?;
            let runtime =
                tokio::runtime::Handle::try_current().map_err(|_| NGError::ServiceUnavailable)?;
            let context = request.context();
            let _operation = request
                .state
                .operation
                .lock()
                .map_err(|_| NGError::ServiceUnavailable)?;
            request.check().map_err(NGError::network_admission)?;
            runtime.block_on(request.stop_ap_inner(&context))
        })
        .await?;
        Ok(completed.into_parts().value)
    }

    async fn configure_ap(&self, config: RequestInput<ConfigureApRequest>) -> NGResult<ApStatus> {
        config.check().map_err(NGError::network_admission)?;
        let original = config.origin().allocation_budget().clone();
        if !original.is_same_domain(&self.state.original) {
            return Err(NGError::ServiceUnavailable);
        }
        let manager = self.clone();
        let request = Shared::try_new(&original, move || config.map(|config| (manager, config)))
            .map_err(NGError::network_admission)?;
        let completed = super::native_input(request, |request| {
            let manager = &request.0;
            let config = &request.1;
            let context = request.context();
            let _operation = manager
                .state
                .operation
                .lock()
                .map_err(|_| NGError::ServiceUnavailable)?;
            context.check().map_err(NGError::network_admission)?;
            let runtime =
                tokio::runtime::Handle::try_current().map_err(|_| NGError::ServiceUnavailable)?;
            // The original operation lock covers source reading, borrowing, render, publication,
            // service decision and final status. No separate read/write job can lose another patch.
            let files = CurrentApFiles::read(&context, AP_CONFIG_DIR)?;
            let render = files
                .rendering(&context, config)
                .map_err(NGError::network_admission)?;
            let prepared = ap_config::PreparedApConfig::receive(&render, AP_CONFIG_DIR)?;
            drop(render);
            drop(files);
            let mut mgr = ApServiceManager::receive(
                &context,
                &manager.state.dbus_conn,
                &manager.state.services,
            )?;
            let running = runtime.block_on(mgr.status())?.ap_broadcasting();
            let applied = prepared.apply(&context)?;
            runtime.block_on(async {
                let restart = config.restart.unwrap_or(true);
                if restart && running {
                    if let Err(primary) = mgr.restart_hostapd().await {
                        return Err(applied.fail_after(primary, mgr.rollback()).await);
                    }
                }
                if let Err(primary) = prepared.check_input(&context) {
                    return Err(applied
                        .fail_after(primary, async {
                            if restart && running {
                                mgr.rollback().await
                            } else {
                                Ok(())
                            }
                        })
                        .await);
                }
                applied.commit()?;
                mgr.commit().await?;
                context.check().map_err(NGError::network_admission)?;
                manager.read_ap_status(&context).await
            })
        })
        .await?;
        Ok(completed.into_parts().value)
    }
}

// ─── Helper Functions ───

// ─── Shared IPv4 NM Settings Builder ───

/// Convert the closed non-fd argument surface without panicking on a native error.
fn to_owned_value(value: Variant<'_>) -> NGResult<OwnedVariant> {
    OwnedVariant::try_from(value).map_err(|_| ng_gateway_domain::error::NGError::ServiceUnavailable)
}

/// Admit exposed native array records and copied text; private HashMap nodes are excluded.
fn admit_ipv4_values(config: &IpConfig, input: &Ipv4Input, owned: bool) -> NGResult<()> {
    let (dns, domains) = match config {
        IpConfig::Dhcp {
            dns,
            search_domains,
        } => (
            dns.as_deref().unwrap_or_default(),
            search_domains.as_deref().unwrap_or_default(),
        ),
        IpConfig::Static { config } => (
            config.dns.as_deref().unwrap_or_default(),
            config.search_domains.as_deref().unwrap_or_default(),
        ),
        IpConfig::Disabled => (&[][..], &[][..]),
    };
    let count = dns
        .iter()
        .filter(|value| value.is_ipv4())
        .count()
        .checked_add(domains.len())
        .ok_or(ng_gateway_domain::error::NGError::DataAdmission)?;
    let count = count
        .checked_add(usize::from(matches!(config, IpConfig::Static { .. })))
        .and_then(|count| count.checked_mul(if owned { 2 } else { 1 }))
        .ok_or(ng_gateway_domain::error::NGError::DataAdmission)?;
    let mut bytes = std::alloc::Layout::array::<Variant<'_>>(count)
        .map_err(|_| ng_gateway_domain::error::NGError::DataAdmission)?
        .size();
    if matches!(config, IpConfig::Static { .. }) {
        bytes = bytes
            .checked_add(std::mem::size_of::<HashMap<&str, Variant<'_>>>())
            .ok_or(ng_gateway_domain::error::NGError::DataAdmission)?;
    }
    if owned {
        let method = match config {
            IpConfig::Dhcp { .. } => method::AUTO,
            IpConfig::Static { .. } => method::MANUAL,
            IpConfig::Disabled => method::DISABLED,
        };
        bytes = bytes
            .checked_add(method.len())
            .ok_or(ng_gateway_domain::error::NGError::DataAdmission)?;
        for value in domains
            .iter()
            .map(String::as_str)
            .chain(input.addr_str.as_deref())
            .chain(input.gw_str.as_deref())
        {
            bytes = bytes
                .checked_add(value.len())
                .ok_or(ng_gateway_domain::error::NGError::DataAdmission)?;
        }
        if matches!(config, IpConfig::Static { .. }) {
            bytes = bytes
                .checked_add(prop::ADDR_KEY_ADDRESS.len() + prop::ADDR_KEY_PREFIX.len())
                .ok_or(ng_gateway_domain::error::NGError::DataAdmission)?;
        }
    }
    input
        .context
        .reserve(bytes)
        .map_err(NGError::network_admission)
}

/// Build NM IPv4 settings as `HashMap<String, OwnedVariant>` for merging into
/// existing connection settings via GetSettings → modify → Update.
///
/// Unlike [`build_nm_ipv4_settings`] (which returns borrowed `Variant<'a>`), this
/// produces owned values compatible with the `HashMap<String, HashMap<String, OwnedVariant>>`
/// returned by `GetSettings()`.
fn build_ipv4_settings_owned(
    ip_config: &IpConfig,
    strings: &Ipv4Input,
) -> NGResult<HashMap<String, OwnedVariant>> {
    admit_ipv4_values(ip_config, strings, true)?;
    let mut ipv4: HashMap<String, OwnedVariant> = HashMap::new();
    match ip_config {
        IpConfig::Dhcp {
            dns,
            search_domains,
        } => {
            ipv4.insert(
                Ipv4Input::text(&strings.context, format_args!("{}", conn::METHOD))
                    .map_err(NGError::network_admission)?,
                to_owned_value(Variant::from(method::AUTO))?,
            );
            if let Some(dns_addrs) = dns {
                let dns_u32s = strings.dns(dns_addrs).map_err(NGError::network_admission)?;
                if !dns_u32s.is_empty() {
                    ipv4.insert(
                        Ipv4Input::text(&strings.context, format_args!("{}", conn::DNS))
                            .map_err(NGError::network_admission)?,
                        to_owned_value(Variant::from(dns_u32s))?,
                    );
                }
            }
            if let Some(domains) = search_domains {
                if !domains.is_empty() {
                    let domain_strs: Vec<&str> = strings
                        .domains(domains)
                        .map_err(NGError::network_admission)?;
                    ipv4.insert(
                        Ipv4Input::text(&strings.context, format_args!("{}", conn::DNS_SEARCH))
                            .map_err(NGError::network_admission)?,
                        to_owned_value(Variant::from(domain_strs))?,
                    );
                }
            }
        }
        IpConfig::Static { config: sc } => {
            ipv4.insert(
                Ipv4Input::text(&strings.context, format_args!("{}", conn::METHOD))
                    .map_err(NGError::network_admission)?,
                to_owned_value(Variant::from(method::MANUAL))?,
            );

            if let Some(ip_s) = strings.addr_str.as_deref() {
                let prefix_u32 = sc.prefix_length as u32;
                let mut addr_dict: HashMap<&str, Variant<'_>> = HashMap::new();
                addr_dict.insert(prop::ADDR_KEY_ADDRESS, Variant::from(ip_s));
                addr_dict.insert(prop::ADDR_KEY_PREFIX, Variant::from(prefix_u32));
                let mut addresses = Vec::new();
                addresses
                    .try_reserve_exact(1)
                    .map_err(|_| ng_gateway_domain::error::NGError::DataAdmission)?;
                if addresses.capacity() != 1 {
                    return Err(ng_gateway_domain::error::NGError::DataAdmission);
                }
                addresses.push(addr_dict);
                let value = to_owned_value(Variant::from(addresses))?;
                ipv4.insert(
                    Ipv4Input::text(&strings.context, format_args!("{}", conn::ADDRESS_DATA))
                        .map_err(NGError::network_admission)?,
                    value,
                );
            }

            if let Some(gw) = strings.gw_str.as_deref() {
                ipv4.insert(
                    Ipv4Input::text(&strings.context, format_args!("{}", conn::GATEWAY))
                        .map_err(NGError::network_admission)?,
                    to_owned_value(Variant::from(gw))?,
                );
            }

            let dns_u32s: Vec<u32> = strings
                .dns(sc.dns.as_deref().unwrap_or_default())
                .map_err(NGError::network_admission)?;
            if !dns_u32s.is_empty() {
                ipv4.insert(
                    Ipv4Input::text(&strings.context, format_args!("{}", conn::DNS))
                        .map_err(NGError::network_admission)?,
                    to_owned_value(Variant::from(dns_u32s))?,
                );
            }

            if let Some(domains) = &sc.search_domains {
                if !domains.is_empty() {
                    let domain_strs: Vec<&str> = strings
                        .domains(domains)
                        .map_err(NGError::network_admission)?;
                    ipv4.insert(
                        Ipv4Input::text(&strings.context, format_args!("{}", conn::DNS_SEARCH))
                            .map_err(NGError::network_admission)?,
                        to_owned_value(Variant::from(domain_strs))?,
                    );
                }
            }
        }
        IpConfig::Disabled => {
            ipv4.insert(
                Ipv4Input::text(&strings.context, format_args!("{}", conn::METHOD))
                    .map_err(NGError::network_admission)?,
                to_owned_value(Variant::from(method::DISABLED))?,
            );
        }
    }
    Ok(ipv4)
}

/// Build NM D-Bus IPv4 settings dict from the unified [`IpConfig`] enum.
///
/// Shared between `configure_interface` (path C) and `connect_wifi` to
/// eliminate duplicated IP configuration logic. The `strings` parameter must
/// be pre-computed via [`Ipv4Input::receive`] and must outlive the
/// returned `HashMap`.
fn build_nm_ipv4_settings<'a>(
    ip_config: &'a IpConfig,
    strings: &'a Ipv4Input,
) -> NGResult<HashMap<&'a str, Variant<'a>>> {
    admit_ipv4_values(ip_config, strings, false)?;
    let mut ipv4: HashMap<&str, Variant<'_>> = HashMap::new();
    match ip_config {
        IpConfig::Dhcp {
            dns,
            search_domains,
        } => {
            ipv4.insert(conn::METHOD, Variant::from(method::AUTO));
            if let Some(dns_addrs) = dns {
                let dns_u32s = strings.dns(dns_addrs).map_err(NGError::network_admission)?;
                if !dns_u32s.is_empty() {
                    ipv4.insert(conn::DNS, Variant::from(dns_u32s));
                }
            }
            if let Some(domains) = search_domains {
                if !domains.is_empty() {
                    let domain_strs: Vec<&str> = strings
                        .domains(domains)
                        .map_err(NGError::network_admission)?;
                    ipv4.insert(conn::DNS_SEARCH, Variant::from(domain_strs));
                }
            }
        }
        IpConfig::Static { config: sc } => {
            ipv4.insert(conn::METHOD, Variant::from(method::MANUAL));

            if let Some(ip_s) = strings.addr_str.as_deref() {
                let prefix_u32 = sc.prefix_length as u32;
                let mut addr_dict: HashMap<&str, Variant<'_>> = HashMap::new();
                addr_dict.insert(prop::ADDR_KEY_ADDRESS, Variant::from(ip_s));
                addr_dict.insert(prop::ADDR_KEY_PREFIX, Variant::from(prefix_u32));
                let mut addresses = Vec::new();
                addresses
                    .try_reserve_exact(1)
                    .map_err(|_| ng_gateway_domain::error::NGError::DataAdmission)?;
                if addresses.capacity() != 1 {
                    return Err(ng_gateway_domain::error::NGError::DataAdmission);
                }
                addresses.push(addr_dict);
                ipv4.insert(conn::ADDRESS_DATA, Variant::from(addresses));
            }

            if let Some(gw) = strings.gw_str.as_deref() {
                ipv4.insert(conn::GATEWAY, Variant::from(gw));
            }

            let dns_u32s: Vec<u32> = strings
                .dns(sc.dns.as_deref().unwrap_or_default())
                .map_err(NGError::network_admission)?;
            if !dns_u32s.is_empty() {
                ipv4.insert(conn::DNS, Variant::from(dns_u32s));
            }

            if let Some(domains) = &sc.search_domains {
                if !domains.is_empty() {
                    let domain_strs: Vec<&str> = strings
                        .domains(domains)
                        .map_err(NGError::network_admission)?;
                    ipv4.insert(conn::DNS_SEARCH, Variant::from(domain_strs));
                }
            }
        }
        IpConfig::Disabled => {
            ipv4.insert(conn::METHOD, Variant::from(method::DISABLED));
        }
    }
    Ok(ipv4)
}

// ─── NM GetSettings() Parsing Helpers ───

/// Borrow a native text value while its actual SettingsReply remains alive.
fn settings_text<'a>(section: &'a HashMap<String, OwnedVariant>, key: &str) -> Option<&'a str> {
    section
        .get(key)
        .and_then(|value| value.downcast_ref::<&str>().ok())
}

/// Extract a string value from NM connection settings section.
fn settings_str(section: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    section
        .get(key)
        .and_then(|v| v.downcast_ref::<&str>().ok().map(|s| s.to_string()))
}

/// Extract a boolean value from NM connection settings section.
fn settings_bool(section: &HashMap<String, OwnedVariant>, key: &str) -> Option<bool> {
    section.get(key).and_then(|v| v.downcast_ref::<bool>().ok())
}

/// Extract a u64 value from NM connection settings section.
fn settings_u64(section: &HashMap<String, OwnedVariant>, key: &str) -> Option<u64> {
    section.get(key).and_then(|v| v.downcast_ref::<u64>().ok())
}

/// Parse `address-data` from NM connection settings (ipv4 section).
///
/// Returns (ip_address, prefix_length) of the first address entry.
fn parse_settings_address_data(
    ipv4_section: &HashMap<String, OwnedVariant>,
) -> Option<(IpAddr, u8)> {
    let addr_data = ipv4_section.get(conn::ADDRESS_DATA)?;
    let arr = addr_data.downcast_ref::<&zbus::Array>().ok()?;
    let first = arr.iter().next()?;
    let dict = first.downcast_ref::<&zbus::Dict>().ok()?;
    let address =
        dict_lookup_str(dict, prop::ADDR_KEY_ADDRESS).and_then(|s| s.parse::<IpAddr>().ok())?;
    let prefix = dict_lookup_u32(dict, prop::ADDR_KEY_PREFIX).unwrap_or(24) as u8;
    Some((address, prefix))
}

// ─── Device Type / State Mapping ───

/// Map NM DeviceType to our InterfaceKind.
fn nm_device_kind(device_type: u32) -> InterfaceKind {
    match device_type {
        device_type::ETHERNET => InterfaceKind::Ethernet,
        device_type::WIFI => InterfaceKind::Wifi,
        device_type::BRIDGE => InterfaceKind::Bridge,
        device_type::VLAN => InterfaceKind::Vlan,
        14 => InterfaceKind::Loopback, // NM_DEVICE_TYPE_GENERIC (lo)
        _ => InterfaceKind::Unknown,
    }
}

/// Map NM device state to our LinkState.
fn nm_link_state(state: u32) -> LinkState {
    match state {
        device_state::ACTIVATED => LinkState::Up,
        device_state::DISCONNECTED => LinkState::Down,
        device_state::UNAVAILABLE => LinkState::Down,
        device_state::UNMANAGED => LinkState::Down,
        40..=99 => LinkState::Dormant, // Connecting states
        _ => LinkState::Unknown,
    }
}

/// Map NM Wi-Fi mode constant to our WifiMode.
fn nm_wifi_mode(mode: u32) -> WifiMode {
    match mode {
        2 => WifiMode::Station, // NM_802_11_MODE_INFRA
        3 => WifiMode::Ap,      // NM_802_11_MODE_AP
        1 => WifiMode::AdHoc,   // NM_802_11_MODE_ADHOC
        _ => WifiMode::Unknown,
    }
}

/// Derive WifiSecurity from NM AP flags.
fn derive_security(flags: u32, wpa_flags: u32, rsn_flags: u32) -> WifiSecurity {
    if rsn_flags & ap_sec::KEY_MGMT_SAE != 0 {
        return WifiSecurity::Wpa3Sae;
    }
    if rsn_flags & ap_sec::KEY_MGMT_802_1X != 0 {
        return WifiSecurity::Wpa2Enterprise;
    }
    if rsn_flags & ap_sec::KEY_MGMT_PSK != 0 {
        return WifiSecurity::Wpa2Psk;
    }
    if wpa_flags & ap_sec::KEY_MGMT_802_1X != 0 {
        return WifiSecurity::WpaEnterprise;
    }
    if wpa_flags & ap_sec::KEY_MGMT_PSK != 0 {
        return WifiSecurity::WpaPsk;
    }
    if flags & 0x1 != 0 {
        // NM_802_11_AP_FLAGS_PRIVACY — WEP or similar
        return WifiSecurity::Wep;
    }
    WifiSecurity::Open
}

/// Convert frequency (MHz) to channel number.
fn frequency_to_channel(freq: u32) -> u32 {
    match freq {
        2412..=2484 => {
            if freq == 2484 {
                14
            } else {
                (freq - 2407) / 5
            }
        }
        5180..=5825 => (freq - 5000) / 5,
        _ => 0,
    }
}

/// Convert frequency (MHz) to Wi-Fi band.
fn frequency_to_band(freq: u32) -> WifiBand {
    match freq {
        2400..=2500 => WifiBand::Band2_4Ghz,
        5150..=5900 => WifiBand::Band5Ghz,
        5925..=7125 => WifiBand::Band6Ghz,
        _ => WifiBand::Unknown,
    }
}

/// Approximate RSSI (dBm) from NM signal quality (0-100).
fn quality_to_rssi(quality: u8) -> i32 {
    -90 + (quality as i32 * 60 / 100)
}

// ─── D-Bus Property Extraction Helpers ───

/// Trait for extracting typed values from NM property maps.
///
/// Centralizes the repetitive `downcast_ref` pattern into a single generic lookup.
trait NmPropExtract: Sized {
    fn extract(value: &OwnedVariant) -> Option<Self>;
}

impl NmPropExtract for String {
    fn extract(value: &OwnedVariant) -> Option<Self> {
        value.downcast_ref::<&str>().ok().map(|s| s.to_string())
    }
}

impl NmPropExtract for u32 {
    fn extract(value: &OwnedVariant) -> Option<Self> {
        value.downcast_ref::<u32>().ok()
    }
}

impl NmPropExtract for u8 {
    fn extract(value: &OwnedVariant) -> Option<Self> {
        value.downcast_ref::<u8>().ok()
    }
}

impl NmPropExtract for i64 {
    fn extract(value: &OwnedVariant) -> Option<Self> {
        value.downcast_ref::<i64>().ok()
    }
}

/// Generic D-Bus property lookup from a `HashMap<String, OwnedVariant>`.
fn prop<T: NmPropExtract>(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<T> {
    props.get(key).and_then(T::extract)
}

fn prop_byte_array(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<Vec<u8>> {
    props.get(key).and_then(|v| {
        let arr = v.downcast_ref::<&zbus::Array>().ok()?;
        let bytes: Vec<u8> = arr
            .iter()
            .filter_map(|item| item.downcast_ref::<u8>().ok())
            .collect();
        if bytes.is_empty() {
            None
        } else {
            Some(bytes)
        }
    })
}

fn prop_object_path(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    props.get(key).and_then(|v| {
        v.downcast_ref::<&ObjectPath<'_>>()
            .ok()
            .map(|p| p.to_string())
    })
}

/// Look up a key in a zvariant Dict by iterating entries.
///
/// `Dict::get` has complex lifetime constraints; iteration is O(n) but NM dicts are tiny.
fn dict_lookup_str(dict: &zbus::Dict<'_, '_>, key: &str) -> Option<String> {
    dict.iter()
        .find(|(k, _)| k.downcast_ref::<&str>().ok() == Some(key))
        .and_then(|(_, v)| v.downcast_ref::<&str>().ok().map(|s| s.to_string()))
}

fn dict_lookup_u32(dict: &zbus::Dict<'_, '_>, key: &str) -> Option<u32> {
    dict.iter()
        .find(|(k, _)| k.downcast_ref::<&str>().ok() == Some(key))
        .and_then(|(_, v)| v.downcast_ref::<u32>().ok())
}

/// Parse NM IP4Config AddressData property.
///
/// NM >= 1.0 exposes `AddressData` as `aa{sv}` with "address" (string) and "prefix" (uint32).
fn parse_nm_ip4_addresses(props: &HashMap<String, OwnedVariant>) -> Vec<Ipv4AddressInfo> {
    let mut result = Vec::new();

    if let Some(addr_data) = props.get(prop::ADDRESS_DATA) {
        if let Ok(arr) = addr_data.downcast_ref::<&zbus::Array>() {
            for item in arr.iter() {
                if let Ok(dict) = item.downcast_ref::<&zbus::Dict>() {
                    let address = dict_lookup_str(dict, prop::ADDR_KEY_ADDRESS)
                        .and_then(|s| s.parse::<IpAddr>().ok());
                    let prefix = dict_lookup_u32(dict, prop::ADDR_KEY_PREFIX).unwrap_or(24) as u8;

                    if let Some(addr) = address {
                        result.push(Ipv4AddressInfo {
                            address: addr,
                            prefix_length: prefix,
                        });
                    }
                }
            }
        }
    }

    result
}

/// Parse the address dictionaries shared by the IPv4 and IPv6 NameserverData properties.
fn parse_nm_nameservers(props: &HashMap<String, OwnedVariant>) -> Vec<IpAddr> {
    let mut result = Vec::new();

    if let Some(ns_data) = props.get(prop::NAMESERVER_DATA) {
        if let Ok(arr) = ns_data.downcast_ref::<&zbus::Array>() {
            for item in arr.iter() {
                if let Ok(dict) = item.downcast_ref::<&zbus::Dict>() {
                    if let Some(addr) = dict_lookup_str(dict, prop::ADDR_KEY_ADDRESS)
                        .and_then(|s| s.parse::<IpAddr>().ok())
                    {
                        result.push(addr);
                    }
                }
            }
        }
    }

    result
}

/// Parse DNS search domains from the active NM IP4Config object.
///
/// NM exposes `Searches` as `Array<String>` on the `Ip4Config` D-Bus interface.
fn parse_nm_search_domains(props: &HashMap<String, OwnedVariant>) -> Vec<String> {
    let Some(val) = props.get(prop::SEARCHES) else {
        return Vec::new();
    };
    let Ok(arr) = val.downcast_ref::<&zbus::Array>() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| item.downcast_ref::<&str>().ok().map(|s| s.to_string()))
        .collect()
}

/// Parse NM IP6Config AddressData property.
fn parse_nm_ip6_addresses(props: &HashMap<String, OwnedVariant>) -> Vec<Ipv6AddressInfo> {
    let mut result = Vec::new();

    if let Some(addr_data) = props.get(prop::ADDRESS_DATA) {
        if let Ok(arr) = addr_data.downcast_ref::<&zbus::Array>() {
            for item in arr.iter() {
                if let Ok(dict) = item.downcast_ref::<&zbus::Dict>() {
                    let address = dict_lookup_str(dict, prop::ADDR_KEY_ADDRESS)
                        .and_then(|s| s.parse::<IpAddr>().ok());
                    let prefix = dict_lookup_u32(dict, prop::ADDR_KEY_PREFIX).unwrap_or(64) as u8;

                    if let Some(addr) = address {
                        result.push(Ipv6AddressInfo {
                            address: addr,
                            prefix_length: prefix,
                        });
                    }
                }
            }
        }
    }

    result
}

/// Read a single sysfs statistic for an interface (async, non-blocking).
async fn read_sysfs_stat(iface: &str, stat: &str) -> Option<u64> {
    tokio::fs::read_to_string(sysfs::stat_path(iface, stat))
        .await
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// Read Rx/Tx byte counters from `/sys/class/net/<iface>/statistics/`.
async fn read_sysfs_traffic(iface: &str) -> (Option<u64>, Option<u64>) {
    let (rx, tx) = tokio::join!(
        read_sysfs_stat(iface, sysfs::RX_BYTES),
        read_sysfs_stat(iface, sysfs::TX_BYTES),
    );
    (rx, tx)
}

/// Read packet counters from `/sys/class/net/<iface>/statistics/`.
async fn read_sysfs_counters(iface: &str) -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    let (rx_packets, tx_packets, rx_errors, tx_errors) = tokio::join!(
        read_sysfs_stat(iface, sysfs::RX_PACKETS),
        read_sysfs_stat(iface, sysfs::TX_PACKETS),
        read_sysfs_stat(iface, sysfs::RX_ERRORS),
        read_sysfs_stat(iface, sysfs::TX_ERRORS),
    );
    (rx_packets, tx_packets, rx_errors, tx_errors)
}

#[cfg(test)]
mod native_input_tests {
    use super::*;
    use std::error::Error;

    const STATE: &[u8] = br#"{"connection_path":"/connection/17","device_path":"/device/2","connection_uuid":"uuid-17","ipv4_fingerprint":{"method":"manual","address":"192.0.2.17","prefix":24,"gateway":"192.0.2.1"}}"#;

    #[tokio::test]
    async fn cold_stash_exact_fields_share_real_data_receipt_through_last_reader(
    ) -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("state.json");
        std::fs::write(&path, STATE)?;
        let original = ByteBudget::try_new(64 * 1024)?;
        let before = original.used_bytes();
        let stored = StashedStaConnection::load(&original, &path)
            .await?
            .ok_or("state absent")?;
        assert_eq!(
            serde_json::to_value(&**stored)?,
            serde_json::from_slice::<serde_json::Value>(STATE)?
        );
        assert_eq!(
            stored
                .ipv4_fingerprint
                .as_ref()
                .map(|value| value.method.as_str()),
            Some("manual")
        );
        let reader = stored.clone();
        let held = original.used_bytes();
        drop(stored);
        assert_eq!(original.used_bytes(), held);
        assert_eq!(reader.connection_uuid.as_deref(), Some("uuid-17"));
        drop(reader);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[tokio::test]
    async fn cold_stash_quota_is_not_missing_and_same_domain_recovers() -> Result<(), Box<dyn Error>>
    {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("state.json");
        std::fs::write(&path, STATE)?;
        let original = ByteBudget::try_new(64 * 1024)?;
        let before = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - before)
            .ok_or("state pressure fixture")?;
        let used = original.used_bytes();
        assert!(matches!(
            StashedStaConnection::load(&original, &path).await,
            Err(NGError::NetworkAdmission(
                ng_gateway_domain::error::network::NetworkAdmissionError::Capacity(_)
            ))
        ));
        assert_eq!(original.used_bytes(), used);
        drop(pressure);
        let received = StashedStaConnection::load(&original, &path)
            .await?
            .ok_or("state did not recover")?;
        drop(received);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[tokio::test]
    async fn cold_stash_missing_invalid_and_regular_symlink_keep_original_outcomes(
    ) -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("state.json");
        let original = ByteBudget::try_new(64 * 1024)?;
        let before = original.used_bytes();
        assert!(StashedStaConnection::load(&original, &path)
            .await?
            .is_none());
        std::fs::write(&path, b"not-json")?;
        assert!(StashedStaConnection::load(&original, &path)
            .await?
            .is_none());
        std::fs::write(&path, STATE)?;
        let link = temp.path().join("linked.json");
        std::os::unix::fs::symlink(&path, &link)?;
        let received = StashedStaConnection::load(&original, &link)
            .await?
            .ok_or("regular symlink state absent")?;
        assert_eq!(received.device_path, "/device/2");
        drop(received);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }
}
