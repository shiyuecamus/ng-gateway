//! One nonblocking Linux/macOS Ethernet capture per host-leased interface.
//!
//! The connector retains `Opener` before awaiting activation and joins it in
//! shutdown. An open waiter may leave, but its native activation and lease remain
//! owned. The session receives `Owner` and reads borrowed packets directly; there
//! is no capture task, unbounded frame queue or per-packet transport allocation.

use super::clock::{Clock, Reading};
use crate::goose::receiver::Reception;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::transport::{
        ethernet::{EthernetCaptureLease, EthernetCaptureRegistry},
        SouthwardTransportMeter,
    },
};
use ng_proto_iec61850::goose::wire::EthernetHeader;
#[cfg(target_os = "linux")]
use nix::sys::socket::{getsockname, SockaddrStorage};
use nix::{
    ifaddrs::getifaddrs,
    net::if_::{if_nametoindex, InterfaceFlags},
};
use pcap::{Active, Capture, Direction, Error as PcapError, Linktype};
use serde::{Deserialize, Serialize};
use std::{fmt::Display, os::fd::AsRawFd, sync::Arc, time::Instant as TimeInstant};
#[cfg(target_os = "macos")]
use std::{fs, os::unix::fs::FileTypeExt};
use tokio::{
    io::{unix::AsyncFd, Interest},
    sync::Mutex,
    task::{self as tokio_task, JoinError, JoinHandle},
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;

// Fixed offsets handle one tag without the stateful BPF `vlan` keyword.
const FILTER: &str = "ether[12:2] = 0x88b8 or (ether[12:2] = 0x8100 and ether[16:2] = 0x88b8)";

/// Native buffer and per-turn work policy, admitted before allocating a capture.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Policy {
    /// Explicit Ethernet interface name; `any` and loopback are unsupported.
    pub interface: String,
    /// Maximum captured bytes; oversized packets remain truncation observations.
    pub max_frame_bytes: usize,
    /// Requested libpcap receive buffer. Global reservations include native overhead.
    pub kernel_buffer_bytes: usize,
    /// Maximum number of packets examined before yielding to the session scheduler.
    pub max_batch_frames: usize,
    /// Maximum captured bytes examined before yielding, including truncated packets.
    pub max_batch_bytes: usize,
    /// Explicit bound for the qualified software timestamp clock and bracket error.
    pub max_timestamp_error_us: u32,
}

impl Policy {
    /// Validate explicit identity and both count and byte bounds before activation.
    pub fn validate(&self) -> DriverResult<()> {
        if self.interface.is_empty()
            || self.interface.len() >= 16
            || self.interface == "any"
            || !self
                .interface
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
            || !(60..=65_553).contains(&self.max_frame_bytes)
            || self.kernel_buffer_bytes < self.max_frame_bytes
            || self.kernel_buffer_bytes > 64 * 1024 * 1024
            || !(1..=4096).contains(&self.max_batch_frames)
            || self.max_batch_bytes < self.max_frame_bytes
            || self.max_batch_bytes > 16 * 1024 * 1024
            || !(1..=1_000_000).contains(&self.max_timestamp_error_us)
        {
            return Err(DriverError::ConfigurationError(
                "GOOSE capture requires a named Ethernet interface and bounded frame/batch/native buffers"
                    .into(),
            ));
        }
        Ok(())
    }

