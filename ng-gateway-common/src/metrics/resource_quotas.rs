//! Low-cardinality readback of the original quota owners for one scrape.

use chrono::{DateTime, Utc};
use ng_gateway_domain::domain::resource_quota::{
    web_template_workbook::WebTemplateWorkbookQuotaKey, GatewayQuotaSnapshot, GlobalQuotaKey,
    GlobalQuotaResource, QuotaAmount, QuotaUnit, QuotaUsage,
};
use prometheus::proto::{Counter, Gauge, LabelPair, Metric, MetricFamily, MetricType};

const PREFIX: &str = "ng_gateway_resource_quota_";

struct Families {
    available: MetricFamily,
    accepting: MetricFamily,
    sample_age: MetricFamily,
    limit: MetricFamily,
    used: MetricFamily,
    peak: MetricFamily,
    refusals: MetricFamily,
    now: DateTime<Utc>,
}

fn family(name: &str, help: &str, kind: MetricType) -> MetricFamily {
    let mut family = MetricFamily::default();
    family.set_name(format!("{PREFIX}{name}"));
    family.set_help(help.to_owned());
    family.set_field_type(kind);
    family
}

pub(super) fn label(name: &str, value: &str) -> LabelPair {
    let mut label = LabelPair::default();
    label.set_name(name.to_owned());
    label.set_value(value.to_owned());
    label
}

pub(super) fn gauge(family: &mut MetricFamily, labels: Vec<LabelPair>, value: f64) {
    let mut measured = Gauge::default();
    measured.set_value(value);
    let mut metric = Metric::default();
    metric.set_label(labels);
    metric.set_gauge(measured);
    family.mut_metric().push(metric);
}

impl Families {
    fn new() -> Self {
        Self {
            available: family(
                "sample_available",
                "A current original quota owner could be observed.",
                MetricType::GAUGE,
            ),
            accepting: family(
                "accepting",
                "The observed original quota owner admits new work.",
                MetricType::GAUGE,
            ),
            sample_age: family(
                "sample_age_seconds",
                "Seconds since the original quota owner was read.",
                MetricType::GAUGE,
            ),
            limit: family(
                "limit",
                "Actual admission limit in the indicated unit.",
                MetricType::GAUGE,
            ),
            used: family(
                "used",
                "Current logical charges held by the original owner.",
                MetricType::GAUGE,
            ),
            peak: family(
                "peak",
                "Peak charge observed by the same original owner.",
                MetricType::GAUGE,
            ),
            refusals: family(
                "refusals_total",
                "Cumulative authoritative refusal events in the current owner lifetime.",
                MetricType::COUNTER,
            ),
            now: Utc::now(),
        }
    }

    fn unavailable(&mut self, resource: GlobalQuotaResource) {
        self.unavailable_named(resource.as_str());
    }

    fn unavailable_named(&mut self, resource: &'static str) {
        gauge(&mut self.available, vec![label("resource", resource)], 0.0);
    }

    fn observed(
        &mut self,
        resource: GlobalQuotaResource,
        accepting: bool,
        sampled_at: DateTime<Utc>,
    ) -> Scope<'_> {
        self.observed_named(resource.as_str(), accepting, sampled_at)
    }

    fn observed_named(
        &mut self,
        resource: &'static str,
        accepting: bool,
        sampled_at: DateTime<Utc>,
    ) -> Scope<'_> {
        gauge(&mut self.available, vec![label("resource", resource)], 1.0);
        gauge(
            &mut self.accepting,
            vec![label("resource", resource)],
            f64::from(u8::from(accepting)),
        );
        if let Ok(age) = self.now.signed_duration_since(sampled_at).to_std() {
            gauge(
                &mut self.sample_age,
                vec![label("resource", resource)],
                age.as_secs_f64(),
            );
        }
        Scope {
            resource,
            families: self,
        }
    }
}

struct Scope<'a> {
    resource: &'static str,
    families: &'a mut Families,
}

