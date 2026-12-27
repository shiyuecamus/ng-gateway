//! Foundation obligations, grouped by owner and exact libtest coordinate.
use super::Case;

pub(super) fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/southward/ingress/mod.rs",
    );
    cases.push(Case::new(target, "batch-rejection", "southward::ingress::tests::one_gi_batch_across_two_devices_rejects_all_before_any_current_state", Some("INV01"), &[]));
    cases.push(Case::new(target, "batch-snapshot-atomicity", "southward::ingress::tests::snapshot_readers_cannot_observe_a_batch_between_device_envelopes", Some("INV01"), &[]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/northward/latest_delivery.rs",
    );
    cases.push(Case::new(target, "retired-delivery-ack", "northward::latest_delivery::tests::old_ack_cannot_clear_new_latest_and_one_point_has_one_attempt", Some("INV02"), &[]));
    let target = (
        "ng-gateway-repository",
        "lib",
        "ng-gateway-repository/tests/unit/channel_configuration.rs",
    );
    cases.push(Case::new(target, "late-configuration-completion", "channel_configuration_tests::repeated_advance_and_late_finish_cannot_overwrite_a_new_desire", Some("INV02"), &[]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/southward/ingress/mod.rs",
    );
    cases.push(Case::new(target, "repeated-observation-time", "southward::ingress::tests::repeated_collection_retains_state_clock_and_refreshes_observation_clock", Some("INV03"), &[]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/northward/extension/mod.rs",
    );
    cases.push(Case::new(target, "queued-and-started-sql-retirement", "northward::extension::tests::deadline_expires_queued_work_but_shutdown_retains_started_sql_until_join", Some("INV04"), &[]));
    let target = (
        "ng-gateway-repository",
        "lib",
        "ng-gateway-repository/tests/unit/control_operation/native.rs",
    );
    cases.push(Case::new(target, "native-sql-argument-retirement", "control_operation::native::native_tests::audit_argument_receipt_survives_waiter_abort_until_native_reset_and_join", Some("INV04"), &[]));
    let target = (
        "ng-gateway-runtime",
        "lib",
        "ng-gateway-runtime/tests/unit/admission/native.rs",
    );
    cases.push(Case::new(target, "native-thread-retirement", "admission::native::tests::cancelled_supervisor_preserves_completion_until_actual_native_and_tls_join", Some("INV04"), &[]));
    let target = (
        "ng-gateway-repository",
        "control_operation",
        "ng-gateway-repository/tests/control_operation/physical_authority.rs",
    );
    cases.push(Case::new(target, "physical-claim-transaction", "physical_authority::complete_multi_target_claims_roll_back_together_and_unknown_holds_the_union", Some("INV05"), &[]));
    let target = (
        "ng-gateway-repository",
        "control_operation",
        "ng-gateway-repository/tests/control_operation/operator_cancellation.rs",
    );
    cases.push(Case::new(
        target,
        "control-cancellation-race",
        "operator_cancellation::writer_race_between_cancel_and_operate_never_authorizes_both",
        Some("INV05"),
        &[],
    ));
    let target = (
        "ng-gateway-repository",
        "control_operation",
        "ng-gateway-repository/tests/control_operation/completion_evidence.rs",
    );
    cases.push(Case::new(target, "control-late-completion", "completion_evidence::late_completion_does_not_resolve_unknown_and_canonical_replay_is_idempotent", Some("INV05"), &[]));
    let target = (
        "ng-gateway-repository",
        "lib",
        "ng-gateway-repository/tests/unit/resource_alarm/app_queue.rs",
    );
    cases.push(Case::new(target, "alarm-transaction-retry", "resource_alarm::app_queue::tests::failed_page_commit_preserves_previous_pages_and_retries_the_same_sweep", Some("INV06"), &[]));
    let target = (
        "ng-gateway-app",
        "lib",
        "ng-gateway-app/tests/unit/process.rs",
    );
    cases.push(Case::new(target, "startup-constructor-retirement", "application::process::tests::cancellation_retains_constructor_until_real_exit_and_preserves_late_error", Some("INV09"), &[]));
    let target = (
        "ng-gateway-app",
        "lib",
        "ng-gateway-app/tests/unit/shutdown.rs",
    );
    cases.push(Case::new(target, "shutdown-original-deadline", "application::shutdown::tests::cancelled_shutdown_does_not_renew_its_deadline_or_close_the_journal_early", Some("INV09"), &[]));
    let target = (
        "ng-gateway-repository",
        "lib",
        "ng-gateway-repository/tests/unit/writer.rs",
    );
    cases.push(Case::new(
        target,
        "extension-writer-original-deadline",
        "writer::tests::queued_extension_write_expires_without_late_mutation",
        Some("INV04"),
        &[],
    ));
    let target = (
        "ng-gateway-repository",
        "lib",
        "ng-gateway-repository/tests/unit/driver_artifact.rs",
    );
    cases.push(Case::new(target, "driver-removal-refuses-unresolved-alias", "driver_artifact_tests::artifact_mutation_freezes_through_an_unresolved_alias_on_another_driver", Some("INV05"), &[]));
    cases.push(Case::new(
        target,
        "driver-removal-keeps-channel-references",
        "driver_artifact_tests::driver_deletion_cannot_orphan_an_existing_or_later_channel",
        Some("INV02"),
        &[],
    ));
    let target = (
        "ng-gateway-xtask",
        "retired_commands",
        "ng-gateway-xtask/tests/retired_commands.rs",
    );
    cases.push(Case::new(
        target,
        "retired-architecture-commands",
        "retired_architecture_commands_are_rejected",
        Some("INV11"),
        &[],
    ));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/device/device.rs",
    );
    cases.push(Case::new(target, "topology-clear-parent-scope-and-owner", "api::boot::device::receiving_tests::clear_targets_keep_parent_scope_order_and_request_credit", Some("INV07"), &[]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/action/action/mod.rs",
    );
    cases.push(Case::new(
        target,
        "action-clear-device-and-owner",
        "api::boot::action::receiving_tests::clear_preserves_device_scope",
        Some("INV07"),
        &[],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/configuration/mod.rs",
    );
    cases.push(Case::new(
        target,
        "workbook-import-rollback-and-reopen",
        "configuration::tests::workbook_import_rolls_back_and_reopens",
        Some("INV01"),
        &[],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/control/mod.rs",
    );
    cases.push(Case::new(
        target,
        "control-stale-guard",
        "control::tests::live_registry_stale_drop_keeps_current_registration",
        Some("INV02"),
        &[],
    ));
    cases.push(Case::new(
        target,
        "control-registry-preserves-occupancy",
        "control::tests::live_registry_failure_keeps_occupied_owner_and_fences_send",
        Some("INV05"),
        &[],
    ));
    cases.push(Case::new(
        target,
        "control-registry-closes-admission",
        "control::tests::live_registry_fault_closes_admission_and_status",
        Some("INV15"),
        &[],
    ));
    let target = (
        "ng-gateway-models",
        "lib",
        "ng-gateway-models/src/control/runtime.rs",
    );
    cases.push(Case::new(
        target,
        "control-generation-and-poison",
        "control::runtime::tests::generation_exhaustion_and_poison_withdraw_admission",
        Some("INV15"),
        &[],
    ));
    let target = (
        "ng-gateway-repository",
        "control_operation",
        "ng-gateway-repository/tests/control_operation.rs",
    );
    cases.push(Case::new(
        target,
        "control-recovery-occupancy",
        "crash_recovery_cancels_only_never_sent_work_and_preserves_unknown_occupancy",
        Some("INV05"),
        &[],
    ));
    let target = (
        "ng-gateway-repository",
        "control_operation",
        "ng-gateway-repository/tests/control_operation/completion_evidence.rs",
    );
    cases.push(Case::new(target, "control-recovery-completion-budget", "completion_evidence::restart_keeps_one_finite_completion_reservation_without_manufacturing_evidence", Some("INV07"), &[]));
    cases.push(Case::new(target, "control-reconciled-late-completion", "completion_evidence::manual_resolution_before_late_completion_retains_history_and_reserved_capacity", Some("INV05"), &[]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/control/mod.rs",
    );
    cases.push(Case::new(
        target,
        "control-recovery-failure-fences-execution",
        "control::tests::failed_restart_recovery_keeps_control_execution_fenced",
        Some("INV15"),
        &[],
    ));
    let target = (
        "ng-gateway-runtime",
        "bytes_backing",
        "ng-gateway-runtime/tests/bytes_backing.rs",
    );
    cases.push(Case::new(
        target,
        "mutable-replacement-denies-before-copy",
        "growth_refuses_before_copy_and_recovers_after_the_old_alias_is_released",
        Some("INV08"),
        &[],
    ));
    cases.push(Case::new(
        target,
        "old-and-new-byte-backings-are-charged",
        "admitted_replacement_holds_both_backings_until_their_last_consumers",
        Some("INV08"),
        &[],
    ));
    let target = (
        "ng-gateway-sdk",
        "collection_output",
        "ng-gateway-sdk/tests/collection_output.rs",
    );
    cases.push(Case::new(
        target,
        "collection-binary-aliases-share-one-backing",
        "shared_binary_compacts_once_before_aliasing_and_scalar_views_release_unused_material",
        Some("INV08"),
        &[],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/northward/bus.rs",
    );
    cases.push(Case::new(target, "northward-owned-sender-replacement", "northward::bus::tests::physical_resize_reopens_original_queue_on_expiry_then_joins_and_replaces_it", Some("INV10"), &[]));
    let target = (
        "ng-gateway-native",
        "plugin_identity_gate",
        "ng-gateway-native/tests/plugin_identity_gate.rs",
    );
    cases.push(Case::new(
        target,
        "native-images-refused-before-metadata",
        "probes_reject_before_calling_any_metadata_or_initialization",
        Some("INV15"),
        &[],
    ));
    let target = (
        "ng-gateway-app",
        "lib",
        "ng-gateway-app/tests/unit/process.rs",
    );
    cases.push(Case::new(
        target,
        "application-single-installation",
        "application::process::tests::single_installed_application",
        Some("INV09"),
        &[],
    ));
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams.rs",
    );
    cases.push(Case::new(
        target,
        "startup-partial-activation-rollback",
        "real_partial_gateway_activation_retires_before_failed_ui_start_returns",
        Some("INV09"),
        &[],
    ));
    cases.push(Case::new(
        target,
        "startup-original-deadline",
        "real_original_startup_deadline_never_publishes_ready",
        Some("INV09"),
        &[],
    ));
    let target = (
        "ng-gateway-app",
        "lib",
        "ng-gateway-app/tests/unit/shutdown.rs",
    );
    cases.push(Case::new(target, "shutdown-repeated-causes", "application::shutdown::tests::both_original_causes_and_shared_failure_survive_repeated_drain", Some("INV09"), &[]));
    let target = (
        "ng-gateway-runtime",
        "lib",
        "ng-gateway-runtime/tests/unit/admission/native.rs",
    );
    cases.push(Case::new(
        target,
        "native-closed-worker-slot-replacement",
        "admission::native::tests::replacement_waits_for_the_supervisor_after_native_join",
        Some("INV07"),
        &[],
    ));
    cases.push(Case::new(target, "native-cancelled-supervisor-keeps-join", "admission::native::tests::cancelled_supervisor_does_not_reopen_capacity_during_blocking_join", Some("INV04"), &[]));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/tls/crypto.rs",
    );
    cases.push(Case::new(target, "web-tls-managed-der-owning-reload", "tls::crypto::crypto_tests::managed_bootstrap_and_reload_keep_exact_committed_authority_and_leaf", Some("INV12"), &[]));
    let target = (
        "ng-proto-iec104",
        "frame",
        "ng-gateway-protocols/iec104/tests/frame.rs",
    );
    cases.push(Case::new(
        target,
        "iec104-kernel-independent-apci-vectors",
        "independent_information_supervisory_and_all_unnumbered_vectors",
        Some("INV13"),
        &[],
    ));
    cases.push(Case::new(
        target,
        "iec104-kernel-malformed-apci-refused",
        "malformed_control_and_payload_are_precise_failures",
        Some("INV13"),
        &[],
    ));
    let target = (
        "ng-gateway-repository",
        "app_configuration",
        "ng-gateway-repository/tests/app_configuration.rs",
    );
    cases.push(Case::new(
        target,
        "app-delete-rollback-cause",
        "app_delete_retains_both_sqlite_causes_and_retires_the_failed_checkout",
        Some("INV14"),
        &[],
    ));
    let target = (
        "ng-gateway-common",
        "lib",
        "ng-gateway-common/src/log/driver.rs",
    );
    cases.push(Case::new(
        target,
        "native-driver-log-queue-refusal-and-recovery",
        "log::driver::tests::refusal_keeps_queued_credit",
        Some("INV07"),
        &[],
    ));
    let target = (
        "ng-gateway-common",
        "lib",
        "ng-gateway-common/src/log/plugin.rs",
    );
    cases.push(Case::new(
        target,
        "native-plugin-log-queue-refusal-and-recovery",
        "log::plugin::tests::refusal_keeps_queued_credit",
        Some("INV07"),
        &[],
    ));
    let target = (
        "ng-gateway-common",
        "lib",
        "ng-gateway-common/src/log/queue.rs",
    );
    cases.push(Case::new(
        target,
        "native-log-queue-replacement-peak",
        "log::queue::tests::growth_preserves_fifo",
        Some("INV08"),
        &[],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/southward/ingress/mod.rs",
    );
    cases.push(Case::new(target, "observation-queue-held-credit", "southward::ingress::tests::observation_gap_follows_its_accepted_prefix_and_held_frames_consume_capacity", Some("INV07"), &[]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/southward/ingress/collection_publication.rs",
    );
    cases.push(Case::new(
        target,
        "observation-queue-byte-limit",
        "southward::ingress::tests::collection_publication::handoff_byte_limit",
        Some("INV07"),
        &[],
    ));
    cases.push(Case::new(
        target,
        "observation-queue-retirement",
        "southward::ingress::tests::collection_publication::handoff_retirement",
        Some("INV04"),
        &[],
    ));
    cases.push(Case::new(
        target,
        "verification-first-qualified",
        "southward::ingress::tests::collection_publication::verification_retains_only_the_first_and_first_good_after_the_boundary",
        Some("INV07"),
        &[],
    ));
    cases.push(Case::new(
        target,
        "verification-burst-and-isolated-samples",
        "southward::ingress::tests::collection_publication::verification_packs_distinct_commits_and_detaches_sparse_pages_without_waiting",
        Some("INV07"),
        &[],
    ));
    cases.push(Case::new(
        target,
        "verification-evidence-overload",
        "southward::ingress::tests::collection_publication::verification_drops_a_full_tail_or_a_byte_refusal_without_refusing_production",
        Some("INV07"),
        &[],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/commissioning_mailbox.rs",
    );
    cases.push(Case::new(
        target,
        "command-mailbox-retirement",
        "commissioning::mailbox::tests::occupied_command_rejects_and_late_sender_retains_queue",
        Some("INV04"),
        &[],
    ));
    cases.push(Case::new(
        target,
        "confirmation-mailbox-drain",
        "commissioning::mailbox::tests::outstanding_confirmation_drain_owns_bytes_through_final_consumer",
        Some("INV04"),
        &[],
    ));
    cases.push(Case::new(
        target,
        "commissioning-mailbox-admission",
        "commissioning::mailbox::tests::exhausted_mailbox_rejects_before_queue_or_partial_lease_can_escape",
        Some("INV07"),
        &[],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/southward/state/slots.rs",
    );
    cases.push(Case::new(target, "state-activation-rollback", "southward::state::slots::tests::atomic_batch_activation_rolls_back_completely_on_store_failure", Some("INV09"), &[]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/southward/ingress/mod.rs",
    );
    cases.push(Case::new(target, "southward-retirement-owns-closure", "southward::ingress::tests::process_shutdown_deadline_expiry_retains_the_actual_unclosed_owner", Some("INV09"), &[]));
    cases.push(Case::new(target, "southward-shutdown-original-deadline", "southward::ingress::tests::process_shutdown_uses_original_deadline_for_installed_and_quarantined_owners", Some("INV09"), &[]));
    let target = (
        "ng-gateway-sdk",
        "delivery_policy",
        "ng-gateway-sdk/tests/delivery_policy.rs",
    );
    cases.push(Case::new(
        target,
        "delivery-policy-canonical-roundtrip",
        "reply_defaults_extend_stored_policy_without_reducing_ordinary_delivery_capacity",
        None,
        &[],
    ));
    cases.push(Case::new(
        target,
        "delivery-policy-rejects-retired-input",
        "obsolete_wire_policies_are_rejected",
        None,
        &[],
    ));
    cases
}
