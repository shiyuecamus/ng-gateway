//! Conservative conversion of qualified software-realtime capture stamps into source time.
//!
//! The capture backend must independently establish its timestamp source. Resolution
//! alone is not an accuracy contract. A fixed activation anchor is never recalibrated
//! after a clock discontinuity, so a replacement capture is required after uncertainty.

use crate::config::config_error;
use chrono::{DateTime, Utc};
use ng_gateway_sdk::error::{DriverError, DriverResult};
use std::time::{Duration, Instant};

/// One wall-clock reading bracketed by the capture owner's monotonic clock.
#[derive(Clone, Copy)]
pub(super) struct Reading {
    pub before: Instant,
    pub wall: DateTime<Utc>,
    pub after: Instant,
}

impl Reading {
    pub fn now() -> Self {
        let before = Instant::now();
        let wall = Utc::now();
        let after = Instant::now();
        Self {
            before,
            wall,
            after,
        }
    }
}

/// The original owner anchor and explicit clock/source error allowance.
pub(super) struct Clock {
    anchor: Reading,
    error: Duration,
    origin: Instant,
    retired: bool,
}

impl Clock {
    pub fn new(anchor: Reading, maximum_error_us: u32) -> DriverResult<Self> {
        if !(1..=1_000_000).contains(&maximum_error_us) || anchor.after < anchor.before {
            return Err(config_error(
                "GOOSE capture requires an explicit bounded timestamp error policy",
            ));
        }
        let error = Duration::from_micros(u64::from(maximum_error_us));
        if anchor.after.duration_since(anchor.before) > error {
            return Err(uncertain());
        }
        let origin = anchor.before.checked_sub(error).ok_or_else(uncertain)?;
        Ok(Self {
            anchor,
            error,
            origin,
            retired: false,
        })
    }

    /// The activation clock domain predates all admissible source receptions.
    pub fn origin(&self) -> Instant {
        self.origin
    }

    /// The earliest defensible reception bounds the exclusive TAL admission window.
    pub fn receive(
        &mut self,
        seconds: i64,
        microseconds: i64,
        now: Reading,
    ) -> DriverResult<super::receiver::Reception> {
        if self.retired {
            return Err(uncertain());
        }
        let result = self.qualify(seconds, microseconds, now);
        if result.is_err() {
            self.retired = true;
        }
        result
    }

    fn qualify(
        &self,
        seconds: i64,
        microseconds: i64,
        now: Reading,
    ) -> DriverResult<super::receiver::Reception> {
        if !(0..1_000_000).contains(&microseconds)
            || now.before < self.anchor.after
            || now.after < now.before
            || now.after.duration_since(now.before) > self.error
        {
            return Err(uncertain());
        }
        let elapsed_wall = now
            .wall
            .signed_duration_since(self.anchor.wall)
            .to_std()
            .map_err(|_| uncertain())?;
        let minimum_elapsed = now
            .before
            .duration_since(self.anchor.after)
            .saturating_sub(self.error);
        let maximum_elapsed = now
            .after
            .duration_since(self.anchor.before)
            .checked_add(self.error)
            .ok_or_else(uncertain)?;
        if elapsed_wall < minimum_elapsed || elapsed_wall > maximum_elapsed {
            return Err(uncertain());
        }
        let nanos = u32::try_from(microseconds)
            .map_err(|_| uncertain())?
            .checked_mul(1000)
            .ok_or_else(uncertain)?;
        let received_utc = DateTime::from_timestamp(seconds, nanos).ok_or_else(uncertain)?;
        let offset = received_utc.signed_duration_since(self.anchor.wall);
        let mapped = if offset >= chrono::Duration::zero() {
            self.anchor
                .before
                .checked_add(offset.to_std().map_err(|_| uncertain())?)
        } else {
            self.anchor
                .before
                .checked_sub((-offset).to_std().map_err(|_| uncertain())?)
        }
        .ok_or_else(uncertain)?;
        let received_at = mapped.checked_sub(self.error).ok_or_else(uncertain)?;
        if received_at < self.origin() || received_at > now.after {
            return Err(uncertain());
        }
        Ok(super::receiver::Reception {
            received_at,
            processed_at: now.after,
            received_utc,
            processed_utc: now.wall,
        })
    }
}