impl Scope<'_> {
    fn measured(&mut self, dimension: &'static str, unit: &'static str, usage: QuotaUsage) {
        self.usage(dimension, unit, usage.limit, usage.used, Some(usage.peak));
    }

    fn usage(
        &mut self,
        dimension: &'static str,
        unit: &'static str,
        limit: QuotaAmount,
        used: QuotaAmount,
        peak: Option<QuotaAmount>,
    ) {
        let labels = || {
            vec![
                label("resource", self.resource),
                label("dimension", dimension),
                label("unit", unit),
            ]
        };
        gauge(&mut self.families.limit, labels(), limit.0 as f64);
        gauge(&mut self.families.used, labels(), used.0 as f64);
        if let Some(peak) = peak {
            gauge(&mut self.families.peak, labels(), peak.0 as f64);
        }
    }

    fn installed_limit(&mut self, dimension: &'static str, unit: &'static str, limit: QuotaAmount) {
        gauge(
            &mut self.families.limit,
            vec![
                label("resource", self.resource),
                label("dimension", dimension),
                label("unit", unit),
            ],
            limit.0 as f64,
        );
    }

    fn limit_and_observed_peak(
        &mut self,
        dimension: &'static str,
        unit: &'static str,
        limit: QuotaAmount,
        peak: QuotaAmount,
    ) {
        self.installed_limit(dimension, unit, limit);
        gauge(
            &mut self.families.peak,
            vec![
                label("resource", self.resource),
                label("dimension", dimension),
                label("unit", unit),
            ],
            peak.0 as f64,
        );
    }

    fn rejected(&mut self, reason: &'static str, count: QuotaAmount) {
        let mut value = Counter::default();
        value.set_value(count.0 as f64);
        let mut metric = Metric::default();
        metric.set_label(vec![
            label("resource", self.resource),
            label("reason", reason),
        ]);
        metric.set_counter(value);
        self.families.refusals.mut_metric().push(metric);
    }
}