    /// Reserve conservative Linux TPACKET ring, pointer table, oneshot and metadata bytes.
    ///
    /// libpcap 1.10's V2 immediate-mode ring rounds frames and page blocks; the
    /// ring is bounded by twice (requested bytes + one frame + header margin).
    /// The fixed BPF and capture metadata have a separate 64 KiB allowance.
    /// This reservation does not describe the entire process or NIC driver RSS.
    pub fn reserved_native_bytes(&self) -> DriverResult<usize> {
        self.validate()?;
        #[cfg(target_os = "macos")]
        {
            // Two kernel BPF buffers plus libpcap's user buffer, with one additional
            // rounded-buffer allowance. This is admission capacity, not measured RSS.
            self.kernel_buffer_bytes
                .checked_add(self.max_frame_bytes)
                .and_then(|bytes| bytes.checked_add(4096))
                .and_then(|bytes| bytes.checked_mul(4))
                .and_then(|bytes| bytes.checked_add(64 * 1024))
                .ok_or_else(|| DriverError::ResourceExhausted {
                    resource: "GOOSE BPF native capture reservation overflow".into(),
                })
        }
        #[cfg(target_os = "linux")]
        self.kernel_buffer_bytes
            .checked_add(self.max_frame_bytes)
            .and_then(|bytes| bytes.checked_add(1024))
            .and_then(|bytes| bytes.checked_mul(2))
            .and_then(|bytes| bytes.checked_add(self.kernel_buffer_bytes / 8 + 16))
            .and_then(|bytes| bytes.checked_add(self.max_frame_bytes))
            .and_then(|bytes| bytes.checked_add(64 * 1024))
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "GOOSE native capture reservation overflow".into(),
            })
    }
}

/// Connector-scoped completion owner for at most one non-cancellable activation.
#[derive(Default)]
pub struct Opener {
    state: Mutex<OpeningState>,
}

#[derive(Default)]
struct OpeningState {
    task: Option<JoinHandle<DriverResult<NativeCapture>>>,
    closed: bool,
    shutdown_failure: Option<String>,
}

impl OpeningState {
    fn completed(
        &mut self,
        result: Result<DriverResult<NativeCapture>, JoinError>,
    ) -> DriverResult<NativeCapture> {
        self.task.take();
        match result {
            Ok(result) => result,
            Err(error) => {
                self.closed = true;
                let reason = format!("GOOSE activation worker did not complete normally: {error}");
                self.shutdown_failure = Some(reason.clone());
                Err(DriverError::ShutdownIncomplete { reason })
            }
        }
    }
}

impl Opener {
    /// Activate on a bounded blocking worker, retaining it if this waiter leaves.
    ///
    /// A preceding incomplete activation is joined and closed before a new one
    /// starts. Global count/byte and exclusive-interface leases bound all workers.
    pub async fn open(
        &self,
        policy: Policy,
        registry: &Arc<EthernetCaptureRegistry>,
        meter: Arc<dyn SouthwardTransportMeter>,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> DriverResult<Owner> {
        policy.validate()?;
        let timeout = deadline.saturating_duration_since(Instant::now());
        let mut state = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = time::sleep_until(deadline) => return Err(DriverError::Timeout(timeout)),
            state = self.state.lock() => state,
        };
        if state.closed {
            return Err(DriverError::ServiceUnavailable);
        }
        if let Some(task) = state.task.as_mut() {
            let preceding = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
                _ = time::sleep_until(deadline) => return Err(DriverError::Timeout(timeout)),
                result = task => result,
            };
            match state.completed(preceding) {
                Ok(native) => drop(native),
                Err(error @ DriverError::ShutdownIncomplete { .. }) => return Err(error),
                Err(error) => {
                    tracing::debug!(%error, "Prior GOOSE activation completed after its waiter left")
                }
            }
        }
        // No suspension between acquiring the physical lease and retaining its worker.
        let interface_index = if_nametoindex(policy.interface.as_str()).map_err(capture_error)?;
        let lease = registry.acquire(interface_index, policy.reserved_native_bytes()?)?;
        let task = state.task.insert(tokio_task::spawn_blocking(move || {
            NativeCapture::open(policy, interface_index, lease)
        }));
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = time::sleep_until(deadline) => return Err(DriverError::Timeout(timeout)),
            result = task => result,
        };
        let NativeCapture {
            capture,
            lease,
            policy,
            interface_index,
            clock,
        } = state.completed(result)?;
        // Only qualified AF_PACKET (Linux) and modern Darwin BPF captures reach
        // this point. Both backends use their native capture fd as the selectable
        // fd; this is not a generic pcap_fileno portability claim.
        // SAFETY: NativeCapture validated this uniquely owned, nonblocking
        // AF_PACKET/BPF descriptor. Owner keeps the Capture private, only calls
        // next_packet through mutable access, and never replaces/extracts it.
        // Its fd therefore stays open and unchanged until AsyncFd retires it;
        // both Owner's field order and close() retire it before the native lease.
        let fd = match unsafe { AsyncFd::register_with_interest(capture, Interest::READABLE) } {
            Ok(fd) => fd,
            Err(error) => {
                let (capture, cause) = error.into_parts();
                // Physical retirement precedes release of the outer native lease.
                drop(capture);
                return Err(capture_error(cause));
            }
        };
        Ok(Owner {
            fd,
            lease,
            policy,
            interface_index,
            meter,
            clock,
        })
    }

    /// Fence new activation and join/close any retained worker without losing it on cancellation.
    pub async fn shutdown(&self) -> DriverResult<()> {
        let mut state = self.state.lock().await;
        state.closed = true;
        if let Some(task) = state.task.as_mut() {
            let result = task.await;
            match state.completed(result) {
                Ok(native) => drop(native),
                Err(DriverError::ShutdownIncomplete { .. }) => {}
                Err(error) => tracing::debug!(%error, "GOOSE activation ended during shutdown"),
            }
        }
        match &state.shutdown_failure {
            Some(reason) => Err(DriverError::ShutdownIncomplete {
                reason: reason.clone(),
            }),
            None => Ok(()),
        }
    }
}

