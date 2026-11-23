use ng_proto_iec104::asdu::Asdu;
use std::{
    sync::atomic::{AtomicU8, Ordering},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionLifecycle {
    Idle,
    Connecting,
    Handshaking,
    Active,
    Inactive,
    Closing,
    Closed,
    Failed(String),
}

#[derive(Debug, Clone)]
pub enum SessionEvent {
    LifecycleChanged(ConnectionLifecycle),
    WindowFullDrop,
    LowPriorityMerged,
    MemoryBudgetDrop,
    FrameTooLargeDrop,
    T1Timeout,
}

/// ConnectionConfig holds all timing and capacity parameters for an IEC104 session.
///
/// - t0: TCP connection establishment timeout
/// - t1: Confirmation timeout for completed I/U frames
/// - t2: Acknowledge aggregation timeout for S-frames
/// - t3: Idle test frame interval
/// - k: Maximum number of unacknowledged I-frames (window size)
/// - w: Acknowledge aggregation threshold (number of I-frames)
/// - send_queue_capacity: Capacity of outbound request queue
/// - auto_reconnect: Whether to auto reconnect when connection lost
/// - reconnect_min_delay_ms: Minimum backoff delay in milliseconds
/// - reconnect_max_delay_ms: Maximum backoff delay in milliseconds
#[derive(Debug, Clone)]
pub struct ConnectionConfig {
    pub t0_ms: u64,
    pub t1_ms: u64,
    pub t2_ms: u64,
    pub t3_ms: u64,
    pub k_window: u16,
    pub w_threshold: u16,
    pub send_queue_capacity: usize,
    // network tuning
    pub tcp_nodelay: bool,
    // max bytes allowed for unsent queues (high+low)
    pub max_pending_asdu_bytes: usize,
    // discard low-priority I-frames when window is full
    pub discard_low_priority_when_window_full: bool,
    // coalesce low-priority items by replacing last
    pub merge_low_priority: bool,
    // low-priority flush age threshold; if Some and exceeded, force send once when window allows
    pub low_prio_flush_max_age_ms: u64,
}

impl ConnectionConfig {
    /// Both count and byte reservations use u32 acquisition counts and a Tokio semaphore.
    pub(crate) const MAX_CONTROL_CAPACITY: usize = if Semaphore::MAX_PERMITS < u32::MAX as usize {
        Semaphore::MAX_PERMITS
    } else {
        u32::MAX as usize
    };
}

impl From<&crate::types::Iec104ChannelConfig> for ConnectionConfig {
    /// Convert immutable channel settings once without creating another deadline or owner.
    fn from(config: &crate::types::Iec104ChannelConfig) -> Self {
        Self {
            t0_ms: u64::from(config.t0_ms),
            t1_ms: u64::from(config.t1_ms),
            t2_ms: u64::from(config.t2_ms),
            t3_ms: u64::from(config.t3_ms),
            k_window: config.k_window,
            w_threshold: config.w_threshold,
            send_queue_capacity: config.send_queue_capacity,
            tcp_nodelay: config.tcp_nodelay,
            max_pending_asdu_bytes: config.max_pending_asdu_bytes,
            discard_low_priority_when_window_full: config.discard_low_priority_when_window_full,
            merge_low_priority: config.merge_low_priority,
            low_prio_flush_max_age_ms: config.low_prio_flush_max_age_ms,
        }
    }
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            t0_ms: 10000,
            t1_ms: 15000,
            t2_ms: 10000,
            t3_ms: 20000,
            k_window: 12,
            w_threshold: 8,
            send_queue_capacity: 1024,
            tcp_nodelay: true,
            max_pending_asdu_bytes: 1024 * 1024,
            discard_low_priority_when_window_full: true,
            merge_low_priority: true,
            low_prio_flush_max_age_ms: 2000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplicationState {
    Inactive = 0,
    Active = 1,
}

#[derive(Debug)]
pub struct ApplicationStateCell(AtomicU8);

impl ApplicationStateCell {
    pub fn new(initial: ApplicationState) -> Self {
        Self(AtomicU8::new(initial as u8))
    }

    pub fn load(&self) -> ApplicationState {
        match self.0.load(Ordering::Relaxed) {
            1 => ApplicationState::Active,
            _ => ApplicationState::Inactive,
        }
    }

    pub fn store(&self, state: ApplicationState) {
        self.0.store(state as u8, Ordering::Relaxed);
    }

    pub fn is_active(&self) -> bool {
        matches!(self.load(), ApplicationState::Active)
    }
}

/// Runtime state owns queued ASDU values and a clock origin; protocol windows stay in the kernel.
pub struct SessionState {
    pub window: ng_proto_iec104::window::Window,
    pub link: ng_proto_iec104::link::Link,
    pub origin: Instant,
    pub last_low_prio: Option<Asdu>,
    pub last_low_prio_since: Option<Instant>,
}

/// One actual runtime clock observation and its immutable association origin.
pub struct Observation {
    /// Immutable local instant captured when the association state was created.
    pub origin: Instant,
    /// Actual caller clock sample; no fallback or calendar inference is permitted.
    pub observed: Instant,
}

impl TryFrom<Observation> for Duration {
    type Error = ng_proto_iec104::window::Error;
    fn try_from(value: Observation) -> Result<Self, Self::Error> {
        value
            .observed
            .checked_duration_since(value.origin)
            .ok_or(ng_proto_iec104::window::Error::Time)
    }
}

impl SessionState {
    /// Establish the bounded protocol window before any association data transfer.
    pub fn new(
        config: &ConnectionConfig,
        now: Instant,
    ) -> Result<Self, ng_proto_iec104::window::Error> {
        let sequence = ng_proto_iec104::frame::Sequence::try_from(0)
            .map_err(|_| ng_proto_iec104::window::Error::Configuration)?;
        let window = ng_proto_iec104::window::Window::new(
            ng_proto_iec104::window::Limits {
                maximum_pending: config.k_window,
                maximum_bytes: config.max_pending_asdu_bytes,
                receive_threshold: config.w_threshold,
                acknowledgement_timeout: Duration::from_millis(config.t1_ms),
                receive_delay: Duration::from_millis(config.t2_ms),
            },
            sequence,
            sequence,
            Duration::ZERO,
        )?;
        let link = ng_proto_iec104::link::Link::new(
            Duration::from_millis(config.t1_ms),
            Duration::from_millis(config.t3_ms),
            Duration::ZERO,
        )
        .map_err(|_| ng_proto_iec104::window::Error::Configuration)?;
        Ok(Self {
            window,
            link,
            origin: now,
            last_low_prio: None,
            last_low_prio_since: None,
        })
    }
    /// Replace only the runtime-owned low-priority ASDU merge slot.
    pub fn set_last_low_prio(&mut self, asdu: Asdu, now: Instant) {
        self.last_low_prio = Some(asdu);
        self.last_low_prio_since = Some(now);
    }
    /// Move the merged value out of its sole runtime owner.
    pub fn take_last_low_prio(&mut self) -> Option<Asdu> {
        self.last_low_prio_since = None;
        self.last_low_prio.take()
    }
    /// Runtime merge age is independent of protocol acknowledgement state.
    pub fn should_flush_low_prio(&self, now: Instant, max_age_ms: u64) -> bool {
        self.last_low_prio.is_some()
            && self
                .last_low_prio_since
                .and_then(|since| now.checked_duration_since(since))
                .is_some_and(|age| age >= Duration::from_millis(max_age_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clock_observation_never_normalizes_a_future_origin(
    ) -> Result<(), ng_proto_iec104::window::Error> {
        let origin = Instant::now();
        assert_eq!(
            Duration::try_from(Observation {
                origin,
                observed: origin + Duration::from_millis(5)
            })?,
            Duration::from_millis(5)
        );
        assert_eq!(
            Duration::try_from(Observation {
                origin: origin + Duration::from_millis(1),
                observed: origin
            }),
            Err(ng_proto_iec104::window::Error::Time)
        );
        Ok(())
    }
}