/// Encode only data supplied by the current original owners without retaining cross-scrape state.
pub(super) fn collect(snapshot: &GatewayQuotaSnapshot) -> [MetricFamily; 7] {
    let mut metrics = Families::new();
    if let Some(sample) = &snapshot.extension_store {
        let mut scope = metrics.observed(
            GlobalQuotaResource::ExtensionStore,
            sample.accepting,
            sample.sampled_at,
        );
        scope.measured("pending", "count", sample.pending);
        scope.measured("pending", "bytes", sample.bytes);
        scope.rejected("total", sample.refusals_total);
    } else {
        metrics.unavailable(GlobalQuotaResource::ExtensionStore);
    }

    let sample = &snapshot.northward_events;
    let mut scope = metrics.observed(
        GlobalQuotaResource::NorthwardEvents,
        sample.accepting,
        sample.sampled_at,
    );
    scope.measured("events", "count", sample.pending);
    scope.measured("events", "bytes", sample.bytes);
    scope.measured("execution", "count", sample.execution);
    scope.rejected("pending_count", sample.refused_pending);
    scope.rejected("aggregate_bytes", sample.refused_bytes);
    scope.rejected("encoding", sample.refused_encoding);
    scope.rejected("json_work", sample.refused_json_work);

    let sample = &snapshot.northward_event_queue;
    let mut scope = metrics.observed(
        GlobalQuotaResource::NorthwardEventQueue,
        sample.accepting,
        sample.sampled_at,
    );
    scope.usage("mailbox", "count", sample.limit, sample.used, None);
    scope.rejected("queue_drain", sample.refused_drain);

    let sample = &snapshot.northward_app_configuration;
    let mut scope = metrics.observed(
        GlobalQuotaResource::NorthwardAppConfiguration,
        sample.accepting,
        sample.sampled_at,
    );
    scope.measured("publication", "count", sample.pending);
    scope.rejected("publication_count", sample.refused_pending);
    scope.rejected("payload", sample.refused_payload);

    let sample = &snapshot.southward_retained_state;
    let mut scope = metrics.observed(
        GlobalQuotaResource::SouthwardRetainedState,
        sample.accepting,
        sample.sampled_at,
    );
    scope.measured("retained", "bytes", sample.retained);
    scope.usage(
        "staging",
        "bytes",
        sample.staging_limit_bytes,
        sample.staging_used_bytes,
        None,
    );
    scope.rejected("gateway_reservation", sample.refused_gateway_reservations);
    scope.rejected("channel_reservation", sample.refused_channel_reservations);

    if let Some(sample) = &snapshot.southward_configuration {
        let mut scope = metrics.observed(
            GlobalQuotaResource::SouthwardConfiguration,
            sample.accepting,
            sample.sampled_at,
        );
        scope.measured("publication", "count", sample.pending);
        scope.measured("publication", "bytes", sample.bytes);
        scope.rejected("publication_count", sample.refused_pending);
        scope.rejected("aggregate_bytes", sample.refused_bytes);
        scope.rejected("payload", sample.refused_payload);
    } else {
        metrics.unavailable(GlobalQuotaResource::SouthwardConfiguration);
    }

    let sample = &snapshot.southward_materials;
    let mut scope = metrics.observed(
        GlobalQuotaResource::SouthwardMaterials,
        sample.accepting,
        sample.sampled_at,
    );
    scope.measured("compile_and_verify", "count", sample.compilations);
    scope.measured("materials", "bytes", sample.bytes);
    scope.rejected("compile_slots", sample.refused_compilation);
    scope.rejected("verify_slots", sample.refused_verification);
    scope.rejected("aggregate_bytes", sample.refused_bytes);

    if let Some(sample) = &snapshot.ethernet_capture {
        let mut scope = metrics.observed(
            GlobalQuotaResource::EthernetCapture,
            sample.accepting,
            sample.sampled_at,
        );
        scope.measured("interfaces", "count", sample.interfaces);
        scope.measured("capture_and_runtime", "bytes", sample.bytes);
        scope.rejected("occupied_interface", sample.refused_occupied_interface);
        scope.rejected("interface_count", sample.refused_interface_count);
        scope.rejected("capture_bytes", sample.refused_capture_bytes);
        scope.rejected("runtime_bytes", sample.refused_runtime_bytes);
    } else {
        metrics.unavailable(GlobalQuotaResource::EthernetCapture);
    }

    let sample = &snapshot.control_admission;
    let mut scope = metrics.observed(
        GlobalQuotaResource::ControlAdmission,
        sample.accepting,
        sample.sampled_at,
    );
    scope.measured("preflight", "count", sample.preflight);
    scope.measured("preflight", "bytes", sample.preflight_bytes);
    scope.measured("execution", "count", sample.pending);
    scope.measured("execution", "bytes", sample.bytes);
    scope.rejected("preflight_count", sample.refused_preflight_count);
    scope.rejected("preflight_bytes", sample.refused_preflight_bytes);
    scope.rejected("execution_count", sample.refused_execution_count);
    scope.rejected("execution_bytes", sample.refused_execution_bytes);

    if let Some(sample) = &snapshot.native_libraries {
        let mut scope = metrics.observed(
            GlobalQuotaResource::NativeLibraries,
            sample.accepting,
            sample.sampled_at,
        );
        scope.measured("images", "count", sample.images);
        scope.measured("artifact_files", "bytes", sample.bytes);
        scope.measured("load_and_probe", "count", sample.loads);
        scope.rejected("image_count", sample.refused_count);
        scope.rejected("aggregate_file_bytes", sample.refused_total_bytes);
        scope.rejected("single_file_bytes", sample.refused_image_bytes);
        scope.rejected("load_slots", sample.refused_loads);
    } else {
        metrics.unavailable(GlobalQuotaResource::NativeLibraries);
    }

    if let Some(sample) = &snapshot.engineering_admission {
        let mut scope = metrics.observed(
            GlobalQuotaResource::EngineeringAdmission,
            sample.accepting,
            sample.sampled_at,
        );
        scope.measured("jobs", "count", sample.jobs);
        scope.measured("cache", "count", sample.cached_models);
        scope.measured("model_pool", "bytes", sample.model_bytes);
        scope.rejected("job_slots", sample.refused_jobs);
        scope.rejected("model_pool_bytes", sample.refused_model_pool);
        scope.rejected("model_envelope_bytes", sample.refused_model_envelope);
        let mut assets = metrics.observed(
            GlobalQuotaResource::EngineeringAssets,
            sample.asset_store_available,
            sample.sampled_at,
        );
        assets.installed_limit("bytes_per_input", "bytes", sample.max_input_bytes);
        if let Some(count) = sample.stored_assets {
            assets.measured("catalog_entries", "count", count);
        } else {
            assets.installed_limit("catalog_entries", "count", sample.max_assets);
        }
        if let Some(bytes) = sample.stored_asset_bytes {
            assets.measured("catalog_original_bytes", "bytes", bytes);
        } else {
            assets.installed_limit("catalog_original_bytes", "bytes", sample.max_asset_bytes);
        }
        assets.rejected("file_size", sample.refused_asset_file_size);
        assets.rejected("catalog_count", sample.refused_asset_count);
        assets.rejected("catalog_bytes", sample.refused_asset_bytes);
        let mut browse = metrics.observed(
            GlobalQuotaResource::EngineeringBrowse,
            sample.accepting,
            sample.sampled_at,
        );
        browse.installed_limit("items_per_page", "count", sample.max_preview_page);
        browse.installed_limit("bytes_per_page", "bytes", sample.max_browse_bytes);
        browse.measured("page_output", "bytes", sample.page_output_bytes);
        browse.rejected("page_items", sample.refused_page_items);
        browse.rejected("page_output_bytes", sample.refused_page_output_bytes);
        let mut comparison = metrics.observed(
            GlobalQuotaResource::EngineeringComparison,
            sample.accepting,
            sample.sampled_at,
        );
        comparison.installed_limit("descriptors_per_job", "count", sample.max_comparison_items);
        comparison.installed_limit("scratch_per_job", "bytes", sample.max_comparison_bytes);
        comparison.installed_limit("work_per_job", "work", sample.max_comparison_work);
        comparison.rejected(
            "comparison_descriptors",
            sample.refused_comparison_descriptors,
        );
        comparison.rejected("comparison_scratch", sample.refused_comparison_scratch);
        comparison.rejected("comparison_work", sample.refused_comparison_work);
        let mut mapping = metrics.observed(
            GlobalQuotaResource::EngineeringMapping,
            sample.accepting,
            sample.sampled_at,
        );
        mapping.installed_limit("items_per_mapping", "count", sample.max_mapping_points);
        mapping.installed_limit("bytes_per_operation", "bytes", sample.max_mapping_bytes);
        mapping.measured("mapping_output", "bytes", sample.mapping_output_bytes);
        mapping.measured(
            "publication_snapshot",
            "bytes",
            sample.publication_snapshot_bytes,
        );
        mapping.rejected("mapping_items", sample.refused_mapping_items);
        mapping.rejected("mapping_output_bytes", sample.refused_mapping_output);
        mapping.rejected(
            "publication_snapshot_bytes",
            sample.refused_publication_snapshot,
        );
        let mut source = metrics.observed(
            GlobalQuotaResource::EngineeringSource,
            sample.accepting,
            sample.sampled_at,
        );
        source.installed_limit("work_per_job", "work", sample.max_source_work);
        source.installed_limit("scratch_per_job", "bytes", sample.max_source_bytes);
        source.rejected("nsd_semantic_work", sample.refused_nsd_source_work);
    } else {
        metrics.unavailable(GlobalQuotaResource::EngineeringAdmission);
        metrics.unavailable(GlobalQuotaResource::EngineeringAssets);
        metrics.unavailable(GlobalQuotaResource::EngineeringBrowse);
        metrics.unavailable(GlobalQuotaResource::EngineeringComparison);
        metrics.unavailable(GlobalQuotaResource::EngineeringMapping);
        metrics.unavailable(GlobalQuotaResource::EngineeringSource);
    }

    let sample = &snapshot.engineering_validator;
    let mut scope = metrics.observed(
        GlobalQuotaResource::EngineeringValidator,
        sample.validator_ready,
        sample.sampled_at,
    );
    scope.installed_limit("request_timeout", "ms", sample.request_timeout_ms);
    scope.installed_limit("validator_timeout", "ms", sample.validator_timeout_ms);
    scope.installed_limit("diagnostic_bytes", "bytes", sample.max_diagnostic_bytes);
    scope.installed_limit("heap_bytes", "bytes", sample.validator_heap_bytes);
    #[cfg(target_os = "linux")]
    scope.installed_limit(
        "address_space_bytes",
        "bytes",
        sample.validator_address_space_bytes,
    );
    scope.rejected("validator_heap", sample.refused_validator_heap);
    scope.rejected(
        "validator_native_memory",
        sample.refused_validator_native_memory,
    );
    scope.rejected(
        "validator_diagnostics",
        sample.refused_validator_diagnostics,
    );
    scope.rejected("validator_deadline", sample.refused_validator_deadlines);

    let sample = &snapshot.engineering_publication;
    let mut scope = metrics.observed(
        GlobalQuotaResource::EngineeringPublication,
        sample.accepting,
        sample
            .storage
            .as_ref()
            .map_or(sample.sampled_at, |storage| storage.sampled_at),
    );
    if let Some(storage) = &sample.storage {
        scope.usage(
            "retained_revisions",
            "count",
            sample.max_publications,
            storage.used_count,
            None,
        );
        scope.usage(
            "logical_publication_charge",
            "bytes",
            sample.max_publication_bytes,
            storage.used_bytes,
            None,
        );
    } else {
        scope.installed_limit("retained_revisions", "count", sample.max_publications);
        scope.installed_limit(
            "logical_publication_charge",
            "bytes",
            sample.max_publication_bytes,
        );
    }
    scope.rejected("publication_count", sample.refused_publication_count);
    scope.rejected("publication_bytes", sample.refused_publication_bytes);

    let sample = &snapshot.auth_admission;
    let mut scope = metrics.observed(
        GlobalQuotaResource::AuthAdmission,
        sample.accepting,
        sample.sampled_at,
    );
    scope.measured("requests", "count", sample.requests);
    scope.measured("password_workers", "count", sample.crypto);
    scope.rejected("request_slots", sample.refused_requests);
    scope.rejected("crypto_wait_deadline", sample.refused_crypto_waits);

    if let Some(sample) = &snapshot.http_ingress {
        let mut scope = metrics.observed(
            GlobalQuotaResource::HttpIngress,
            sample.accepting,
            sample.sampled_at,
        );
        scope.measured("requests", "count", sample.requests);
        scope.measured("native_work", "count", sample.native_work);
        scope.installed_limit("management_json", "bytes", sample.management_json_bytes);
        scope.installed_limit(
            "management_json_deadline",
            "milliseconds",
            sample.json_body_timeout_ms,
        );
        scope.rejected("request_slots", sample.refused_request_slots);
        scope.rejected("arrival_backing", sample.refused_arrival_backing);
        scope.rejected("native_slots", sample.refused_native_slots);
        scope.rejected("json_body_bytes", sample.refused_json_bytes);
        scope.rejected("json_deadline", sample.refused_json_deadline);
        scope.rejected("json_capacity", sample.refused_json_capacity);
    } else {
        metrics.unavailable(GlobalQuotaResource::HttpIngress);
    }

    if let Some(sample) = &snapshot.login_admission {
        let mut scope = metrics.observed(
            GlobalQuotaResource::LoginAdmission,
            sample.accepting,
            sample.sampled_at,
        );
        scope.measured("account_slots", "count", sample.accounts);
        scope.usage(
            "global_bucket",
            "count",
            sample.global_token_capacity,
            QuotaAmount(
                sample
                    .global_token_capacity
                    .0
                    .saturating_sub(sample.global_tokens_available.0),
            ),
            None,
        );
        scope.installed_limit("global_refill", "milliseconds", sample.global_refill_ms);
        scope.installed_limit("account_bucket", "count", sample.account_token_capacity);
        scope.installed_limit("account_refill", "milliseconds", sample.account_refill_ms);
        scope.rejected("global_tokens", sample.refused_global_tokens);
        scope.rejected("account_tokens", sample.refused_account_tokens);
        scope.rejected("account_slots", sample.refused_account_slots);
    } else {
        metrics.unavailable(GlobalQuotaResource::LoginAdmission);
    }

    let sample = &snapshot.session_admission;
    let mut scope = metrics.observed(
        GlobalQuotaResource::SessionAdmission,
        sample.accepting,
        sample.sampled_at,
    );
    if let Some(observed) = &sample.active_sessions {
        scope.measured("persisted_sessions", "count", observed.usage);
    } else {
        scope.installed_limit("persisted_sessions", "count", sample.max_sessions);
    }
    if let Some(leases) = sample.session_leases {
        scope.measured("session_leases", "count", leases);
    } else {
        scope.installed_limit("session_leases", "count", sample.max_sessions);
    }
    scope.installed_limit("sessions_per_user", "count", sample.max_sessions_per_user);
    scope.rejected("total_slots", sample.refused_total_slots);
    scope.rejected("user_slots", sample.refused_user_slots);
    scope.rejected("lease_slots", sample.refused_lease_slots);
    scope.rejected("lease_backing", sample.refused_lease_backing);

    if let Some(sample) = &snapshot.authorization_policy {
        let mut scope = metrics.observed(
            GlobalQuotaResource::AuthorizationPolicy,
            sample.accepting,
            sample.sampled_at,
        );
        scope.measured("graph_entries", "count", sample.entries);
        scope.measured("graph_input_bytes", "bytes", sample.input_bytes);
        scope.rejected("mutation_input", sample.refused_input);
        scope.rejected("graph_write", sample.refused_graph_write);
        scope.rejected("graph_load", sample.refused_graph_load);
    } else {
        metrics.unavailable(GlobalQuotaResource::AuthorizationPolicy);
    }

    if let Some(sample) = &snapshot.websocket_admission {
        let mut scope = metrics.observed(
            GlobalQuotaResource::WebSocketAdmission,
            sample.accepting,
            sample.sampled_at,
        );
        if let Some(tickets) = sample.tickets {
            scope.measured("tickets", "count", tickets);
        } else {
            scope.installed_limit("tickets", "count", sample.max_tickets);
        }
        scope.measured("connections", "count", sample.connections);
        scope.installed_limit(
            "tickets_per_session",
            "count",
            sample.max_tickets_per_session,
        );
        scope.installed_limit(
            "connections_per_session",
            "count",
            sample.max_connections_per_session,
        );
        scope.installed_limit("ticket_ttl", "milliseconds", sample.ticket_ttl_ms);
        scope.rejected("total_tickets", sample.refused_total_tickets);
        scope.rejected("session_tickets", sample.refused_session_tickets);
        scope.rejected("total_connections", sample.refused_total_connections);
        scope.rejected("session_connections", sample.refused_session_connections);
    } else {
        metrics.unavailable(GlobalQuotaResource::WebSocketAdmission);
    }

    if let Some(sample) = &snapshot.websocket_traffic {
        let mut scope = metrics.observed(
            GlobalQuotaResource::WebSocketTraffic,
            sample.accepting,
            sample.sampled_at,
        );
        scope.measured("awaiting_ack", "count", sample.active_acknowledgements);
        for (dimension, unit, limit, peak) in [
            (
                "message_window",
                "count",
                sample.messages_per_second,
                sample.peak_messages_per_second,
            ),
            (
                "subscriptions",
                "count",
                sample.max_subscriptions,
                sample.peak_subscriptions,
            ),
            (
                "snapshot_entries",
                "count",
                sample.max_snapshot_entries,
                sample.peak_snapshot_entries,
            ),
            (
                "encoded_frame",
                "bytes",
                sample.max_frame_bytes,
                sample.peak_encoded_frame_bytes,
            ),
            (
                "encoded_batch",
                "bytes",
                sample.max_batch_bytes,
                sample.peak_encoded_batch_bytes,
            ),
        ] {
            scope.limit_and_observed_peak(dimension, unit, limit, peak);
        }
        scope.installed_limit("ack_deadline", "milliseconds", sample.ack_timeout_ms);
        scope.rejected("message_rate", sample.refused_message_rate);
        scope.rejected("subscriptions", sample.refused_subscriptions);
        scope.rejected("snapshot_entries", sample.refused_snapshot_entries);
        scope.rejected("incoming_frame_bytes", sample.refused_incoming_frames);
        scope.rejected("encoded_frame_bytes", sample.refused_encoded_frames);
        scope.rejected("encoded_batch_bytes", sample.refused_encoded_batches);
        scope.rejected("ack_deadline", sample.refused_ack_deadlines);
        scope.rejected("output_deadline", sample.refused_output_deadlines);
    } else {
        metrics.unavailable(GlobalQuotaResource::WebSocketTraffic);
    }

    if let Some(sample) = &snapshot.web_ui_preparation {
        let mut scope = metrics.observed(
            GlobalQuotaResource::WebUiPreparation,
            sample.accepting,
            sample.sampled_at,
        );
        scope.measured("files", "count", sample.files);
        scope.measured("content", "bytes", sample.content_bytes);
        scope.measured("retained", "bytes", sample.retained_bytes);
        for (dimension, unit, limit, peak) in [
            (
                "asset",
                "bytes",
                sample.max_asset_bytes,
                sample.largest_asset_bytes,
            ),
            (
                "relative_path",
                "bytes",
                sample.max_path_bytes,
                sample.largest_path_bytes,
            ),
            ("path_depth", "depth", sample.max_depth, sample.deepest_path),
            (
                "preparation_work",
                "bytes",
                sample.max_work_bytes,
                sample.preparation_work_bytes,
            ),
            (
                "preparation_time",
                "milliseconds",
                sample.prepare_timeout_ms,
                sample.preparation_elapsed_ms,
            ),
        ] {
            scope.limit_and_observed_peak(dimension, unit, limit, peak);
        }
        if let Some(bytes) = sample.manifest_bytes {
            scope.limit_and_observed_peak("manifest", "bytes", sample.max_manifest_bytes, bytes);
        } else {
            scope.installed_limit("manifest", "bytes", sample.max_manifest_bytes);
        }
        scope.installed_limit("native_worker", "bytes", sample.native_worker_bytes);
        scope.rejected("response_workspace", sample.refused_retained_reservations);
    } else {
        metrics.unavailable(GlobalQuotaResource::WebUiPreparation);
    }

    if let Some(sample) = &snapshot.web_ui_response {
        let mut scope = metrics.observed(
            GlobalQuotaResource::WebUiResponse,
            sample.accepting,
            sample.sampled_at,
        );
        for (dimension, unit, limit, peak) in [
            (
                "request_path",
                "bytes",
                sample.max_request_path_bytes,
                sample.peak_path_bytes,
            ),
            (
                "conditional_headers",
                "bytes",
                sample.max_conditional_header_bytes,
                sample.peak_conditional_bytes,
            ),
            (
                "range_header",
                "bytes",
                sample.max_range_header_bytes,
                sample.peak_range_header_bytes,
            ),
            ("ranges", "count", sample.max_ranges, sample.peak_ranges),
            (
                "multipart_metadata",
                "bytes",
                sample.max_response_metadata_bytes,
                sample.peak_multipart_metadata_bytes,
            ),
            (
                "assembly_time",
                "milliseconds",
                sample.request_timeout_ms,
                sample.peak_assembly_ms,
            ),
        ] {
            scope.limit_and_observed_peak(dimension, unit, limit, peak);
        }
        scope.rejected("path", sample.refused_path);
        scope.rejected("conditional_headers", sample.refused_conditional_headers);
        scope.rejected("range_header", sample.refused_range_header);
        scope.rejected("ranges", sample.refused_ranges);
        scope.rejected("multipart_metadata", sample.refused_multipart_metadata);
        scope.rejected("deadline", sample.refused_deadline);
    } else {
        metrics.unavailable(GlobalQuotaResource::WebUiResponse);
    }

    if let Some(tls) = &snapshot.web_tls {
        let pem = &tls.pem;
        let mut scope = metrics.observed(
            GlobalQuotaResource::WebTlsPem,
            pem.accepting,
            pem.sampled_at,
        );
        for (name, unit, limit, used, peak) in [
            (
                "encoded",
                "bytes",
                pem.max_encoded_bytes,
                pem.footprint.encoded_bytes,
                pem.peak.encoded_bytes,
            ),
            (
                "der_block",
                "bytes",
                pem.max_der_block_bytes,
                pem.footprint.der_block_bytes,
                pem.peak.der_block_bytes,
            ),
            (
                "der_total",
                "bytes",
                pem.max_der_total_bytes,
                pem.footprint.der_total_bytes,
                pem.peak.der_total_bytes,
            ),
            (
                "certificates",
                "count",
                pem.max_certificates,
                pem.footprint.certificates,
                pem.peak.certificates,
            ),
        ] {
            scope.usage(name, unit, limit, used, Some(peak));
        }
        scope.rejected("encoded", pem.refused_encoded);
        scope.rejected("decoded", pem.refused_decoded);
        scope.rejected("block_policy", pem.refused_block_policy);

        let work = &tls.work;
        let mut scope = metrics.observed(
            GlobalQuotaResource::WebTlsWork,
            work.accepting,
            work.sampled_at,
        );
        scope.measured("work_backing", "bytes", work.work_backing);
        scope.measured("retained_backing", "bytes", work.retained_backing);
        scope.installed_limit("worker_reservation", "bytes", work.max_work_bytes);
        scope.installed_limit("identity_reservation", "bytes", work.identity_bytes);
        scope.installed_limit("signer_reservation", "bytes", work.signer_bytes);
        scope.installed_limit(
            "effective_signer_reservation",
            "bytes",
            work.effective_signer_bytes,
        );
        scope.rejected("work_backing", work.refused_work);
        scope.rejected("identity_backing", work.refused_identity);
        scope.rejected("signer_backing", work.refused_signer);
    } else {
        metrics.unavailable(GlobalQuotaResource::WebTlsPem);
        metrics.unavailable(GlobalQuotaResource::WebTlsWork);
    }

    if let Some(sample) = &snapshot.web_template_transport {
        let mut scope = metrics.observed(
            GlobalQuotaResource::WebTemplateTransport,
            sample.accepting,
            sample.sampled_at,
        );
        scope.measured("jobs", "count", sample.jobs);
        scope.installed_limit("job_reservation", "bytes", sample.capacity_bytes);
        scope.installed_limit("lifetime", "milliseconds", sample.timeout_ms);
        scope.limit_and_observed_peak(
            "encoded_output",
            "bytes",
            sample.max_export_bytes,
            sample.peak_export_bytes,
        );
        scope.limit_and_observed_peak(
            "encoded_input",
            "bytes",
            sample.max_upload_bytes,
            sample.peak_upload_bytes,
        );
        scope.rejected("jobs", sample.refused_jobs);
        scope.rejected("reservation", sample.refused_reservations);
        scope.rejected("deadline", sample.refused_deadline);
        scope.rejected("encoded_output", sample.refused_export_bytes);
        scope.rejected("encoded_input", sample.refused_upload_bytes);
    } else {
        metrics.unavailable(GlobalQuotaResource::WebTemplateTransport);
    }

    if let Some(sample) = &snapshot.web_template_workbook {
        let mut scope = metrics.observed(
            GlobalQuotaResource::WebTemplateWorkbook,
            sample.accepting,
            sample.sampled_at,
        );
        for field in sample.limits {
            let unit = match field.key.unit() {
                QuotaUnit::Count => "count",
                QuotaUnit::Bytes => "bytes",
                QuotaUnit::Depth => "depth",
                QuotaUnit::Milliseconds => "milliseconds",
                QuotaUnit::Ratio => "ratio",
                QuotaUnit::Work => "work",
            };
            let observed = match field.key {
                WebTemplateWorkbookQuotaKey::MaxFileBytes if sample.peak_uploaded_bytes.0 != 0 => {
                    Some(sample.peak_uploaded_bytes)
                }
                WebTemplateWorkbookQuotaKey::MaxRows => sample.peak_parsed_data_row,
                _ => None,
            };
            if let Some(peak) = observed {
                scope.limit_and_observed_peak(field.key.as_str(), unit, field.limit, peak);
            } else {
                scope.installed_limit(field.key.as_str(), unit, field.limit);
            }
        }
        scope.rejected("encoded_input", sample.refused_upload_bytes);
        scope.rejected("decoder_resource", sample.refused_workbook_resources);
    } else {
        metrics.unavailable(GlobalQuotaResource::WebTemplateWorkbook);
    }

    let sample = &snapshot.capability_admission;
    let mut scope = metrics.observed(
        GlobalQuotaResource::CapabilityAdmission,
        sample.accepting,
        sample.sampled_at,
    );
    scope.measured("observations", "count", sample.observations);
    scope.measured("backing", "bytes", sample.backing);
    scope.rejected("envelope", sample.refused_envelope);
    scope.rejected("slots", sample.refused_slots);
    scope.rejected("backing", sample.refused_backing);
    scope.rejected("response", sample.refused_response);

    const MANAGEMENT: &str = "quota_management";
    if let Some(management) = &snapshot.quota_management {
        let sample = &management.ingress;
        let mut scope = metrics.observed_named(MANAGEMENT, sample.accepting, sample.sampled_at);
        scope.measured("requests", "count", sample.requests);
        scope.measured("native_work", "count", sample.native_work);
        scope.measured("backing", "bytes", management.backing);
        scope.rejected("request_slots", sample.refused_request_slots);
        scope.rejected("arrival_backing", sample.refused_arrival_backing);
        scope.rejected("native_slots", sample.refused_native_slots);
        scope.rejected("source_backing", management.refused_source_backing);
        scope.rejected("json_bytes", sample.refused_json_bytes);
        scope.rejected("json_deadline", sample.refused_json_deadline);
        scope.rejected("json_capacity", sample.refused_json_capacity);
    } else {
        metrics.unavailable_named(MANAGEMENT);
    }

    [
        metrics.available,
        metrics.accepting,
        metrics.sample_age,
        metrics.limit,
        metrics.used,
        metrics.peak,
        metrics.refusals,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::prometheus::Error as PrometheusError;
    use prometheus::TextEncoder;

    #[test]
    fn unavailable_and_unobserved_dimensions_are_absent_from_capacity_series(
    ) -> Result<(), PrometheusError> {
        let mut metrics = Families::new();
        metrics.unavailable(GlobalQuotaResource::ExtensionStore);
        let text = TextEncoder::new().encode_to_string(&[metrics.available.clone()])?;
        assert!(text.contains(
            "ng_gateway_resource_quota_sample_available{resource=\"extension_store\"} 0"
        ));
        assert!(metrics.limit.get_metric().is_empty());
        assert!(metrics.used.get_metric().is_empty());
        assert!(metrics.peak.get_metric().is_empty());

        let mut scope =
            metrics.observed(GlobalQuotaResource::NorthwardEventQueue, true, Utc::now());
        scope.usage("mailbox", "count", QuotaAmount(64), QuotaAmount(63), None);
        scope.rejected("queue_drain", QuotaAmount(5));
        assert!(metrics.peak.get_metric().is_empty());
        let text = TextEncoder::new().encode_to_string(&[
            metrics.limit,
            metrics.used,
            metrics.refusals,
        ])?;
        assert!(text
            .lines()
            .any(|line| line.starts_with("ng_gateway_resource_quota_limit{")
                && line.ends_with(" 64")));
        assert!(text.lines().any(
            |line| line.starts_with("ng_gateway_resource_quota_used{") && line.ends_with(" 63")
        ));
        assert!(text.contains("# TYPE ng_gateway_resource_quota_refusals_total counter"));
        assert!(text.lines().any(|line| line
            .starts_with("ng_gateway_resource_quota_refusals_total{")
            && line.ends_with(" 5")));
        Ok(())
    }
}