// Declaration order closes the actual libpcap handle before releasing the lease.
struct NativeCapture {
    capture: Capture<Active>,
    lease: EthernetCaptureLease,
    policy: Policy,
    interface_index: u32,
    clock: Clock,
}

impl NativeCapture {
    fn open(
        policy: Policy,
        interface_index: u32,
        lease: EthernetCaptureLease,
    ) -> DriverResult<Self> {
        // A down loopback can fail activation before libpcap reports its link
        // type. Check kernel flags in the leased worker, independent of its name.
        let loopback = getifaddrs().map_err(capture_error)?.any(|address| {
            address.interface_name == policy.interface
                && address.flags.contains(InterfaceFlags::IFF_LOOPBACK)
        });
        let clock = Clock::new(Reading::now(), policy.max_timestamp_error_us)?;
        if if_nametoindex(policy.interface.as_str()).map_err(capture_error)? != interface_index {
            return Err(DriverError::SessionError(
                "Ethernet interface changed before capture activation".into(),
            ));
        }
        if loopback {
            return Err(DriverError::ConfigurationError(
                "GOOSE capture does not support loopback interfaces".into(),
            ));
        }
        let mut capture = Capture::from_device(policy.interface.as_str())
            .map_err(capture_error)?
            .snaplen(i32::try_from(policy.max_frame_bytes).map_err(capture_error)?)
            .buffer_size(i32::try_from(policy.kernel_buffer_bytes).map_err(capture_error)?)
            .promisc(true)
            .immediate_mode(true)
            .timeout(1)
            .open()
            .map_err(capture_error)?;
        if capture.get_datalink() != Linktype::ETHERNET {
            return Err(DriverError::ConfigurationError(
                "GOOSE capture requires DLT_EN10MB Ethernet".into(),
            ));
        }
        capture.direction(Direction::In).map_err(capture_error)?;
        capture.filter(FILTER, true).map_err(capture_error)?;
        let capture = capture.setnonblock().map_err(capture_error)?;
        #[cfg(target_os = "linux")]
        {
            // Linux returns only the sockaddr_ll bytes through its six-octet MAC
            // (18 bytes), not the padded 20-byte Rust type. SockaddrStorage safely
            // retains that kernel address before the validated AF_PACKET downcast.
            let address: SockaddrStorage =
                getsockname(capture.as_raw_fd()).map_err(capture_error)?;
            let binding = address.as_link_addr().ok_or_else(|| {
                DriverError::ConfigurationError("GOOSE capture socket is not AF_PACKET".into())
            })?;
            if binding.hatype() != 1
                || binding.ifindex() != interface_index as usize
                || if_nametoindex(policy.interface.as_str()).map_err(capture_error)?
                    != interface_index
            {
                return Err(DriverError::ConfigurationError(
                    "GOOSE capture did not bind the leased Ethernet interface".into(),
                ));
            }
        }
        #[cfg(target_os = "macos")]
        {
            // libpcap's BPF backend selects the requested interface with BIOCSETIF.
            // Guard the name/index before and after that activation, and require the
            // resulting Ethernet capture to be an actual character-device BPF fd.
            let metadata =
                fs::metadata(format!("/dev/fd/{}", capture.as_raw_fd())).map_err(capture_error)?;
            if !metadata.file_type().is_char_device()
                || if_nametoindex(policy.interface.as_str()).map_err(capture_error)?
                    != interface_index
            {
                return Err(DriverError::ConfigurationError(
                    "GOOSE BPF capture identity changed or its handle is not a character device"
                        .into(),
                ));
            }
        }
        Ok(Self {
            capture,
            lease,
            policy,
            interface_index,
            clock,
        })
    }
}

