//! Bounded, process-level alarm sampler facts for external observation.

use super::resource_quotas::{gauge, label};
use ng_gateway_domain::{
    domain::resource_alarm::{
        AppAlarmClock, AppQuotaAlarmNotification, QuotaAlarmNotification, QuotaAlarmResource,
    },
    error::{NGError, NGResult},
};
use prometheus::{
    proto::{MetricFamily, MetricType},
    Error as PrometheusError, IntGauge, IntGaugeVec, Opts, Registry,
};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// The same sampler facts used by the runtime health response.
#[derive(Debug)]
pub(super) struct QuotaAlarmMetrics {
    observed_timestamp: IntGaugeVec,
    storage_fault: IntGauge,
    history_saturated: IntGauge,
    management_observed_timestamp: IntGaugeVec,
    management_history_saturated: IntGauge,
    notifications: Mutex<Option<(Instant, Vec<QuotaAlarmNotification>)>>,
    app_observed_timestamp: IntGauge,
    app_storage_fault: IntGauge,
    app_notifications: Mutex<Option<(Instant, Vec<AppQuotaAlarmNotification>)>>,
}

impl QuotaAlarmMetrics {
    pub(super) fn new(registry: &Registry) -> NGResult<Self> {
        let registered = || -> Result<Self, PrometheusError> {
            let observed_timestamp = IntGaugeVec::new(
                Opts::new(
                    "extension_store_alarm_observation_timestamp_seconds",
                    "Unix time of the last successful journal or selected source observation",
                ),
                &["kind"],
            )?;
            let storage_fault = IntGauge::new(
                "extension_store_alarm_storage_fault",
                "Whether the most recent original alarm transaction failed to persist",
            )?;
            let history_saturated = IntGauge::new(
                "extension_store_alarm_history_saturated",
                "Whether a new active record hit the original durable alarm history capacity",
            )?;
            let management_observed_timestamp = IntGaugeVec::new(
                Opts::new(
                    "quota_management_alarm_observation_timestamp_seconds",
                    "Unix time of the last committed independent management refusal-rate sample",
                ),
                &["kind"],
            )?;
            let management_history_saturated = IntGauge::new(
                "quota_management_alarm_history_saturated",
                "Whether management alarm history reached its durable capacity",
            )?;
            let app_observed_timestamp = IntGauge::new(
                "northward_app_queue_alarm_observation_timestamp_seconds",
                "Unix time of the last durable application quota alarm poll",
            )?;
            let app_storage_fault = IntGauge::new(
                "northward_app_queue_alarm_storage_fault",
                "Whether the most recent application quota alarm transaction failed",
            )?;
            registry.register(Box::new(observed_timestamp.clone()))?;
            registry.register(Box::new(storage_fault.clone()))?;
            registry.register(Box::new(history_saturated.clone()))?;
            registry.register(Box::new(management_observed_timestamp.clone()))?;
            registry.register(Box::new(management_history_saturated.clone()))?;
            registry.register(Box::new(app_observed_timestamp.clone()))?;
            registry.register(Box::new(app_storage_fault.clone()))?;
            Ok(Self {
                observed_timestamp,
                storage_fault,
                history_saturated,
                management_observed_timestamp,
                management_history_saturated,
                notifications: Mutex::new(None),
                app_observed_timestamp,
                app_storage_fault,
                app_notifications: Mutex::new(None),
            })
        };
        registered().map_err(|error| {
            NGError::Error(format!("Register resource quota alarm metrics: {error}"))
        })
    }

    /// A failed transaction never rewrites a successful observation timestamp.
    pub(super) fn failed(&self) {
        self.storage_fault.set(1);
        if let Ok(mut sample) = self.notifications.lock() {
            *sample = None;
        }
    }

    /// Record terminal durability separately from selected source availability.
    pub(super) fn committed(
        &self,
        at_seconds: i64,
        source_available: bool,
        history_saturated: bool,
        sampled_at: Instant,
        notifications: Vec<QuotaAlarmNotification>,
    ) {
        if let Ok(mut sample) = self.notifications.lock() {
            *sample = Some((sampled_at, notifications));
        }
        self.observed_timestamp
            .with_label_values(&["journal"])
            .set(at_seconds);
        if source_available {
            self.observed_timestamp
                .with_label_values(&["source"])
                .set(at_seconds);
        }
        self.storage_fault.set(0);
        if history_saturated {
            self.history_saturated.set(1);
        }
    }

    pub(super) fn clear_notifications(&self) {
        if let Ok(mut sample) = self.notifications.lock() {
            *sample = None;
        }
        if let Ok(mut sample) = self.app_notifications.lock() {
            *sample = None;
        }
    }

    pub(super) fn apps_committed(
        &self,
        at_seconds: i64,
        notifications: Vec<AppQuotaAlarmNotification>,
    ) {
        self.app_observed_timestamp.set(at_seconds);
        self.app_storage_fault.set(0);
        if let Ok(mut reading) = self.app_notifications.lock() {
            *reading = Some((Instant::now(), notifications));
        }
    }

    pub(super) fn apps_failed(&self) {
        self.app_storage_fault.set(1);
        if let Ok(mut reading) = self.app_notifications.lock() {
            *reading = None;
        }
    }

    /// Record management freshness only after the refusal rate was evaluated and committed.
    pub(super) fn management_committed(&self, at_seconds: i64, history_saturated: bool) {
        self.management_observed_timestamp
            .with_label_values(&["refusal_rate"])
            .set(at_seconds);
        if history_saturated {
            self.management_history_saturated.set(1);
        }
    }