fn uncertain() -> DriverError {
    DriverError::SessionError(
        "GOOSE native timestamp clock is uncertain or discontinuous; capture must retire".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::{Clock, Reading};
    use chrono::{DateTime, Utc};
    use std::{
        error::Error,
        time::{Duration, Instant},
    };

    #[test]
    fn native_backlog_maps_to_original_arrival_with_a_conservative_error_bound(
    ) -> Result<(), Box<dyn Error>> {
        let before = Instant::now();
        let wall = DateTime::<Utc>::from_timestamp(100, 0).ok_or("wall anchor")?;
        let mut clock = Clock::new(
            Reading {
                before,
                wall,
                after: before + Duration::from_micros(10),
            },
            2000,
        )?;
        let reception = clock.receive(
            100,
            20_000,
            Reading {
                before: before + Duration::from_millis(200),
                wall: wall + chrono::Duration::milliseconds(200),
                after: before + Duration::from_millis(200) + Duration::from_micros(10),
            },
        )?;
        assert_eq!(
            reception.received_at.duration_since(before),
            Duration::from_millis(18)
        );
        assert_eq!(
            reception.processed_at.duration_since(before),
            Duration::from_millis(200) + Duration::from_micros(10)
        );
        assert_eq!(
            reception.received_utc,
            wall + chrono::Duration::milliseconds(20)
        );
        assert_eq!(
            reception.processed_utc,
            wall + chrono::Duration::milliseconds(200)
        );
        Ok(())
    }

    #[test]
    fn wall_steps_fail_closed_without_reanchoring_the_original_capture(
    ) -> Result<(), Box<dyn Error>> {
        let before = Instant::now();
        let wall = DateTime::<Utc>::from_timestamp(100, 0).ok_or("wall anchor")?;
        for changed_ms in [80, 120] {
            let mut clock = Clock::new(
                Reading {
                    before,
                    wall,
                    after: before,
                },
                2000,
            )?;
            assert!(clock
                .receive(
                    100,
                    50_000,
                    Reading {
                        before: before + Duration::from_millis(100),
                        wall: wall + chrono::Duration::milliseconds(changed_ms),
                        after: before + Duration::from_millis(100)
                    }
                )
                .is_err());
            assert!(clock
                .receive(
                    100,
                    50_000,
                    Reading {
                        before: before + Duration::from_millis(100),
                        wall: wall + chrono::Duration::milliseconds(100),
                        after: before + Duration::from_millis(100)
                    }
                )
                .is_err());
        }
        Ok(())
    }

    #[test]
    fn future_pre_activation_and_invalid_native_stamp_fields_are_rejected(
    ) -> Result<(), Box<dyn Error>> {
        let before = Instant::now();
        let wall = DateTime::<Utc>::from_timestamp(100, 0).ok_or("wall anchor")?;
        let now = Reading {
            before: before + Duration::from_millis(100),
            wall: wall + chrono::Duration::milliseconds(100),
            after: before + Duration::from_millis(100),
        };
        for (seconds, micros) in [
            (99, 999_999),
            (100, -1),
            (100, 1_000_000),
            (100, 120_000),
            (i64::MAX, 0),
        ] {
            let mut clock = Clock::new(
                Reading {
                    before,
                    wall,
                    after: before,
                },
                2000,
            )?;
            assert!(clock.receive(seconds, micros, now).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_descheduled_clock_read_cannot_exceed_the_qualified_error_budget(
    ) -> Result<(), Box<dyn Error>> {
        let before = Instant::now();
        let wall = DateTime::<Utc>::from_timestamp(100, 0).ok_or("wall anchor")?;
        assert!(Clock::new(
            Reading {
                before,
                wall,
                after: before + Duration::from_millis(3)
            },
            2000
        )
        .is_err());
        let mut clock = Clock::new(
            Reading {
                before,
                wall,
                after: before,
            },
            2000,
        )?;
        assert!(clock
            .receive(
                100,
                50_000,
                Reading {
                    before: before + Duration::from_millis(100),
                    wall: wall + chrono::Duration::milliseconds(100),
                    after: before + Duration::from_millis(103)
                }
            )
            .is_err());
        assert!(clock
            .receive(
                100,
                50_000,
                Reading {
                    before: before + Duration::from_millis(100),
                    wall: wall + chrono::Duration::milliseconds(100),
                    after: before + Duration::from_millis(100)
                }
            )
            .is_err());
        Ok(())
    }
}