/// Session-owned capture; its field order closes the native handle before the lease.
pub struct Owner {
    fd: AsyncFd<Capture<Active>>,
    lease: EthernetCaptureLease,
    policy: Policy,
    interface_index: u32,
    meter: Arc<dyn SouthwardTransportMeter>,
    clock: Clock,
}

/// Borrowed, complete captured frame; source time is still encoded in its data-set members.
pub struct Frame<'a> {
    /// Original Ethernet bytes, valid only until the capture advances. The protocol
    /// decoder separately requires FCS-free input; no trailing bytes are stripped here.
    pub bytes: &'a [u8],
    /// Native frame length before snaplen truncation.
    pub wire_len: u32,
    /// Original native reception qualified into the capture owner's clock domain.
    pub reception: Reception,
    /// Unmodified libpcap wall-clock seconds; never an IEC source timestamp.
    pub kernel_seconds: i64,
    /// Unmodified libpcap microseconds under its default microsecond precision.
    pub kernel_microseconds: i64,
}

/// Why a bounded read turn returned to the session scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The currently readable native batch was drained.
    Drained,
    /// Count or byte work quota was reached; readiness remains asserted.
    Budget,
    /// The monotonic deadline won, including during an uninterrupted flood.
    Deadline,
    /// Cancellation won, including with no input frames.
    Cancelled,
}

/// Captured work counters, including rejected truncations, for a single read turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Batch {
    /// Return reason; callers must handle TAL before starting another read turn.
    pub stop: Stop,
    /// Packets examined, whether complete or truncated.
    pub frames: usize,
    /// Actual captured bytes read and metered, never inferred full wire bytes.
    pub bytes: usize,
    /// Truncated/inconsistent native packet headers, never delivered as valid frames.
    pub truncated_frames: usize,
    /// Complete native frames rejected by the restored Ethernet header profile.
    /// BPF can accept a stripped inner tag before libpcap restores its outer tag.
    pub filtered_frames: usize,
}

impl Owner {
    /// Original capture clock origin, required by its source group's immutable time fence.
    pub fn clock_origin(&self) -> TimeInstant {
        self.clock.origin()
    }

