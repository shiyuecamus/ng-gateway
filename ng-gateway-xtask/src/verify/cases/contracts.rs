//! Contracts obligations, grouped by owner and exact libtest coordinate.
use super::Case;
use crate::verify::contracts::{Directional, Format};

impl Case {
    /// Match the actual schema export site. Neither the test ID nor the HTTP
    /// operation name determines a consumer or an environment variable.
    fn wire(
        mut self,
        resource: &'static str,
        module: &'static str,
        variable: &'static str,
        format: Format,
    ) -> Self {
        self.directional = Some(Directional {
            resource,
            module,
            variable,
            format,
        });
        self
    }
}

pub(super) fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    let target = (
        "ng-gateway-domain",
        "lib",
        "ng-gateway-domain/src/ports/alarm_commit.rs",
    );
    cases.push(Case::new(target, "alarm-commit-original-identity", "ports::alarm_commit::tests::unknown_alarm_commit_retains_identity_and_fences_partial_facts", None, &[]));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/lifecycle.rs",
    );
    cases.push(Case::new(target, "lifecycle-directional-roots", "management::lifecycle::tests::prior_run_identity_and_forwarding_evidence_keep_full_precision", None, &["CT007", "CT008"]).wire("lifecycle","lifecycle","NG_GATEWAY_LIFECYCLE_STATUS_SCHEMA_OUTPUT",Format::Application));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/configuration/mod.rs",
    );
    cases.push(Case::new(
        target,
        "topology-update-nullable-sqlite",
        "configuration::tests::topology_updates_commit_nullable_changes_and_keep_device_status",
        None,
        &["CT003"],
    ));
    cases.push(Case::new(target, "channel-update-explicit-period-sqlite", "configuration::tests::complete_channel_update_clears_polling_period_when_switching_to_reports", None, &["CT003"]));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/channel.rs",
    );
    cases.push(
        Case::new(
            target,
            "channel-detail-directional-roots",
            "management::channel::tests::channel_detail_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "channel-detail",
            "channel",
            "NG_GATEWAY_CHANNEL_DETAIL_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "channel-list-directional-roots",
            "management::channel::tests::channel_list_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "channel-list",
            "channel",
            "NG_GATEWAY_CHANNEL_LIST_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "channel-create-directional-roots",
            "management::channel::tests::channel_create_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "channel-create",
            "channel",
            "NG_GATEWAY_CHANNEL_CREATE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "channel-update-directional-roots",
            "management::channel::tests::channel_update_schema_and_wire_match",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "channel-update",
            "channel",
            "NG_GATEWAY_CHANNEL_UPDATE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/device.rs",
    );
    cases.push(
        Case::new(
            target,
            "device-update-directional-roots",
            "management::device::tests::device_update_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "device-update",
            "device",
            "NG_GATEWAY_DEVICE_UPDATE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/point.rs",
    );
    cases.push(
        Case::new(
            target,
            "point-update-directional-roots",
            "management::point::tests::point_update_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "point-update",
            "point",
            "NG_GATEWAY_POINT_UPDATE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/src/response/error.rs",
    );
    cases.push(Case::new(target, "http-error-wire", "response::error::tests::admitted_error_wire_preserves_status_headers_escaping_and_body_alias_lifetime", None, &["CT006"]));
    cases.push(Case::new(target, "native-network-admission-wire", "response::error::tests::native_network_admission_preserves_io_cause_and_admitted_http_response", None, &["CT005", "CT006"]));
    let target = (
        "ng-gateway-repository",
        "app_configuration",
        "ng-gateway-repository/tests/app_configuration.rs",
    );
    cases.push(Case::new(
        target,
        "app-delete-rollback-cause",
        "app_delete_retains_both_sqlite_causes_and_retires_the_failed_checkout",
        None,
        &["CT005"],
    ));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/src/response/error.rs",
    );
    cases.push(Case::new(
        target,
        "app-delete-rollback-wire",
        "response::error::tests::rollback_renders_internal_error",
        None,
        &["CT005", "CT006"],
    ));
    let target = (
        "ng-gateway-repository",
        "captured_declarations",
        "ng-gateway-repository/tests/captured_declarations.rs",
    );
    cases.push(Case::new(
        target,
        "engineering-catalog-provenance-source",
        "invalid_catalog_provenance_preserves_the_original_decode_error",
        None,
        &["CT005"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/engineering/native_compilation.rs",
    );
    cases.push(Case::new(target, "engineering-catalog-trigger-source", "engineering::service::native_compilation_tests::native_asset_insert_failure_removes_orphan_and_recovers_original_admission", None, &["CT005"]));
    let target = (
        "ng-gateway-domain",
        "lib",
        "ng-gateway-domain/tests/unit/domain/control/decimal.rs",
    );
    cases.push(Case::new(target, "wide-revision-decimals", "domain::control::decimal_tests::revision_wire_preserves_exact_required_and_optional_decimal_values", None, &["CT008"]));
    let target = (
        "ng-gateway-sdk",
        "delivery_policy",
        "ng-gateway-sdk/tests/delivery_policy.rs",
    );
    cases.push(Case::new(
        target,
        "delivery-policy-rejects-retired-input",
        "obsolete_wire_policies_are_rejected",
        None,
        &[],
    ));
    let target = (
        "ng-gateway-sdk",
        "nsd_identity_contract",
        "ng-gateway-sdk/tests/nsd_identity_contract.rs",
    );
    cases.push(Case::new(
        target,
        "engineering-namespace-identity",
        "role_identity_wire_contract_rejects_namespace_substitution_and_implicit_roles",
        None,
        &[],
    ));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/control/authority_route.rs",
    );
    cases.push(Case::new(target, "control-null-and-optional-fields", "api::boot::control::authority_route_tests::route_complete_optional_and_null_wire_survive_output_quota_and_last_alias", None, &["CT008"]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/control/read.rs",
    );
    cases.push(Case::new(target, "control-retained-decimal-response", "api::boot::control::read_tests::retained_details_decimal_wire_and_last_alias_survive_output_refusal_and_recovery", None, &["CT008"]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/control/list/mod.rs",
    );
    cases.push(Case::new(target, "sqlite-http-error-categories", "api::boot::control::list_tests::actual_sqlite_diagnostics_keep_original_500_and_422_wire_categories", None, &["CT006"]));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/control_history.rs",
    );
    cases.push(
        Case::new(
            target,
            "control-history-directional-roots",
            "management::control_history::tests::control_history_page_schema_and_wire_match",
            None,
            &["CT002", "CT007", "CT008"],
        )
        .wire(
            "control-history",
            "control_history",
            "NG_GATEWAY_CONTROL_HISTORY_PAGE_SCHEMA_OUTPUT",
            Format::Page,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/control/wire.rs",
    );
    cases.push(
        Case::new(
            target,
            "control-detail-directional-roots",
            "management::control::wire::control_detail_schema_and_wire_match",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "control-detail",
            "control",
            "NG_GATEWAY_CONTROL_DETAIL_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "control-cancel-directional-roots",
            "management::control::wire::control_cancel_schema_and_wire_match",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "control-cancel",
            "control",
            "NG_GATEWAY_CONTROL_CANCEL_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "control-reconcile-directional-roots",
            "management::control::wire::control_reconcile_schema_and_wire_match",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "control-reconcile",
            "control",
            "NG_GATEWAY_CONTROL_RECONCILE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/monitor.rs",
    );
    cases.push(
        Case::new(
            target,
            "ws-monitor-directional-roots",
            "management::monitor::tests::monitor_matches_wire",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "ws-monitor",
            "monitor",
            "NG_GATEWAY_MONITOR_STREAM_SCHEMA_OUTPUT",
            Format::Shared,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/metrics/mod.rs",
    );
    cases.push(
        Case::new(
            target,
            "ws-metrics-directional-roots",
            "management::metrics::tests::metrics_matches_wire",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "ws-metrics",
            "metrics",
            "NG_GATEWAY_METRICS_STREAM_SCHEMA_OUTPUT",
            Format::Shared,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/network/wire.rs",
    );
    cases.push(
        Case::new(
            target,
            "network-directional-roots",
            "management::network::wire::network_matches_wire",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "network",
            "network",
            "NG_GATEWAY_NETWORK_CONFIGURATION_SCHEMA_OUTPUT",
            Format::Shared,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/engineering/publication/tests/mod.rs",
    );
    cases.push(
        Case::new(
            target,
            "engineering-mapping-directional-roots",
            "management::engineering::publication::tests::mapping_matches_wire",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "engineering-mapping",
            "engineering::publication",
            "NG_GATEWAY_ENGINEERING_MAPPING_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "engineering-publication-directional-roots",
            "management::engineering::publication::tests::publication_matches_wire",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "engineering-publication",
            "engineering::publication",
            "NG_GATEWAY_ENGINEERING_PUBLICATION_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "engineering-publish-directional-roots",
            "management::engineering::publication::tests::publish_matches_wire",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "engineering-publish",
            "engineering::publication",
            "NG_GATEWAY_ENGINEERING_PUBLISH_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "engineering-contract-directional-roots",
            "management::engineering::publication::tests::current_contract_matches_wire",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "engineering-contract",
            "engineering::publication",
            "NG_GATEWAY_ENGINEERING_CONTRACT_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/engineering/comparison/wire.rs",
    );
    cases.push(
        Case::new(
            target,
            "engineering-compare-directional-roots",
            "management::engineering::comparison::wire::compare_matches_wire",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "engineering-compare",
            "engineering::comparison",
            "NG_GATEWAY_ENGINEERING_COMPARE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/engineering/browse/wire.rs",
    );
    cases.push(
        Case::new(
            target,
            "engineering-browse-directional-roots",
            "management::engineering::browse::wire::browse_matches_wire",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "engineering-browse",
            "engineering::browse",
            "NG_GATEWAY_ENGINEERING_BROWSE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/engineering/source_wire.rs",
    );
    cases.push(
        Case::new(
            target,
            "engineering-capture-directional-roots",
            "management::engineering::source_wire::capture_matches_wire",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "engineering-capture",
            "engineering",
            "NG_GATEWAY_ENGINEERING_CAPTURE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "engineering-commit-directional-roots",
            "management::engineering::source_wire::commit_matches_wire",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "engineering-commit",
            "engineering",
            "NG_GATEWAY_ENGINEERING_COMMIT_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "engineering-preview-directional-roots",
            "management::engineering::source_wire::preview_matches_wire",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "engineering-preview",
            "engineering",
            "NG_GATEWAY_ENGINEERING_PREVIEW_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/certificate.rs",
    );
    cases.push(
        Case::new(
            target,
            "certificate-directional-roots",
            "management::certificate::tests::preview_matches_wire",
            None,
            &["CT007"],
        )
        .wire(
            "certificate",
            "certificate",
            "NG_GATEWAY_CERTIFICATE_PREVIEW_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/src/api/boot/certificate/mod.rs",
    );
    cases.push(Case::new(target, "certificate-borrowed-wire", "api::boot::certificate::tests::borrowed_preview_matches_owned_name_and_san_representations", None, &["CT007"]));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/system_logs.rs",
    );
    cases.push(
        Case::new(
            target,
            "system-logs-directional-roots",
            "management::system_logs::tests::file_list_matches_wire",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "system-logs",
            "system_logs",
            "NG_GATEWAY_SYSTEM_LOGS_LIST_SCHEMA_OUTPUT",
            Format::Logging,
        ),
    );
    cases.push(
        Case::new(
            target,
            "system-log-cleanup-directional-roots",
            "management::system_logs::tests::cleanup_matches_wire",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "system-log-cleanup",
            "system_logs",
            "NG_GATEWAY_SYSTEM_LOGS_CLEANUP_SCHEMA_OUTPUT",
            Format::Logging,
        ),
    );
    cases.push(
        Case::new(
            target,
            "system-log-download-directional-roots",
            "management::system_logs::tests::download_matches_wire",
            None,
            &["CT007"],
        )
        .wire(
            "system-log-download",
            "system_logs",
            "NG_GATEWAY_SYSTEM_LOGS_DOWNLOAD_SCHEMA_OUTPUT",
            Format::Binary,
        ),
    );
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/system/log_download.rs",
    );
    cases.push(Case::new(target, "system-log-download-archive", "api::boot::system::log_download_tests::original_log_api_preserves_zip_values_order_utf8_and_recovers_after_refusal_and_disconnect", None, &["CT007"]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/control/list/mod.rs",
    );
    cases.push(Case::new(target, "control-history-receiving", "api::boot::control::list_tests::actual_sqlite_page_refuses_recovers_and_keeps_last_body_alias", None, &["CT002", "CT006", "CT008"]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/control/submit_response.rs",
    );
    cases.push(Case::new(target, "control-operation-response", "api::boot::control::submit_response_tests::submit_preserves_other_mappings_and_complete_operation_wire", None, &["CT006"]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/action/action/mod.rs",
    );
    cases.push(Case::new(target, "action-sort-order", "api::boot::action::receiving_tests::page_list_and_by_device_preserve_distinct_default_sort_and_all_filters", None, &["CT002"]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/point/point/mod.rs",
    );
    cases.push(Case::new(target, "point-sort-order", "api::boot::point::receiving_tests::sort_whitelist_default_unknown_and_equal_names_preserve_id_tie_order", None, &["CT002"]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/query.rs",
    );
    cases.push(Case::new(
        target,
        "role-page-defaults",
        "extractors::ingress_tests::query_tests::role_page_contract_accepts_omitted_window",
        None,
        &["CT002"],
    ));
    cases.push(Case::new(
        target,
        "role-page-bounds",
        "extractors::ingress_tests::query_tests::role_page_contract_rejects_oversized_window",
        None,
        &["CT002"],
    ));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/user/user_role/mod.rs",
    );
    cases.push(Case::new(target, "role-page-sqlite-projection", "api::boot::user::receiving_tests::pages_keep_like_status_inclusive_naive_time_encoding_and_original_created_desc", None, &["CT002"]));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/role.rs",
    );
    cases.push(
        Case::new(
            target,
            "role-page-directional-roots",
            "management::role::tests::role_page_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "role",
            "role",
            "NG_GATEWAY_ROLE_PAGE_SCHEMA_OUTPUT",
            Format::Page,
        ),
    );
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams.rs",
    );
    cases.push(Case::new(
        target,
        "role-page-actual-gateway",
        "real_gateway_role_page_enforces_window_and_projects_sqlite_rows",
        None,
        &["CT002"],
    ));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/user.rs",
    );
    cases.push(
        Case::new(
            target,
            "user-page-directional-roots",
            "management::user::tests::user_page_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "user",
            "user",
            "NG_GATEWAY_USER_PAGE_SCHEMA_OUTPUT",
            Format::Page,
        ),
    );
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams.rs",
    );
    cases.push(Case::new(
        target,
        "user-page-actual-gateway",
        "real_gateway_user_page_keeps_filtered_identity_and_decimal_count",
        None,
        &["CT001", "CT002", "CT008"],
    ));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/app_sub.rs",
    );
    cases.push(
        Case::new(
            target,
            "app-sub-page-directional-roots",
            "management::app_sub::tests::app_sub_page_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "app-sub",
            "app_sub",
            "NG_GATEWAY_APP_SUB_PAGE_SCHEMA_OUTPUT",
            Format::Page,
        ),
    );
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/app_sub/app_sub/mod.rs",
    );
    cases.push(Case::new(target, "app-sub-page-sqlite-projection", "api::boot::app_sub::receiving_tests::page_list_exact_app_filter_order_and_bounds_match_original", None, &["CT002"]));
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams.rs",
    );
    cases.push(Case::new(
        target,
        "app-sub-write-missing-actual-gateway",
        "missing_subscription_resources_are_rejected_before_commit",
        None,
        &["CT006"],
    ));
    cases.push(Case::new(
        target,
        "app-sub-page-actual-gateway",
        "real_gateway_app_sub_page_accepts_exact_scope_and_rejects_inert_filters",
        None,
        &["CT002"],
    ));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/app_sub.rs",
    );
    cases.push(
        Case::new(
            target,
            "app-sub-create-directional-roots",
            "management::app_sub::tests::app_sub_create_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "app-sub-create",
            "app_sub",
            "NG_GATEWAY_APP_SUB_CREATE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "app-sub-patch-directional-roots",
            "management::app_sub::tests::app_sub_update_schema_and_wire_match",
            None,
            &["CT003", "CT007"],
        )
        .wire(
            "app-sub-update",
            "app_sub",
            "NG_GATEWAY_APP_SUB_UPDATE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/app_sub/app_sub/mod.rs",
    );
    cases.push(Case::new(target, "app-sub-patch-native-json", "api::boot::app_sub::receiving_tests::subscription_update_distinguishes_clear_from_omission", None, &["CT003"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/northward/configuration/mod.rs",
    );
    cases.push(Case::new(
        target,
        "app-sub-patch-durable-routing",
        "northward::configuration::tests::cancelled_http_waiter_does_not_detach_app_activation",
        None,
        &["CT003"],
    ));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/point.rs",
    );
    cases.push(
        Case::new(
            target,
            "point-create-directional-roots",
            "management::point::tests::point_create_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "point-create",
            "point",
            "NG_GATEWAY_POINT_CREATE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "point-detail-directional-roots",
            "management::point::tests::point_detail_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "point-detail",
            "point",
            "NG_GATEWAY_POINT_DETAIL_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "point-list-directional-roots",
            "management::point::tests::point_list_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "point-list",
            "point",
            "NG_GATEWAY_POINT_LIST_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "point-page-directional-roots",
            "management::point::tests::point_page_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "point",
            "point",
            "NG_GATEWAY_POINT_PAGE_SCHEMA_OUTPUT",
            Format::Page,
        ),
    );
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/point/point/mod.rs",
    );
    cases.push(Case::new(target, "point-page-sqlite-filters", "api::boot::point::receiving_tests::all_filters_like_wildcards_and_exact_keys_match_original_orm", None, &["CT002"]));
    let target = (
        "ng-gateway-repository",
        "lib",
        "ng-gateway-repository/tests/unit/point_page_snapshot.rs",
    );
    cases.push(Case::new(
        target,
        "point-page-sqlite-read-snapshot",
        "point::page_snapshot::point_page_count_and_rows_share_snapshot_through_pending_writer",
        None,
        &["CT002"],
    ));
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams.rs",
    );
    cases.push(Case::new(
        target,
        "point-page-actual-gateway",
        "real_gateway_point_page_uses_typed_filters_and_wire_window",
        None,
        &["CT002"],
    ));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/device.rs",
    );
    cases.push(
        Case::new(
            target,
            "device-create-directional-roots",
            "management::device::tests::device_create_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "device-create",
            "device",
            "NG_GATEWAY_DEVICE_CREATE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "device-detail-directional-roots",
            "management::device::tests::device_detail_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "device-detail",
            "device",
            "NG_GATEWAY_DEVICE_DETAIL_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/app_sub/installed_reader.rs",
    );
    cases.push(Case::new(target, "device-directory-bounded-sqlite", "api::boot::app_sub::receiving_tests::installed_reader::installed_directory_bounds_names_and_preserves_cursor_order", None, &["CT002"]));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/device_directory.rs",
    );
    cases.push(
        Case::new(
            target,
            "device-directory-directional-roots",
            "management::device_directory::tests::device_directory_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "device-directory",
            "device_directory",
            "NG_GATEWAY_DEVICE_DIRECTORY_BROWSE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/device.rs",
    );
    cases.push(
        Case::new(
            target,
            "device-list-directional-roots",
            "management::device::tests::device_list_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "device-list",
            "device",
            "NG_GATEWAY_DEVICE_LIST_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "device-page-directional-roots",
            "management::device::tests::device_page_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "device",
            "device",
            "NG_GATEWAY_DEVICE_PAGE_SCHEMA_OUTPUT",
            Format::Page,
        ),
    );
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/device/device.rs",
    );
    cases.push(Case::new(target, "device-page-sqlite-filters", "api::boot::device::receiving_tests::sort_whitelist_defaults_ties_and_filters_keep_the_original_sql", None, &["CT002"]));
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams.rs",
    );
    cases.push(Case::new(
        target,
        "device-page-actual-gateway",
        "real_gateway_device_page_uses_exact_channel_and_numbered_window",
        None,
        &["CT002"],
    ));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/driver.rs",
    );
    cases.push(
        Case::new(
            target,
            "driver-page-directional-roots",
            "management::driver::tests::driver_page_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "driver",
            "driver",
            "NG_GATEWAY_DRIVER_PAGE_SCHEMA_OUTPUT",
            Format::Page,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/plugin.rs",
    );
    cases.push(
        Case::new(
            target,
            "plugin-page-directional-roots",
            "management::plugin::tests::plugin_page_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "plugin",
            "plugin",
            "NG_GATEWAY_PLUGIN_PAGE_SCHEMA_OUTPUT",
            Format::Page,
        ),
    );
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/driver/driver/mod.rs",
    );
    cases.push(Case::new(target, "driver-page-sqlite-filters", "api::boot::driver::receiving_tests::page_and_list_preserve_id_order_all_filters_and_wildcards", None, &["CT002"]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/plugin/plugin/mod.rs",
    );
    cases.push(Case::new(target, "plugin-page-sqlite-filters", "api::boot::plugin::receiving_tests::page_and_list_preserve_id_order_all_filters_and_wildcards", None, &["CT002"]));
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams.rs",
    );
    cases.push(Case::new(
        target,
        "artifact-pages-actual-gateway",
        "real_gateway_artifact_pages_keep_enum_grammar_and_numbered_windows",
        None,
        &["CT002"],
    ));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/action.rs",
    );
    cases.push(
        Case::new(
            target,
            "action-create-directional-roots",
            "management::action::tests::action_create_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "action-create",
            "action",
            "NG_GATEWAY_ACTION_CREATE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "action-update-directional-roots",
            "management::action::tests::action_update_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "action-update",
            "action",
            "NG_GATEWAY_ACTION_UPDATE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "action-detail-directional-roots",
            "management::action::tests::action_detail_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "action-detail",
            "action",
            "NG_GATEWAY_ACTION_DETAIL_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "action-list-directional-roots",
            "management::action::tests::action_list_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "action-list",
            "action",
            "NG_GATEWAY_ACTION_LIST_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "action-page-directional-roots",
            "management::action::tests::action_page_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "action",
            "action",
            "NG_GATEWAY_ACTION_PAGE_SCHEMA_OUTPUT",
            Format::Page,
        ),
    );
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams.rs",
    );
    cases.push(Case::new(
        target,
        "action-page-actual-gateway",
        "real_gateway_action_page_uses_exact_device_and_numbered_window",
        None,
        &["CT002"],
    ));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/channel.rs",
    );
    cases.push(
        Case::new(
            target,
            "channel-page-directional-roots",
            "management::channel::tests::channel_page_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "channel",
            "channel",
            "NG_GATEWAY_CHANNEL_PAGE_SCHEMA_OUTPUT",
            Format::Page,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/app.rs",
    );
    cases.push(
        Case::new(
            target,
            "app-page-directional-roots",
            "management::app::tests::app_page_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "app",
            "app",
            "NG_GATEWAY_APP_PAGE_SCHEMA_OUTPUT",
            Format::Page,
        ),
    );
    cases.push(
        Case::new(
            target,
            "app-delete-directional-roots",
            "management::app::tests::app_delete_schema_and_wire_match",
            None,
            &["CT007"],
        )
        .wire(
            "app-delete",
            "app",
            "NG_GATEWAY_APP_DELETE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/tests/unit/management/app_queue_change.rs",
    );
    cases.push(
        Case::new(
            target,
            "app-queue-change-directional-roots",
            "management::app_queue::tests::schema_matches_wire",
            None,
            &["CT007"],
        )
        .wire(
            "app-queue-change",
            "app_queue",
            "NG_GATEWAY_APP_QUEUE_CHANGE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams/app_queue_change.rs",
    );
    cases.push(Case::new(
        target,
        "app-queue-change-actual-gateway",
        "app_queue_change::receipt_survives_restart",
        None,
        &["CT008"],
    ));
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams/quota_journal.rs",
    );
    cases.push(Case::new(
        target,
        "quota-journal-actual-gateway",
        "quota_journal::receipt_survives_gateway_restart",
        None,
        &["CT006"],
    ));
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams/app_deletion.rs",
    );
    cases.push(Case::new(
        target,
        "app-delete-actual-gateway",
        "app_deletion::real_gateway_deletes_only_the_inspected_app_revision",
        None,
        &["CT001", "CT006", "CT008"],
    ));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/channel/channel_page/mod.rs",
    );
    cases.push(Case::new(target, "channel-page-sqlite-filters", "api::boot::channel::receiving_tests::page_filters_sort_ties_empty_pages_and_installed_runtime_projection_are_preserved", None, &["CT002"]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/app/app/mod.rs",
    );
    cases.push(Case::new(target, "app-page-sqlite-filters", "api::boot::app::receiving_tests::filters_native_inclusive_time_fraction_order_and_bounds_match_original_orm", None, &["CT002"]));
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams.rs",
    );
    cases.push(Case::new(
        target,
        "channel-app-pages-actual-gateway",
        "real_gateway_channel_and_app_pages_enforce_window_and_query_authority",
        None,
        &["CT001", "CT002"],
    ));
    let target = (
        "ng-gateway-models",
        "lib",
        "ng-gateway-models/src/sample/mod.rs",
    );
    cases.push(Case::new(
        target,
        "typed-sample-wide-integers",
        "sample::tests::typed_json_round_trip_preserves_wide_integers_and_strings",
        None,
        &["CT008"],
    ));
    let target = (
        "ng-gateway-sdk",
        "wide_integer_codec",
        "ng-gateway-sdk/tests/wide_integer_codec.rs",
    );
    cases.push(Case::new(
        target,
        "wide-integer-driver-codec",
        "int128_identity_is_exact_and_transforms_are_rejected",
        None,
        &["CT008"],
    ));
    let target = (
        "ng-gateway-sdk",
        "lib",
        "ng-gateway-sdk/tests/unit/ingress/scalar.rs",
    );
    cases.push(Case::new(target, "original-scalar-budget", "ingress::scalar::tests::scalar_refusal_recovers_and_into_receiver_never_accepts_equal_but_foreign_budget", None, &[]));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/identity.rs",
    );
    cases.push(
        Case::new(
            target,
            "auth-login-directional-roots",
            "management::identity::tests::login_schema_and_wire_match",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "auth-login",
            "identity",
            "NG_GATEWAY_IDENTITY_LOGIN_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "auth-password-directional-roots",
            "management::identity::tests::password_schema_and_wire_match",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "auth-password",
            "identity",
            "NG_GATEWAY_IDENTITY_PASSWORD_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "auth-ticket-directional-roots",
            "management::identity::tests::ticket_schema_and_wire_match",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "auth-ticket",
            "identity",
            "NG_GATEWAY_IDENTITY_TICKET_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    cases.push(
        Case::new(
            target,
            "auth-profile-directional-roots",
            "management::identity::tests::profile_schema_and_wire_match",
            None,
            &["CT007", "CT008"],
        )
        .wire(
            "auth-profile",
            "identity",
            "NG_GATEWAY_IDENTITY_PROFILE_SCHEMA_OUTPUT",
            Format::Application,
        ),
    );
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams.rs",
    );
    cases.push(Case::new(
        target,
        "auth-identity-actual-gateway",
        "real_identity_routes_keep_positional_requests_and_private_responses",
        None,
        &["CT001", "CT006", "CT008"],
    ));
    cases
}