    /// Read the current committed sample with one freshness decision per scrape.
    pub(super) fn notification_metrics(&self) -> impl Iterator<Item = MetricFamily> {
        let create = |resource: QuotaAlarmResource, name, description: &str| {
            let mut family = MetricFamily::default();
            family.set_name(format!("ng_gateway_{}_alarm_{name}", resource.as_str()));
            family.set_help(description.to_owned());
            family.set_field_type(MetricType::GAUGE);
            family
        };
        let create_firing = |resource| {
            create(
                resource,
                "firing",
                "The current committed resource alarm is firing or acknowledged.",
            )
        };
        let create_silenced = |resource| {
            create(
                resource,
                "silenced",
                "The current firing resource alarm has an active silence.",
            )
        };
        let extension = QuotaAlarmResource::ExtensionStore;
        let management = QuotaAlarmResource::QuotaManagement;
        let mut families = [
            create_firing(extension),
            create_silenced(extension),
            create_firing(management),
            create_silenced(management),
            create(
                QuotaAlarmResource::NorthwardAppQueue,
                "firing",
                "At least one fresh application quota alarm is firing or acknowledged.",
            ),
            create(
                QuotaAlarmResource::NorthwardAppQueue,
                "silenced",
                "All fresh firing application quota alarms for this metric and severity are silenced.",
            ),
        ];
        let reading = self.notifications.lock().ok();
        if let Some((_, signals)) = reading
            .as_deref()
            .and_then(Option::as_ref)
            .filter(|(at, _)| at.elapsed() <= Duration::from_secs(3))
        {
            for sample in signals {
                let rule = sample.rule_id.to_string();
                let resource = sample.metric.resource();
                let labels = || {
                    vec![
                        label("resource", resource.as_str()),
                        label("rule", &rule),
                        label("metric", sample.metric.as_str()),
                        label("severity", sample.severity.as_str()),
                    ]
                };
                let first = match resource {
                    QuotaAlarmResource::ExtensionStore => 0,
                    QuotaAlarmResource::QuotaManagement => 2,
                    QuotaAlarmResource::NorthwardAppQueue => continue,
                };
                gauge(
                    &mut families[first],
                    labels(),
                    f64::from(u8::from(sample.firing)),
                );
                gauge(
                    &mut families[first + 1],
                    labels(),
                    f64::from(u8::from(sample.silenced)),
                );
            }
        }
        let app_reading = self.app_notifications.lock().ok();
        if let Some((_, signals)) = app_reading
            .as_deref()
            .and_then(Option::as_ref)
            .filter(|(at, _)| at.elapsed() <= Duration::from_millis(AppAlarmClock::MAX_AGE_MS))
        {
            for signal in signals {
                let labels = || {
                    vec![
                        label("resource", QuotaAlarmResource::NorthwardAppQueue.as_str()),
                        label("metric", signal.metric.as_str()),
                        label("severity", signal.severity.as_str()),
                    ]
                };
                gauge(
                    &mut families[4],
                    labels(),
                    f64::from(u8::from(signal.firing)),
                );
                gauge(
                    &mut families[5],
                    labels(),
                    f64::from(u8::from(signal.silenced)),
                );
            }
        }
        families
            .into_iter()
            .filter(|family| !family.get_metric().is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_domain::domain::resource_alarm::{QuotaAlarmMetric, QuotaAlarmSeverity};
    use prometheus::TextEncoder;

    #[test]
    fn silenced_durable_alarm_keeps_its_firing_signal_and_missing_data_is_omitted() -> NGResult<()>
    {
        let registry = Registry::new();
        let metrics = QuotaAlarmMetrics::new(&registry)?;
        let state = QuotaAlarmNotification {
            rule_id: 9,
            metric: QuotaAlarmMetric::ExternalSourceDrift,
            severity: QuotaAlarmSeverity::Warning,
            firing: true,
            silenced: true,
        };
        metrics.committed(42, true, false, Instant::now(), vec![state]);
        let encoded = TextEncoder::new()
            .encode_to_string(&metrics.notification_metrics().collect::<Vec<_>>())
            .map_err(|e| NGError::Error(e.to_string()))?;
        assert!(encoded.lines().any(|line| line
            .starts_with("ng_gateway_extension_store_alarm_firing{")
            && line.ends_with(" 1")));
        assert!(encoded.lines().any(|line| line
            .starts_with("ng_gateway_extension_store_alarm_silenced{")
            && line.ends_with(" 1")));
        assert!(!encoded.contains("ng_gateway_quota_management_alarm_"));
        metrics.committed(
            43,
            true,
            false,
            Instant::now(),
            vec![
                state,
                QuotaAlarmNotification {
                    rule_id: 10,
                    metric: QuotaAlarmMetric::SourceBackingRefusalsPerSecond,
                    severity: QuotaAlarmSeverity::Warning,
                    firing: true,
                    silenced: false,
                },
            ],
        );
        let encoded = TextEncoder::new()
            .encode_to_string(&metrics.notification_metrics().collect::<Vec<_>>())
            .map_err(|e| NGError::Error(e.to_string()))?;
        assert!(encoded.lines().any(|line| {
            line.starts_with("ng_gateway_quota_management_alarm_firing{")
                && line.contains("resource=\"quota_management\"")
                && line.ends_with(" 1")
        }));
        metrics.failed();
        assert!(metrics.notification_metrics().next().is_none());
        Ok(())
    }
}
