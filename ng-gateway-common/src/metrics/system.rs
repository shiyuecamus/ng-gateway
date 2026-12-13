//! System-level metrics updated at scrape time.

use chrono::Utc;
#[cfg(target_os = "macos")]
use libc::{self, statfs};
use ng_gateway_domain::{
    core::metrics::SystemInfoSnapshot,
    domain::resource_quota::{ProcessRssObservation, QuotaAmount},
    error::{NGError, NGResult},
};
use parking_lot::Mutex as ParkingLotMutex;
use prometheus::{Gauge, IntCounter, Registry};
#[cfg(target_os = "macos")]
use std::{ffi::CString, mem, sync::Mutex};
#[cfg(not(target_os = "macos"))]
use std::{path::Path, sync::Mutex};
#[cfg(not(target_os = "macos"))]
use sysinfo::Disks;
use sysinfo::{get_current_pid, Networks, ProcessesToUpdate, System};
use tracing::warn;

/// Internal system state guarded by a mutex.
#[derive(Debug)]
struct SystemState {
    sys: System,
    last_net_sent: u64,
    last_net_recv: u64,
}

/// System-level metrics owned by `NGMetricsHub`.
///
/// # Notes
/// - Holds a cached `sysinfo::System` to avoid reallocating on every scrape.
/// - Registers metrics into the provided Prometheus registry at construction time.
#[derive(Debug)]
pub(crate) struct SystemMetrics {
    /// Cached `sysinfo::System`.
    state: Mutex<SystemState>,
    cpu_usage_ratio: Gauge,
    memory_usage_ratio: Gauge,
    disk_usage_ratio: Gauge,
    process_cpu_usage_ratio: Gauge,
    process_memory_rss_bytes: Gauge,
    process_rss: ParkingLotMutex<Option<ProcessRssObservation>>,
    network_bytes_sent_total: IntCounter,
    network_bytes_received_total: IntCounter,
}

impl SystemMetrics {
    /// Create and register system metrics into the given registry.
    pub(crate) fn new(registry: &Registry) -> NGResult<Self> {
        Ok(Self {
            state: Mutex::new(SystemState {
                sys: System::new_all(),
                last_net_sent: 0,
                last_net_recv: 0,
            }),
            cpu_usage_ratio: register_gauge(
                registry,
                "system_cpu_usage_ratio",
                "System-wide CPU usage ratio in [0,1].",
            )?,
            memory_usage_ratio: register_gauge(
                registry,
                "system_memory_usage_ratio",
                "System-wide memory usage ratio in [0,1].",
            )?,
            disk_usage_ratio: register_gauge(
                registry,
                "system_disk_usage_ratio",
                "Root filesystem disk usage ratio in [0,1].",
            )?,
            process_cpu_usage_ratio: register_gauge(
                registry,
                "process_cpu_usage_ratio",
                "Gateway process CPU usage ratio in [0,1] (best-effort).",
            )?,
            process_memory_rss_bytes: register_gauge(
                registry,
                "process_memory_rss_bytes",
                "Gateway process memory RSS in bytes (best-effort).",
            )?,
            process_rss: ParkingLotMutex::new(None),
            network_bytes_sent_total: register_int_counter(
                registry,
                "network_bytes_sent_total",
                "Total bytes sent across all network interfaces since process start (best-effort).",
            )?,
            network_bytes_received_total: register_int_counter(
                registry,
                "network_bytes_received_total",
                "Total bytes received across all network interfaces since process start (best-effort).",
            )?,
        })
    }

    /// Update system metrics at scrape time.
    pub(crate) fn refresh(&self) {
        let mut state = match self.state.lock() {
            Ok(guard) => guard,
            Err(e) => {
                warn!(error=%e, "System metrics lock poisoned; skipping this scrape update");
                return;
            }
        };

        state.sys.refresh_all();

        // `global_cpu_usage()` returns percentage in [0,100].
        self.cpu_usage_ratio
            .set((state.sys.global_cpu_usage() as f64) / 100.0);

        let total = state.sys.total_memory() as f64;
        if total > 0.0 {
            self.memory_usage_ratio
                .set((state.sys.used_memory() as f64) / total);
        }

        if let Some(ratio) = root_disk_ratio() {
            self.disk_usage_ratio.set(ratio);
        }

        self.refresh_process_metrics(&mut state);

        // Network bytes counters (best-effort).
        Self::update_network_counters(
            &mut state,
            &self.network_bytes_sent_total,
            &self.network_bytes_received_total,
        );
    }

