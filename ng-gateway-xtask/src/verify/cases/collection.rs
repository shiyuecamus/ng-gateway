//! Collection obligations, grouped by owner and exact libtest coordinate.
use super::Case;

pub(super) fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/collection_planner.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "collection::tests::steady_state_ticks_compile_once_and_reuse_cached_plan",
        None,
        &["compiled-collection"],
    ));
    cases.push(Case::new(
        target,
        "",
        "collection::tests::unknown_capabilities_invalidate_cached_plan_and_release_budget",
        None,
        &["compiled-collection"],
    ));
    cases.push(Case::new(
        target,
        "",
        "collection::tests::invalidation_axes_recompile_while_inflight_retains_old_plan_and_lease",
        None,
        &["compiled-collection"],
    ));
    cases.push(Case::new(target, "", "collection::tests::real_collector_compiles_once_in_steady_state_and_recompiles_on_capability_change", None, &["compiled-collection"]));
    let target = (
        "ng-driver-modbus",
        "lib",
        "ng-gateway-southward/modbus/tests/unit/handle/collection.rs",
    );
    cases.push(Case::new(target, "", "handle::collection_tests::modbus_config_max_batch_registers_change_changes_capabilities_and_rebatches_plan", None, &["compiled-collection"]));
    let target = (
        "ng-driver-s7",
        "lib",
        "ng-gateway-southward/s7/tests/unit/connection/control.rs",
    );
    cases.push(Case::new(target, "", "connection::control_tests::session_capabilities_publish_negotiated_setup_and_clear_on_disconnect", None, &["compiled-collection"]));
    let target = (
        "ng-driver-opcua",
        "lib",
        "ng-gateway-southward/opcua/tests/unit/handle/control/mod.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "handle::control_tests::session_capabilities_track_attach_chunk_reduction_and_detach",
        None,
        &["compiled-collection"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/collection_planner.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "collection::tests::changed_key_can_replace_a_plan_when_only_one_fits",
        None,
        &["compiled-collection"],
    ));
    let target = (
        "ng-gateway-sdk",
        "collection_output",
        "ng-gateway-sdk/tests/collection_output.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "passive_coverage",
        None,
        &["compiled-collection"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/collection_planner.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "collection::tests::retry_respects_plan_identity",
        None,
        &["compiled-collection"],
    ));
    let target = ("ng-gateway-models", "lib", "ng-gateway-models/src/key.rs");
    cases.push(Case::new(
        target,
        "",
        "key::tests::keys_have_compact_eight_byte_layout",
        None,
        &["dense-state-and-cow"],
    ));
    let target = (
        "ng-gateway-models",
        "lib",
        "ng-gateway-models/src/snapshot.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "snapshot::tests::semantic_bits_ignore_update_kind_only",
        None,
        &["dense-state-and-cow"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/southward/state/slots.rs",
    );
    cases.push(Case::new(target, "", "southward::state::slots::tests::activation_lays_out_scopes_contiguously_and_prevents_aba_on_reincarnation", None, &["dense-state-and-cow"]));
    cases.push(Case::new(
        target,
        "",
        "southward::state::slots::tests::slot_seals_permanently_when_generation_reaches_max",
        None,
        &["dense-state-and-cow"],
    ));
    cases.push(Case::new(target, "", "southward::state::slots::tests::atomic_batch_activation_rolls_back_completely_on_store_failure", None, &["dense-state-and-cow"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/southward/state/pages.rs",
    );
    cases.push(Case::new(target, "", "southward::state::pages::tests::wide_integers_non_finite_floats_and_cold_evidence_round_trip_losslessly", None, &["dense-state-and-cow"]));
    cases.push(Case::new(
        target,
        "",
        "southward::state::pages::tests::small_binary_slice_does_not_pin_large_parent_buffer",
        None,
        &["dense-state-and-cow"],
    ));
    cases.push(Case::new(target, "", "southward::state::pages::tests::negative_and_positive_zero_are_distinct_and_obsolete_origin_is_rejected", None, &["dense-state-and-cow"]));
    cases.push(Case::new(target, "", "southward::state::pages::tests::detached_long_text_and_binary_samples_keep_physical_billing_until_last_holder_drops", None, &["dense-state-and-cow"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/southward/state/directory.rs",
    );
    cases.push(Case::new(target, "", "southward::state::directory::tests::sparse_update_shares_untouched_pages_and_old_reader_accounts_physical_bytes", None, &["dense-state-and-cow"]));
    cases.push(Case::new(
        target,
        "",
        "southward::state::directory::tests::exhausted_budget_fails_closed_without_partial_commit",
        None,
        &["dense-state-and-cow"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/southward/state/snapshot.rs",
    );
    cases.push(Case::new(target, "", "southward::state::snapshot::tests::sparse_device_summary_tree_single_update_stays_o1_up_to_100k_devices", None, &["dense-state-and-cow"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/southward/state/directory.rs",
    );
    cases.push(Case::new(target, "", "southward::state::directory::tests::sparse_delta_inspects_only_the_modified_leaf_in_a_populated_large_device", None, &["dense-state-and-cow"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/southward/ingress/mod.rs",
    );
    cases.push(Case::new(target, "", "southward::ingress::tests::snapshot_readers_cannot_observe_a_batch_between_device_envelopes", None, &["atomic-publication-and-authority"]));
    cases.push(Case::new(target, "", "southward::ingress::tests::baseline_receipt_records_admission_before_a_slow_publication_returns", None, &["atomic-publication-and-authority"]));
    cases.push(Case::new(target, "", "southward::ingress::tests::baseline_waiting_for_publication_gate_expires_without_a_partial_commit", None, &["atomic-publication-and-authority"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/southward/ingress/collection_publication.rs",
    );
    cases.push(Case::new(target, "", "southward::ingress::tests::collection_publication::queued_polling_publication_rechecks_its_deadline_and_cancellation", None, &["atomic-publication-and-authority"]));
    cases.push(Case::new(target, "", "southward::ingress::tests::collection_publication::admitted_pair_can_finish_after_its_deadline_and_cancellation", None, &["atomic-publication-and-authority"]));
    cases.push(Case::new(target, "", "southward::ingress::tests::collection_publication::reader_holding_prior_version_never_blocks_concurrent_publication", None, &["atomic-publication-and-authority"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/southward/ingress/mod.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "southward::ingress::tests::partial_projection_preserves_each_existing_attribute_namespace",
        None,
        &["atomic-publication-and-authority"],
    ));
    cases.push(Case::new(target, "", "southward::ingress::tests::origin_epochs_distinguish_none_from_some_zero_through_ingress_and_state", None, &["atomic-publication-and-authority"]));
    cases.push(Case::new(
        target,
        "",
        "southward::ingress::tests::empty_batch_enforces_deadline_and_cancellation",
        None,
        &["atomic-publication-and-authority"],
    ));
    cases.push(Case::new(target, "", "southward::ingress::tests::changing_only_the_address_revokes_old_frames_and_installs_a_new_generation", None, &["atomic-publication-and-authority"]));
    cases.push(Case::new(target, "", "southward::ingress::tests::activation_replacement_pins_the_old_view_and_fences_its_pending_send", None, &["atomic-publication-and-authority"]));
    cases.push(Case::new(target, "", "southward::ingress::tests::observation_gap_follows_its_accepted_prefix_and_held_frames_consume_capacity", None, &["atomic-publication-and-authority"]));
    cases.push(Case::new(target, "", "southward::ingress::tests::repeated_collection_retains_state_clock_and_refreshes_observation_clock", None, &["atomic-publication-and-authority"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/southward/ingress/collection_publication.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "southward::ingress::tests::collection_publication::handoff_byte_limit",
        None,
        &["atomic-publication-and-authority"],
    ));
    cases.push(Case::new(
        target,
        "",
        "southward::ingress::tests::collection_publication::handoff_retirement",
        None,
        &["atomic-publication-and-authority"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/southward/state/dirty.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "southward::state::dirty::tests::coalesces_duplicate_marks_and_discards_retired_aba_tokens",
        None,
        &["dirty-queue-and-reconciliation"],
    ));
    cases.push(Case::new(target, "", "southward::state::dirty::tests::interleaving_1_consumer_with_old_table_delivers_new_generation_first_token_without_sentinel", None, &["dirty-queue-and-reconciliation"]));
    cases.push(Case::new(target, "", "southward::state::dirty::tests::interleaving_2_recovery_between_overflow_count_and_state_publish_never_loses_wake", None, &["dirty-queue-and-reconciliation"]));
    cases.push(Case::new(target, "", "southward::state::dirty::tests::bounded_ring_overflow_recovers_all_devices_via_cursor_without_dropping_dirty_bits", None, &["dirty-queue-and-reconciliation"]));
    cases.push(Case::new(target, "", "southward::state::dirty::tests::fsm_draining_rearmed_retire_capacity_reclamation_and_sparse_100k_bitmap", None, &["dirty-queue-and-reconciliation"]));
    cases.push(Case::new(target, "", "southward::state::dirty::tests::concurrent_producer_consumer_never_loses_final_write_without_sentinel", None, &["dirty-queue-and-reconciliation"]));
    let target = (
        "ng-driver-modbus",
        "lib",
        "ng-gateway-southward/modbus/tests/unit/handle/collection.rs",
    );
    cases.push(Case::new(target, "", "handle::collection_tests::complete_large_fields_aliases_last_address_and_all_orders_use_each_pdu_once", None, &["ten-drivers-protocol-coverage"]));
    let target = (
        "ng-driver-s7",
        "lib",
        "ng-gateway-southward/s7/tests/unit/connection/control.rs",
    );
    cases.push(Case::new(target, "", "connection::control_tests::queued_cancellation_is_unsent_and_distinct_from_deadline_expiry", None, &["ten-drivers-protocol-coverage"]));
    let target = (
        "ng-driver-opcua",
        "lib",
        "ng-gateway-southward/opcua/tests/unit/handle/collection.rs",
    );
    cases.push(Case::new(target, "", "handle::control_tests::collection::polling_alias_result_retains_credit_through_host_disposition_and_recovers", None, &["ten-drivers-protocol-coverage"]));
    let target = (
        "ng-driver-iec104",
        "lib",
        "ng-gateway-southward/iec104/src/connection/confirmation.rs",
    );
    cases.push(Case::new(target, "", "connection::confirmation::capacity_configuration_tests::configuration_and_native_capacity_admission_are_identical", None, &["ten-drivers-protocol-coverage"]));
    let target = (
        "ng-driver-iec61850",
        "lib",
        "ng-gateway-southward/iec61850/src/goose/clock.rs",
    );
    cases.push(Case::new(target, "", "goose::clock::tests::native_backlog_maps_to_original_arrival_with_a_conservative_error_bound", None, &["ten-drivers-protocol-coverage"]));
    let target = (
        "ng-driver-dnp3",
        "lib",
        "ng-gateway-southward/dnp3/src/handler.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "handler::tests::flags_absent_on_wire_are_not_fabricated",
        None,
        &["ten-drivers-protocol-coverage"],
    ));
    let target = (
        "ng-driver-dlt645",
        "lib",
        "ng-gateway-southward/dlt645/tests/unit/bus.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "bus::tests::logical_read_sends_the_original_version_followup_and_retains_one_value",
        None,
        &["ten-drivers-protocol-coverage"],
    ));
    let target = (
        "ng-driver-cjt188",
        "lib",
        "ng-gateway-southward/cjt188/tests/unit/bus.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "bus::tests::queued_read_expires_without_interleaving_or_getting_a_new_budget",
        None,
        &["ten-drivers-protocol-coverage"],
    ));
    let target = (
        "ng-driver-mc",
        "lib",
        "ng-gateway-southward/mc/tests/unit/control.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "control::tests::actual_sent_uncertainty_dominates_an_unsent_tail",
        None,
        &["ten-drivers-protocol-coverage"],
    ));
    let target = (
        "ng-driver-ethernet-ip",
        "lib",
        "ng-gateway-southward/ethernet-ip/src/control.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "control::tests::invalid_native_targets_and_lossy_scalar_encoding_fail_before_io",
        None,
        &["ten-drivers-protocol-coverage"],
    ));
    let target = (
        "ng-driver-modbus",
        "lib",
        "ng-gateway-southward/modbus/src/planner.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "planner::tests::planning_credit",
        None,
        &["ten-drivers-protocol-coverage"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/northward/latest_delivery.rs",
    );
    cases.push(Case::new(target, "", "northward::latest_delivery::tests::delivery_fencing_tracks_authoritative_generations_and_rejects_stale_completions", None, &["v3-northward-fencing"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/northward/actor/tests/mod.rs",
    );
    cases.push(Case::new(target, "", "northward::actor::tests::actor_stamps_real_fencing_generations_and_rejects_late_old_session_ack", None, &["v3-northward-fencing"]));
    cases
}