    /// Read a bounded turn, jointly scheduling input, cancellation and a TAL deadline.
    ///
    /// The callback must be bounded synchronous computation. Retained model/sample
    /// state needs its own budget; it cannot retain this borrowed capture buffer.
    pub async fn read_batch(
        &mut self,
        cancel: &CancellationToken,
        deadline: Instant,
        mut accept: impl FnMut(Frame<'_>) -> DriverResult<()>,
    ) -> DriverResult<Batch> {
        // A perpetually ready socket must not monopolize a current-thread runtime.
        tokio_task::yield_now().await;
        let mut batch = Batch {
            stop: Stop::Drained,
            frames: 0,
            bytes: 0,
            truncated_frames: 0,
            filtered_frames: 0,
        };
        loop {
            let mut ready = tokio::select! {
                biased;
                _ = cancel.cancelled() => { batch.stop = Stop::Cancelled; return Ok(batch); },
                _ = time::sleep_until(deadline) => { batch.stop = Stop::Deadline; return Ok(batch); },
                ready = self.fd.readable_mut() => ready.map_err(capture_error)?,
            };
            loop {
                if cancel.is_cancelled() {
                    batch.stop = Stop::Cancelled;
                    ready.retain_ready();
                    return Ok(batch);
                }
                let observed_at = Instant::now();
                if observed_at >= deadline {
                    batch.stop = Stop::Deadline;
                    ready.retain_ready();
                    return Ok(batch);
                }
                if batch.frames == self.policy.max_batch_frames
                    || self.policy.max_batch_bytes.saturating_sub(batch.bytes)
                        < self.policy.max_frame_bytes
                {
                    batch.stop = Stop::Budget;
                    ready.retain_ready();
                    return Ok(batch);
                }
                match ready.get_inner_mut().next_packet() {
                    Ok(packet) => {
                        batch.frames += 1;
                        batch.bytes += packet.data.len();
                        self.meter.add_bytes_in(packet.data.len() as u64);
                        if packet.header.caplen != packet.header.len
                            || packet.data.len() != packet.header.caplen as usize
                            || packet.data.len() > self.policy.max_frame_bytes
                        {
                            batch.truncated_frames += 1;
                            continue;
                        }
                        // Kernel BPF observes VLAN-offloaded bytes. Admit the fully
                        // restored frame shape, retaining VLAN0 and rejecting tag stacks.
                        if EthernetHeader::parse(packet.data).is_err() {
                            batch.filtered_frames += 1;
                            continue;
                        }
                        #[cfg(target_os = "macos")]
                        let kernel_microseconds = i64::from(packet.header.ts.tv_usec);
                        #[cfg(target_os = "linux")]
                        let kernel_microseconds = packet.header.ts.tv_usec;
                        let reception = self.clock.receive(
                            packet.header.ts.tv_sec,
                            kernel_microseconds,
                            Reading::now(),
                        )?;
                        accept(Frame {
                            bytes: packet.data,
                            wire_len: packet.header.len,
                            reception,
                            kernel_seconds: packet.header.ts.tv_sec,
                            kernel_microseconds,
                        })?;
                    }
                    Err(PcapError::TimeoutExpired) => {
                        ready.clear_ready();
                        if batch.frames > 0 {
                            return Ok(batch);
                        }
                        break;
                    }
                    Err(error) => return Err(capture_error(error)),
                }
            }
        }
    }

    /// Check that the configured name still denotes this capture's real interface.
    /// Intended for health ticks, never per-packet name resolution.
    pub fn check_interface(&self) -> DriverResult<()> {
        if if_nametoindex(self.policy.interface.as_str()).map_err(capture_error)?
            != self.interface_index
        {
            return Err(DriverError::SessionError(
                "GOOSE Ethernet interface was replaced".into(),
            ));
        }
        Ok(())
    }

    /// Close the actual capture synchronously, then confirm physical lease release.
    pub fn close(self) -> DriverResult<()> {
        let Self { fd, lease, .. } = self;
        drop(fd);
        lease.release()
    }
}

fn capture_error(error: impl Display) -> DriverError {
    DriverError::SessionError(format!("GOOSE capture: {error}"))
}

#[cfg(test)]
mod tests {
    use super::{NativeCapture, Opener, Policy};
    use anyhow::Result as AnyhowResult;
    use ng_gateway_sdk::{
        error::{DriverError, DriverResult},
        southward::transport::{
            ethernet::EthernetCaptureRegistry, noop::NoopSouthwardTransportMeter,
        },
    };
    use std::{
        future,
        sync::{mpsc, Arc},
        time::Duration,
    };
    use tokio::{
        task as tokio_task,
        time::{self, Instant},
    };
    use tokio_util::sync::CancellationToken;

    fn policy() -> Policy {
        Policy {
            interface: "unused-lab".into(),
            max_frame_bytes: 9216,
            kernel_buffer_bytes: 1024 * 1024,
            max_batch_frames: 64,
            max_batch_bytes: 64 * 1024,
            max_timestamp_error_us: 2_000,
        }
    }