    /// Snapshot system information for REST/WS consumers.
    ///
    /// # Notes
    /// - This refreshes the underlying `sysinfo::System` so values are real-time.
    /// - This is called on control-plane paths (status endpoints), not hot paths.
    pub(crate) fn snapshot_system_info(&self) -> SystemInfoSnapshot {
        let mut state = match self.state.lock() {
            Ok(guard) => guard,
            Err(e) => {
                warn!(error=%e, "System metrics lock poisoned; returning zeroed system snapshot");
                return SystemInfoSnapshot {
                    os_type: "Unknown".to_string(),
                    os_arch: "Unknown".to_string(),
                    hostname: None,
                    cpu_cores: 0,
                    total_memory: 0,
                    used_memory: 0,
                    memory_usage_percent: 0.0,
                    cpu_usage_percent: 0.0,
                    total_disk: 0,
                    used_disk: 0,
                    disk_usage_percent: 0.0,
                };
            }
        };

        state.sys.refresh_all();
        // IMPORTANT: WS status snapshots rely on network byte counters too.
        // Previously these counters were only refreshed on Prometheus scrape, so UI would see 0.
        Self::update_network_counters(
            &mut state,
            &self.network_bytes_sent_total,
            &self.network_bytes_received_total,
        );

        // OS information
        let os_type = System::name().unwrap_or("Unknown".to_string());
        let os_arch = System::cpu_arch();
        let hostname = System::host_name();

        // CPU information
        let cpu_cores = state.sys.cpus().len();
        let cpu_usage_percent = state.sys.global_cpu_usage() as f64;

        // Memory information
        // sysinfo memory is reported in bytes.
        let total_memory = state.sys.total_memory();
        let used_memory = state.sys.used_memory();
        let memory_usage_percent = if total_memory > 0 {
            (used_memory as f64 / total_memory as f64) * 100.0
        } else {
            0.0
        };

        // Disk information (aggregate)
        let (total_disk, used_disk) = disk_total_used_bytes();
        let disk_usage_percent = if total_disk > 0 {
            (used_disk as f64 / total_disk as f64) * 100.0
        } else {
            0.0
        };

        SystemInfoSnapshot {
            os_type,
            os_arch,
            hostname,
            cpu_cores,
            total_memory,
            used_memory,
            memory_usage_percent,
            cpu_usage_percent,
            total_disk,
            used_disk,
            disk_usage_percent,
        }
    }

    /// Snapshot gateway process RSS memory in bytes (best-effort).
    ///
    /// # Notes
    /// - `sysinfo` reports process memory in bytes.
    /// - This refreshes the process entry before reading it.
    pub(crate) fn snapshot_process_rss_bytes(&self) -> u64 {
        let mut state = match self.state.lock() {
            Ok(guard) => guard,
            Err(e) => {
                warn!(error=%e, "System metrics lock poisoned; returning 0 process rss");
                return 0;
            }
        };

        self.refresh_process_metrics(&mut state)
            .map_or(0, |sample| sample.bytes.0)
    }

    /// Read the last sampled RSS without acquiring the system probe lock.
    pub(crate) fn process_rss_observation(&self) -> Option<ProcessRssObservation> {
        *self.process_rss.lock()
    }

    fn refresh_process_metrics(&self, state: &mut SystemState) -> Option<ProcessRssObservation> {
        let reading = (|| {
            let pid = get_current_pid().ok()?;
            if state
                .sys
                .refresh_processes(ProcessesToUpdate::Some(&[pid]), true)
                == 0
            {
                return None;
            }
            let process = state.sys.process(pid)?;
            self.process_cpu_usage_ratio
                .set(f64::from(process.cpu_usage()) / 100.0);
            let bytes = process.memory();
            self.process_memory_rss_bytes.set(bytes as f64);
            (bytes > 0).then(|| ProcessRssObservation {
                bytes: QuotaAmount(bytes),
                sampled_at: Utc::now(),
            })
        })();
        *self.process_rss.lock() = reading;
        reading
    }

    /// Snapshot network bytes counters (best-effort).
    pub(crate) fn snapshot_network_bytes(&self) -> (u64, u64) {
        (
            self.network_bytes_sent_total.get(),
            self.network_bytes_received_total.get(),
        )
    }

    /// Update process-lifetime network byte counters from sysinfo totals.
    ///
    /// # Notes
    /// - Uses deltas between successive observations to maintain "since process start" counters.
    /// - Safe to call from both scrape-time refresh and control-plane snapshots.
    fn update_network_counters(
        state: &mut SystemState,
        sent_counter: &IntCounter,
        recv_counter: &IntCounter,
    ) {
        let networks = Networks::new_with_refreshed_list();
        let (sent, recv) = networks.iter().fold((0u64, 0u64), |acc, (_name, data)| {
            (
                acc.0 + data.total_transmitted(),
                acc.1 + data.total_received(),
            )
        });

        let delta_sent = sent.saturating_sub(state.last_net_sent);
        let delta_recv = recv.saturating_sub(state.last_net_recv);
        state.last_net_sent = sent;
        state.last_net_recv = recv;

        if delta_sent > 0 {
            sent_counter.inc_by(delta_sent);
        }
        if delta_recv > 0 {
            recv_counter.inc_by(delta_recv);
        }
    }
}

