//! Delivery obligations, grouped by owner and exact libtest coordinate.
use super::Case;

pub(super) fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/northward/router.rs",
    );
    cases.push(Case::new(target, "", "northward::router::tests::compiled_table_pre_merges_priorities_and_exposes_borrowed_target_slices", None, &["compiled-routing-and-batch"]));
    cases.push(Case::new(target, "", "northward::router::tests::route_generations_advance_monotonically_across_update_remove_and_clear", None, &["compiled-routing-and-batch"]));
    cases.push(Case::new(
        target,
        "",
        "northward::router::tests::scoped_metadata_revisions_follow_exact_app_membership",
        None,
        &["compiled-routing-and-batch"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/northward/latest_delivery.rs",
    );
    cases.push(Case::new(target, "", "northward::latest_delivery::tests::canonical_batch_shares_point_entries_across_multiple_sinks_without_cloning", None, &["compiled-routing-and-batch"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/northward/native_runtime_scope.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "northward::runtime_api::tests::native_lookups_recheck_original_app_scope",
        None,
        &["compiled-routing-and-batch"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/northward/subscription_sync.rs",
    );
    cases.push(Case::new(target, "", "northward::subscription_sync::tests::changed_sync_ids_refuse_full_capacity_and_preserve_exact_differences", None, &["compiled-routing-and-batch"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/northward/router.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "northward::router::tests::captured_route_cannot_admit_after_withdrawal_or_replacement",
        None,
        &["compiled-routing-and-batch"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/northward/latest_delivery.rs",
    );
    cases.push(Case::new(target, "", "northward::latest_delivery::tests::group_fair_scheduling_prevents_large_device_from_starving_small_device", None, &["latest-delivery-fair-retry"]));
    cases.push(Case::new(target, "", "northward::latest_delivery::tests::retry_timer_index_replaces_existing_entry_and_visits_only_due_points", None, &["latest-delivery-fair-retry"]));
    cases.push(Case::new(target, "", "northward::latest_delivery::tests::scope_revocation_prunes_pending_retry_and_repair_and_fences_in_flight_acks", None, &["latest-delivery-fair-retry"]));
    cases.push(Case::new(target, "", "northward::latest_delivery::tests::lifecycle_confirmation_is_a_barrier_for_snapshot_submission", None, &["latest-delivery-fair-retry"]));
    cases.push(Case::new(target, "", "northward::latest_delivery::tests::reconnect_replays_full_latest_and_discards_old_receipts", None, &["latest-delivery-fair-retry"]));
    cases.push(Case::new(target, "", "northward::latest_delivery::tests::permanent_failure_blocks_new_values_until_session_replay", None, &["latest-delivery-fair-retry"]));
    cases.push(Case::new(target, "", "northward::latest_delivery::tests::retired_session_ack_and_permanent_failure_leave_the_replayed_revision_in_flight", None, &["latest-delivery-fair-retry"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/northward/actor/tests/mod.rs",
    );
    cases.push(Case::new(target, "", "northward::actor::tests::actor_stamps_real_fencing_generations_and_rejects_late_old_session_ack", None, &["latest-delivery-fair-retry"]));
    cases.push(Case::new(target, "", "northward::actor::tests::healthy_sink_continues_unblocked_while_degraded_sink_retries_and_revokes_independently", None, &["latest-delivery-fair-retry"]));
    cases.push(Case::new(
        target,
        "",
        "northward::actor::tests::northward_reconnect_reannounces_device_before_full_snapshot",
        None,
        &["latest-delivery-fair-retry"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/northward/latest_delivery.rs",
    );
    cases.push(Case::new(target, "", "northward::latest_delivery::tests::device_repair_survives_backpressure_incremental_admission_and_overflow", None, &["latest-delivery-fair-retry"]));
    cases.push(Case::new(target, "", "northward::latest_delivery::tests::confirmed_source_backed_points_make_room_and_reconnect_reconciles_the_source", None, &["latest-delivery-fair-retry"]));
    cases.push(Case::new(
        target,
        "",
        "northward::latest_delivery::tests::unsent_batch_subdivision",
        None,
        &["latest-delivery-fair-retry"],
    ));
    let target = (
        "ng-gateway-sdk",
        "lib",
        "ng-gateway-sdk/src/ffi/northward_binary.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "ffi::northward_binary::tests::borrowed_view_and_owned_serialize_byte_for_byte_identically",
        None,
        &["d2-borrowed-view-and-codec"],
    ));
    cases.push(Case::new(target, "", "ffi::northward_binary::tests::d2_borrowed_view_vs_owned_materialization_1000_samples_evidence", None, &["d2-borrowed-view-and-codec"]));
    let target = (
        "ng-gateway-sdk",
        "lib",
        "ng-gateway-sdk/src/delivery/mod.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "delivery::tests::admission_is_not_confirmation_and_owner_loss_is_failure",
        None,
        &["d2-borrowed-view-and-codec"],
    ));
    cases.push(Case::new(
        target,
        "",
        "delivery::tests::received_delivery_credit_retires_with_the_last_payload_owner",
        None,
        &["d2-borrowed-view-and-codec"],
    ));
    let target = (
        "ng-gateway-northward-codec",
        "lib",
        "ng-gateway-northward-codec/tests/unit/codec/uplink_writer.rs",
    );
    cases.push(Case::new(target, "", "codec::uplink_writer_tests::all_four_formats_obey_exact_and_one_byte_short_output_ceilings", None, &["d2-borrowed-view-and-codec"]));
    cases.push(Case::new(target, "", "codec::uplink_writer_tests::kv_and_rows_keep_samples_borrowed_through_the_receiving_writer", None, &["d2-borrowed-view-and-codec"]));
    let target = (
        "ng-gateway-northward-codec",
        "lib",
        "ng-gateway-northward-codec/src/payload/mod.rs",
    );
    cases.push(Case::new(target, "", "payload::sample_mapping_tests::ast_dependency_pruning_and_conservative_fallback_match_full_evaluation_exactly", None, &["d2-borrowed-view-and-codec"]));
    cases.push(Case::new(target, "", "payload::sample_mapping_tests::mapped_json_preserves_wide_integer_type_and_exact_value_in_canonical_samples", None, &["d2-borrowed-view-and-codec"]));
    cases.push(Case::new(target, "", "payload::sample_mapping_tests::custom_mapping_cannot_replace_canonical_attribute_scope_or_quality", None, &["d2-borrowed-view-and-codec"]));
    let target = (
        "ng-gateway-northward-codec",
        "lib",
        "ng-gateway-northward-codec/tests/unit/template.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "template::tests::exact_utf8_byte_limit_and_missing_optional_fields",
        None,
        &["d2-borrowed-view-and-codec"],
    ));
    let target = (
        "ng-gateway-northward-codec",
        "lib",
        "ng-gateway-northward-codec/src/payload/mod.rs",
    );
    cases.push(Case::new(target, "", "payload::sample_mapping_tests::mapped_sample_fields_match_canonical_json_types_and_float_precision", None, &["d2-borrowed-view-and-codec"]));
    let target = (
        "ng-plugin-kafka",
        "lib",
        "ng-gateway-northward/kafka/tests/unit/handle.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "handle::tests::disabled_uplink_excludes_events_before_queue_and_native_admission",
        None,
        &["four-northward-plugins"],
    ));
    cases.push(Case::new(
        target,
        "",
        "handle::tests::original_domain_reserves_both_backings_before_mailbox_admission",
        None,
        &["four-northward-plugins"],
    ));
    cases.push(Case::new(
        target,
        "",
        "handle::tests::original_attempt_revocation_refuses_before_cpu_encoding",
        None,
        &["four-northward-plugins"],
    ));
    let target = (
        "ng-plugin-pulsar",
        "lib",
        "ng-gateway-northward/pulsar/src/payload.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "payload::tests::encoded_capacity_shrinks_to_actual_backing_and_retires_with_last_owner",
        None,
        &["four-northward-plugins"],
    ));
    cases.push(Case::new(
        target,
        "",
        "payload::tests::original_capacity_refuses_recovers_and_size_error_keeps_backing_owned",
        None,
        &["four-northward-plugins"],
    ));
    let target = (
        "ng-plugin-pulsar",
        "lib",
        "ng-gateway-northward/pulsar/tests/unit/handle.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "handle::tests::disabled_routes_complete_as_not_applicable_with_closed_native_queue",
        None,
        &["four-northward-plugins"],
    ));
    let target = (
        "ng-plugin-thingsboard",
        "lib",
        "ng-gateway-northward/thingsboard/src/payload/mod.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "payload::tests::canonical_samples_keep_wide_type_and_decimal_value_in_thingsboard_json",
        None,
        &["four-northward-plugins"],
    ));
    cases.push(Case::new(
        target,
        "",
        "payload::tests::telemetry_accepts_exact_json_limits_and_refuses_one_byte_short",
        None,
        &["four-northward-plugins"],
    ));
    let target = (
        "ng-plugin-opcua-server",
        "lib",
        "ng-gateway-northward/opcua-server/src/connector/mod.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "connector::tests::from_init_delegates_allocation_budget_to_original_host_domain",
        None,
        &["four-northward-plugins"],
    ));
    let target = (
        "ng-plugin-opcua-server",
        "lib",
        "ng-gateway-northward/opcua-server/src/codec.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "codec::tests::quality_and_staleness_reach_the_address_space_value",
        None,
        &["four-northward-plugins"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/southward/state/snapshot.rs",
    );
    cases.push(Case::new(target, "", "southward::state::snapshot::tests::multi_version_delta_v10_v11a_v12b_and_snapshot_fallback", None, &["ws-observation-and-auth-projection"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/auth/policy.rs",
    );
    cases.push(Case::new(target, "", "auth::policy::tests::effective_projection_shares_across_roles_and_isolates_policy_generation_or_revocation", None, &["ws-observation-and-auth-projection"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/auth.rs",
    );
    cases.push(Case::new(target, "", "auth::tests::permission_removal_cancels_registered_control_and_password_change_cancels_all_sessions", None, &["ws-observation-and-auth-projection"]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/src/api/boot/ws/shared_cache.rs",
    );
    cases.push(Case::new(target, "", "api::boot::ws::shared_cache::tests::shared_body_cache_shares_across_128_subscribers_and_reclaims_on_policy_or_idle", None, &["ws-observation-and-auth-projection"]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/src/api/boot/ws/monitor.rs",
    );
    cases.push(Case::new(target, "", "api::boot::ws::monitor::tests::shared_monitor_body_matches_contract_and_encodes_detached_immutable_state", None, &["ws-observation-and-auth-projection"]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/src/api/boot/ws/shared_cache.rs",
    );
    cases.push(Case::new(target, "", "api::boot::ws::shared_cache::tests::concurrent_cold_readers_encode_once_and_quota_failure_can_retry", None, &["ws-observation-and-auth-projection"]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/src/api/boot/ws/common.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "api::boot::ws::common::tests::pending_transport_drops_revoked_frame_before_enqueue",
        None,
        &["ws-observation-and-auth-projection"],
    ));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/src/api/boot/ws/shared_cache.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "api::boot::ws::shared_cache::tests::cache_quota_reclaims",
        None,
        &["ws-observation-and-auth-projection"],
    ));
    let target = (
        "ng-gateway-contracts",
        "lib",
        "ng-gateway-contracts/src/management/monitor.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "management::monitor::tests::monitor_matches_wire",
        None,
        &["ws-contract-and-ui-fencing"],
    ));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/src/api/boot/ws/common.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "api::boot::ws::common::tests::encoded_frame_limit_reports_its_exact_writer_error",
        None,
        &["ws-contract-and-ui-fencing"],
    ));
    let target = (
        "ng-gateway-native",
        "lib",
        "ng-gateway-native/tests/unit/operation_reception.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "operation::reception_cases::drop_fences_retained_completion",
        None,
        &["ws-contract-and-ui-fencing"],
    ));
    cases
}