    #[tokio::test]
    async fn cancelled_shutdown_retains_worker_lease_and_closed_admission() -> AnyhowResult<()> {
        let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
        let lease = registry.acquire(7, policy().reserved_native_bytes()?)?;
        let (release, wait) = mpsc::sync_channel::<()>(1);
        let opener = Opener::default();
        opener.state.lock().await.task = Some(tokio_task::spawn_blocking(move || {
            let _lease = lease;
            wait.recv()
                .map_err(|error| DriverError::SessionError(error.to_string()))?;
            Err(DriverError::SessionError(
                "controlled activation failure".into(),
            ))
        }));
        assert!(time::timeout(Duration::from_millis(10), opener.shutdown())
            .await
            .is_err());
        assert!(opener.state.lock().await.task.is_some());
        assert!(matches!(
            registry.acquire(7, 1),
            Err(DriverError::ResourceExhausted { .. })
        ));
        let result = opener
            .open(
                policy(),
                &registry,
                Arc::new(NoopSouthwardTransportMeter),
                &CancellationToken::new(),
                Instant::now() + Duration::from_secs(1),
            )
            .await;
        assert!(matches!(result, Err(DriverError::ServiceUnavailable)));
        release.send(())?;
        opener.shutdown().await?;
        assert!(opener.state.lock().await.task.is_none());
        registry.acquire(7, 1)?.release()?;
        opener.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn dropped_open_waiter_does_not_detach_preceding_activation() -> AnyhowResult<()> {
        let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
        let lease = registry.acquire(7, policy().reserved_native_bytes()?)?;
        let (release, wait) = mpsc::sync_channel::<()>(1);
        let opener = Opener::default();
        opener.state.lock().await.task = Some(tokio_task::spawn_blocking(move || {
            let _lease = lease;
            wait.recv()
                .map_err(|error| DriverError::SessionError(error.to_string()))?;
            Err(DriverError::SessionError(
                "controlled activation failure".into(),
            ))
        }));
        assert!(time::timeout(
            Duration::from_millis(10),
            opener.open(
                policy(),
                &registry,
                Arc::new(NoopSouthwardTransportMeter),
                &CancellationToken::new(),
                Instant::now() + Duration::from_secs(1)
            )
        )
        .await
        .is_err());
        assert!(opener.state.lock().await.task.is_some());
        assert!(matches!(
            registry.acquire(7, 1),
            Err(DriverError::ResourceExhausted { .. })
        ));
        release.send(())?;
        opener.shutdown().await?;
        registry.acquire(7, 1)?.release()?;
        Ok(())
    }

    #[tokio::test]
    async fn join_failure_is_retained_by_repeated_shutdown() -> AnyhowResult<()> {
        let opener = Opener::default();
        let task = tokio::spawn(future::pending::<DriverResult<NativeCapture>>());
        task.abort();
        opener.state.lock().await.task = Some(task);
        assert!(matches!(
            opener.shutdown().await,
            Err(DriverError::ShutdownIncomplete { .. })
        ));
        assert!(matches!(
            opener.shutdown().await,
            Err(DriverError::ShutdownIncomplete { .. })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn open_observing_join_failure_cannot_make_shutdown_green() -> AnyhowResult<()> {
        let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
        let opener = Opener::default();
        let task = tokio::spawn(future::pending::<DriverResult<NativeCapture>>());
        task.abort();
        opener.state.lock().await.task = Some(task);
        let result = opener
            .open(
                policy(),
                &registry,
                Arc::new(NoopSouthwardTransportMeter),
                &CancellationToken::new(),
                Instant::now() + Duration::from_secs(1),
            )
            .await;
        assert!(matches!(
            result,
            Err(DriverError::ShutdownIncomplete { .. })
        ));
        assert!(matches!(
            opener.shutdown().await,
            Err(DriverError::ShutdownIncomplete { .. })
        ));
        Ok(())
    }
}