fn register_gauge(registry: &Registry, name: &'static str, help: &'static str) -> NGResult<Gauge> {
    let gauge = Gauge::new(name, help).map_err(|e| {
        NGError::from(format!(
            "Failed to create Prometheus gauge (name={name}): {e}"
        ))
    })?;

    registry.register(Box::new(gauge.clone())).map_err(|e| {
        NGError::from(format!(
            "Failed to register Prometheus gauge (name={name}): {e}"
        ))
    })?;

    Ok(gauge)
}

fn register_int_counter(
    registry: &Registry,
    name: &'static str,
    help: &'static str,
) -> NGResult<IntCounter> {
    let c = IntCounter::new(name, help).map_err(|e| {
        NGError::from(format!(
            "Failed to create Prometheus int counter (name={name}): {e}"
        ))
    })?;
    registry.register(Box::new(c.clone())).map_err(|e| {
        NGError::from(format!(
            "Failed to register Prometheus int counter (name={name}): {e}"
        ))
    })?;
    Ok(c)
}

/// Compute root filesystem disk usage ratio in \([0,1]\) (best-effort).
///
/// # Why this exists
/// On macOS, enumerating all mounted volumes can trigger noisy system logs like:
/// `CacheDeleteCopyAvailableSpaceForVolume ... Not Valid`.
/// These logs are emitted by macOS frameworks and are not actionable for the gateway itself.
/// To avoid the noise, we compute disk usage directly from `/` without scanning all volumes.
fn root_disk_ratio() -> Option<f64> {
    #[cfg(target_os = "macos")]
    {
        let (total, used) = disk_usage_bytes()?;
        if total == 0 {
            return None;
        }
        Some((used as f64) / (total as f64))
    }

    #[cfg(not(target_os = "macos"))]
    {
        let disks = Disks::new_with_refreshed_list();
        let root_disk = disks
            .list()
            .iter()
            .find(|d| d.mount_point() == Path::new("/"))?;
        let total = root_disk.total_space() as f64;
        if total <= 0.0 {
            return None;
        }
        let used = (root_disk.total_space() - root_disk.available_space()) as f64;
        Some(used / total)
    }
}

/// Compute total/used disk bytes (best-effort).
///
/// # Platform notes
/// - **macOS**: use `statfs("/")` to avoid volume enumeration side effects.
/// - **Others**: fall back to `sysinfo::Disks` aggregation.
fn disk_total_used_bytes() -> (u64, u64) {
    #[cfg(target_os = "macos")]
    {
        disk_usage_bytes().unwrap_or_default()
    }

    #[cfg(not(target_os = "macos"))]
    {
        let disks = Disks::new_with_refreshed_list();
        disks.list().iter().fold((0u64, 0u64), |acc, disk| {
            let total = disk.total_space();
            let available = disk.available_space();
            let used = total.saturating_sub(available);
            (acc.0.saturating_add(total), acc.1.saturating_add(used))
        })
    }
}

/// macOS: compute total/used disk bytes for `/` via `statfs`.
///
/// This avoids scanning all mount points/volumes, which can emit noisy system logs on macOS.
#[cfg(target_os = "macos")]
fn disk_usage_bytes() -> Option<(u64, u64)> {
    let c_path = CString::new("/").ok()?;
    // SAFETY: The platform statfs record contains only zero-initializable scalar fields and arrays.
    let mut s: statfs = unsafe { mem::zeroed() };
    // SAFETY: The NUL-terminated path and writable statfs storage outlive this synchronous call.
    let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut s as *mut statfs) };
    if rc != 0 {
        return None;
    }

    // NOTE: `statfs` fields are signed on some platforms; clamp at 0 defensively.
    let bsize = (s.f_bsize as i64).max(0) as u64;
    let blocks = (s.f_blocks as i64).max(0) as u64;
    let bavail = (s.f_bavail as i64).max(0) as u64;

    let total = blocks.saturating_mul(bsize);
    let available = bavail.saturating_mul(bsize);
    let used = total.saturating_sub(available);
    Some((total, used))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn root_disk_reports_bytes() -> NGResult<()> {
        let (total, used) = disk_usage_bytes().ok_or_else(|| {
            NGError::InvalidStateError("The actual Darwin root statfs call failed".into())
        })?;
        assert!(total > 0);
        assert!(used <= total);
        Ok(())
    }

    #[test]
    fn resident_memory_becomes_available_only_after_the_original_process_probe() -> NGResult<()> {
        let registry = Registry::new();
        let metrics = SystemMetrics::new(&registry)?;
        assert!(metrics.process_rss_observation().is_none());

        let legacy_read = metrics.snapshot_process_rss_bytes();
        let observed = metrics.process_rss_observation().ok_or_else(|| {
            NGError::InvalidStateError("The local process RSS probe did not return data".into())
        })?;
        assert!(observed.bytes.0 > 0);
        assert_eq!(observed.bytes.0, legacy_read);
        assert_eq!(metrics.process_memory_rss_bytes.get(), legacy_read as f64);
        assert_eq!(
            metrics
                .process_rss_observation()
                .map(|sample| sample.sampled_at),
            Some(observed.sampled_at)
        );
        Ok(())
    }
}
