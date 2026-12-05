//! Read cumulative native log admission refusals at scrape time.

use super::resource_quotas::label;
use prometheus::proto::{Counter, Metric, MetricFamily, MetricType};

#[derive(Debug)]
pub(super) struct NativeLogRefusals {
    payload: MetricFamily,
    queue: MetricFamily,
}

impl Default for NativeLogRefusals {
    fn default() -> Self {
        Self {
            payload: Self::template(
                "ng_gateway_native_log_payload_refused_total",
                "Native log payloads refused during host storage admission.",
            ),
            queue: Self::template(
                "ng_gateway_native_log_queue_backing_refused_total",
                "Native log items refused while admitting the host FIFO backing.",
            ),
        }
    }
}

impl NativeLogRefusals {
    fn template(name: &str, help: &str) -> MetricFamily {
        let mut family = MetricFamily::default();
        family.set_name(name.to_owned());
        family.set_help(help.to_owned());
        family.set_field_type(MetricType::COUNTER);
        for role in ["driver", "plugin"] {
            let mut sample = Metric::default();
            sample.set_label(vec![label("role", role)]);
            family.mut_metric().push(sample);
        }
        family
    }

    pub(super) fn snapshot(&self, payload: [u64; 2], queue: [u64; 2]) -> [MetricFamily; 2] {
        [(&self.payload, payload), (&self.queue, queue)].map(|(template, totals)| {
            let mut family = template.clone();
            for (sample, total) in family.mut_metric().iter_mut().zip(totals) {
                let mut value = Counter::default();
                value.set_value(total as f64);
                sample.set_counter(value);
            }
            family
        })
    }
}

#[cfg(test)]
mod tests {
    use super::NativeLogRefusals;
    use crate::metrics::NGMetricsHub;
    use prometheus::TextEncoder;
    use std::{error::Error, io::Error as IoError, thread};

    #[test]
    fn scrapes_preserve_refusal_totals() -> Result<(), Box<dyn Error>> {
        let refusals = NativeLogRefusals::default();
        let (empty, populated) = thread::scope(|scope| {
            let empty = scope.spawn(|| refusals.snapshot([0, 0], [0, 0]));
            let populated = scope.spawn(|| refusals.snapshot([3, 7], [2, 5]));
            Ok::<_, IoError>((
                empty
                    .join()
                    .map_err(|_| IoError::other("empty scrape failed"))?,
                populated
                    .join()
                    .map_err(|_| IoError::other("populated scrape failed"))?,
            ))
        })?;
        let encoder = TextEncoder::new();
        let empty_text = encoder.encode_to_string(&empty)?;
        let populated_text = encoder.encode_to_string(&populated)?;
        assert!(
            empty_text.contains("ng_gateway_native_log_payload_refused_total{role=\"driver\"} 0\n")
        );
        assert!(
            empty_text.contains("ng_gateway_native_log_payload_refused_total{role=\"plugin\"} 0\n")
        );
        assert!(
            populated_text.contains("# TYPE ng_gateway_native_log_payload_refused_total counter\n")
        );
        assert!(populated_text
            .contains("ng_gateway_native_log_payload_refused_total{role=\"driver\"} 3\n"));
        assert!(populated_text
            .contains("ng_gateway_native_log_payload_refused_total{role=\"plugin\"} 7\n"));
        assert!(populated_text
            .contains("ng_gateway_native_log_queue_backing_refused_total{role=\"driver\"} 2\n"));
        assert!(populated_text
            .contains("ng_gateway_native_log_queue_backing_refused_total{role=\"plugin\"} 5\n"));
        let served = NGMetricsHub::new()?.gather_prometheus_text()?;
        let served = String::from_utf8(served.body)?;
        assert!(served.contains("# TYPE ng_gateway_native_log_payload_refused_total counter\n"));
        assert!(served.contains("ng_gateway_native_log_payload_refused_total{role=\"driver\"} "));
        assert!(served.contains("ng_gateway_native_log_payload_refused_total{role=\"plugin\"} "));
        Ok(())
    }
}
