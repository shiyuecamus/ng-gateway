use anyhow::Result as AnyhowResult;
use std::time::Duration;

/// Limit an exact measurement series to eight megabytes of raw nanosecond samples.
pub const MAX_SAMPLES: usize = 1_000_000;

/// Exact latency samples with deterministic nearest-rank percentiles after collection.
#[derive(Debug, Clone)]
pub struct DurationStats {
    nanos: Vec<u64>,
    sum_ns: u128,
    limit: usize,
}

impl Default for DurationStats {
    fn default() -> Self {
        Self::bounded(MAX_SAMPLES)
    }
}

impl DurationStats {
    /// Give this series a share of its scenario's maximum measurement storage.
    pub fn bounded(limit: usize) -> Self {
        Self {
            nanos: Vec::new(),
            sum_ns: 0,
            limit,
        }
    }

    /// Preserve every exact sample or reject the measurement when its budget is exhausted.
    pub fn record(&mut self, duration: Duration) -> AnyhowResult<()> {
        let nanos = u64::try_from(duration.as_nanos())?;
        self.reserve(1)?;
        self.nanos.push(nanos);
        self.sum_ns += u128::from(nanos);
        Ok(())
    }

    /// Aggregate complete batches without retaining an arbitrary subset of observations.
    pub fn merge_from(&mut self, mut other: Self) -> AnyhowResult<()> {
        self.reserve(other.nanos.len())?;
        self.nanos.append(&mut other.nanos);
        self.sum_ns += other.sum_ns;
        Ok(())
    }

    /// Retain raw observations in collection order for an independently recomputable report.
    pub fn nanos(&self) -> &[u64] {
        &self.nanos
    }

    /// Materialize the 50th, 95th and 99th percentiles outside the timed region.
    pub fn percentiles(&self) -> [Option<Duration>; 3] {
        let mut ordered = self.nanos.clone();
        ordered.sort_unstable();
        [50, 95, 99].map(|rank| {
            let index = (ordered.len() * rank).div_ceil(100).saturating_sub(1);
            ordered.get(index).copied().map(Duration::from_nanos)
        })
    }

    /// Smallest measured latency.
    pub fn min(&self) -> Option<Duration> {
        self.nanos.iter().copied().min().map(Duration::from_nanos)
    }

    /// Largest measured latency.
    pub fn max(&self) -> Option<Duration> {
        self.nanos.iter().copied().max().map(Duration::from_nanos)
    }

    /// Arithmetic mean across the entire series.
    pub fn avg(&self) -> Option<Duration> {
        let mean = self.sum_ns.checked_div(self.nanos.len() as u128)?;
        Some(Duration::from_nanos(mean as u64))
    }

    /// Bound geometric growth independently of the system allocator.
    fn reserve(&mut self, additional: usize) -> AnyhowResult<()> {
        let required = self
            .nanos
            .len()
            .checked_add(additional)
            .filter(|count| *count <= self.limit)
            .ok_or_else(|| anyhow::anyhow!("latency sample limit {} exceeded", self.limit))?;
        let capacity = self.nanos.capacity();
        if required > capacity {
            let next = required.max(capacity.saturating_mul(2)).min(self.limit);
            self.nanos.try_reserve_exact(next - self.nanos.len())?;
        }
        Ok(())
    }
}

/// Format a measured duration for the human-readable report.
pub fn fmt_duration_ms(duration: Option<Duration>) -> String {
    duration.map_or_else(
        || "-".into(),
        |d| format!("{:.3} ms", d.as_secs_f64() * 1000.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::anyhow::Result as AnyhowResult;

    #[test]
    fn percentile_ranks_and_rollup_use_the_original_samples() -> AnyhowResult<()> {
        let mut left = DurationStats::bounded(100);
        let mut right = DurationStats::bounded(100);
        for value in 1..=100 {
            let selected = if value % 2 == 0 {
                &mut left
            } else {
                &mut right
            };
            selected.record(Duration::from_nanos(value))?;
        }
        left.merge_from(right)?;
        assert_eq!(
            left.percentiles(),
            [50, 95, 99].map(|v| Some(Duration::from_nanos(v)))
        );
        assert_eq!(left.nanos().len(), 100);
        assert!(left.record(Duration::from_nanos(1000)).is_err());
        assert_eq!(left.nanos().len(), 100);
        Ok(())
    }
}
