//! Lifecycle obligations, grouped by owner and exact libtest coordinate.
use super::Case;

pub(super) fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/southward/ingress/collection_publication.rs",
    );
    cases.push(Case::new(target, "", "southward::ingress::tests::collection_publication::queued_polling_publication_rechecks_its_deadline_and_cancellation", None, &["publication"]));
    cases.push(Case::new(target, "", "southward::ingress::tests::collection_publication::abandoned_attempt_publishes_one_group_of_stale_points", None, &["publication"]));
    cases.push(Case::new(target, "", "southward::ingress::tests::collection_publication::exhausted_revision_retires_authority_without_publishing_a_stale_prefix", None, &["publication"]));
    cases.push(Case::new(target, "", "southward::ingress::tests::collection_publication::retired_session_completion_cannot_stale_new_session_snapshots", None, &["publication"]));
    cases.push(Case::new(target, "", "southward::ingress::tests::collection_publication::admitted_pair_can_finish_after_its_deadline_and_cancellation", None, &["publication"]));
    cases.push(Case::new(target, "", "southward::ingress::tests::collection_publication::reader_holding_prior_version_never_blocks_concurrent_publication", None, &["publication"]));
    let target = (
        "ng-gateway-repository",
        "app_configuration",
        "ng-gateway-repository/tests/app_configuration.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "the_same_app_cannot_commit_two_subscriptions",
        None,
        &["management"],
    ));
    cases.push(Case::new(
        target,
        "",
        "recovery_fences_ambiguous_legacy_subscriptions_without_discarding_them",
        None,
        &["management"],
    ));
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "missing_subscription_resources_are_rejected_before_commit",
        None,
        &["management"],
    ));
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams/app_queue_change.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "app_queue_change::receipt_survives_restart",
        None,
        &["management"],
    ));
    let target = (
        "ng-gateway-repository",
        "lib",
        "ng-gateway-repository/tests/unit/point_page_snapshot.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "point::page_snapshot::point_page_count_and_rows_share_snapshot_through_pending_writer",
        None,
        &["management"],
    ));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/api/boot/import/resource.rs",
    );
    cases.push(Case::new(target, "", "api::boot::import::resource_tests::workbook_cannot_renew_the_original_business_deadline_after_upload", None, &["management"]));
    cases.push(Case::new(target, "", "api::boot::import::resource_tests::aborted_import_waiter_keeps_real_job_slot_and_capacity_until_the_native_join", None, &["management"]));
    let target = (
        "ng-gateway-native",
        "lib",
        "ng-gateway-native/tests/unit/log_retirement.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "plugin_identity::log_retirement::tests::late_poll_fences_peers",
        None,
        &["process-deadline"],
    ));
    let target = (
        "ng-gateway-app",
        "lib",
        "ng-gateway-app/tests/unit/shutdown.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "application::shutdown::tests::cold_roles_after_deadline",
        None,
        &["process-deadline"],
    ));
    cases.push(Case::new(
        target,
        "",
        "application::shutdown::tests::late_file_writer_retirement_keeps_the_original_deadline",
        None,
        &["process-deadline"],
    ));
    let target = (
        "ng-gateway-app",
        "lib",
        "ng-gateway-app/tests/unit/process_deadline.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "application::deadline::tests::confirmed_process_retirement_disarms_the_observer",
        None,
        &["process-deadline"],
    ));
    cases.push(Case::new(
        target,
        "",
        "application::deadline::tests::repeated_stop_and_late_ready_preserve_the_first_deadline",
        None,
        &["process-deadline"],
    ));
    cases.push(Case::new(
        target,
        "",
        "application::deadline::tests::startup_and_retirement_share_the_tighter_live_bound",
        None,
        &["process-deadline"],
    ));
    let target = (
        "ng-gateway-bin",
        "ng-gateway-bin",
        "ng-gateway-bin/tests/unit/exit_deadline.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "exit_deadline::process_exits_while_runtime_drop_waits_for_native_work",
        None,
        &["process-deadline"],
    ));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/tests/unit/worker_readiness.rs",
    );
    cases.push(Case::new(target, "", "middleware::worker_readiness::tests::each_live_service_must_report_real_readiness_before_startup", None, &["http-startup"]));
    cases.push(Case::new(target, "", "middleware::worker_readiness::tests::cancelled_or_expired_startup_does_not_wait_for_a_worker", None, &["http-startup"]));
    let target = (
        "ng-gateway-runtime",
        "cpu_pool",
        "ng-gateway-runtime/tests/cpu_pool.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "a_cancelled_waiter_cannot_release_an_executing_cpu_job",
        None,
        &["cpu-admission"],
    ));
    cases.push(Case::new(
        target,
        "",
        "pool_runs_on_its_configured_native_threads",
        None,
        &["cpu-admission"],
    ));
    let target = (
        "ng-gateway-runtime",
        "lib",
        "ng-gateway-runtime/src/execution.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "execution::tests::sibling_and_nested_allocations_cannot_escape_the_original_process_limit",
        None,
        &["cpu-admission"],
    ));
    let target = (
        "ng-gateway-storage",
        "lib",
        "ng-gateway-storage/src/installation.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "installation::tests::a_competing_process_cannot_acquire_an_owned_installation",
        None,
        &["installation-ownership"],
    ));
    cases.push(Case::new(
        target,
        "",
        "installation::tests::linked_database_and_lock_paths_cannot_redirect_instance_ownership",
        None,
        &["installation-ownership"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/northward/latest_delivery.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "northward::latest_delivery::tests::expired_pruning_roster_preserves_new_unissued_delivery",
        None,
        &["session-retirement"],
    ));
    cases.push(Case::new(target, "", "northward::latest_delivery::tests::retired_session_ack_and_permanent_failure_leave_the_replayed_revision_in_flight", None, &["session-retirement"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/northward/actor/tests/mod.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "northward::actor::tests::session_repair_replays_latest_and_stop_joins_pending_receipts",
        None,
        &["session-retirement"],
    ));
    cases.push(Case::new(
        target,
        "",
        "northward::actor::tests::an_unconfirmed_receipt_keeps_its_owner_after_the_process_cutoff",
        None,
        &["session-retirement"],
    ));
    cases.push(Case::new(target, "", "northward::actor::tests::a_disconnected_destination_retires_without_claiming_pending_state", None, &["session-retirement"]));
    cases.push(Case::new(
        target,
        "",
        "northward::actor::tests::late_old_session_ack_does_not_confirm_a_replayed_snapshot",
        None,
        &["session-retirement"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/northward/actor/tests/reply_capacity.rs",
    );
    cases.push(Case::new(target, "", "northward::actor::tests::reply_capacity_tests::replies_use_additional_tickets_without_crossing_ordinary_lifecycle_order", None, &["session-retirement"]));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/northward/extension/mod.rs",
    );
    cases.push(Case::new(target, "", "northward::extension::tests::deadline_expires_queued_work_but_shutdown_retains_started_sql_until_join", None, &["session-retirement"]));
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams/process_lifecycle.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "process_lifecycle::logging_failure_releases_writer",
        None,
        &["startup-rollback"],
    ));
    cases.push(Case::new(
        target,
        "",
        "process_lifecycle::database_failure_releases_owners",
        None,
        &["startup-rollback"],
    ));
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "real_partial_gateway_activation_retires_before_failed_ui_start_returns",
        None,
        &["startup-rollback"],
    ));
    cases.push(Case::new(
        target,
        "",
        "real_original_startup_deadline_never_publishes_ready",
        None,
        &["startup-rollback"],
    ));
    let target = (
        "ng-gateway-runtime",
        "task_supervision",
        "ng-gateway-runtime/tests/task_supervision.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "reaping_cannot_use_stop_requested_after_a_resident_returned",
        None,
        &["supervision"],
    ));
    cases.push(Case::new(
        target,
        "",
        "resident_can_confirm_a_stop_requested_before_it_returns",
        None,
        &["supervision"],
    ));
    cases.push(Case::new(
        target,
        "",
        "unexpected_resident_return_and_typed_errors_remain_inspectable",
        None,
        &["supervision"],
    ));
    cases.push(Case::new(
        target,
        "",
        "old_generation_failure_and_dropped_waiter_do_not_retire_the_replacement",
        None,
        &["supervision"],
    ));
    cases.push(Case::new(
        target,
        "",
        "repeated_one_shot_jobs_reuse_the_same_single_index_slot",
        None,
        &["supervision"],
    ));
    let target = (
        "ng-gateway-bin",
        "authentication_streams",
        "ng-gateway-bin/tests/authentication_streams/process_lifecycle.rs",
    );
    cases.push(Case::new(target, "", "process_lifecycle::probes_and_notifications_agree_with_the_prior_run_after_clean_stop_and_kill", None, &["watchdog", "forwarding-watermark", "operator-diagnostics"]));
    let target = (
        "ng-gateway-repository",
        "channel_restoration",
        "ng-gateway-repository/tests/channel_restoration.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "pending_startup_revisions_retain_the_installed_budget",
        None,
        &["writer-recovery"],
    ));
    cases.push(Case::new(
        target,
        "",
        "large_channel_restore_checks_work_before_native_validation",
        None,
        &["writer-recovery"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/revocation.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "revocation::tests::queued_revocation_expires_without_committing",
        None,
        &["writer-recovery"],
    ));
    cases.push(Case::new(
        target,
        "",
        "revocation::tests::queued_revocation_cancels_without_committing",
        None,
        &["writer-recovery"],
    ));
    cases.push(Case::new(target, "", "revocation::tests::native_revocation_admission_retains_its_original_sqlite_commit_after_waiter_loss", None, &["writer-recovery"]));
    cases.push(Case::new(
        target,
        "",
        "revocation::tests::lost_revocation_waiter_retains_count_bytes_and_real_commit_owner",
        None,
        &["writer-recovery"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/tests/unit/control/mod.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "control::tests::failed_restart_recovery_keeps_control_execution_fenced",
        None,
        &["writer-recovery"],
    ));
    let target = (
        "ng-gateway-core",
        "lib",
        "ng-gateway-core/src/quota_recovery.rs",
    );
    cases.push(Case::new(target, "", "quota_recovery::tests::boot_reads_exact_committed_event_policy_or_closes_uncommitted_intent", None, &["writer-recovery"]));
    let target = (
        "ng-gateway-repository",
        "lib",
        "ng-gateway-repository/tests/unit/writer.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "writer::tests::departed_waiter_keeps_its_write_and_completion_can_use_reserved_capacity",
        None,
        &["writer-recovery"],
    ));
    cases.push(Case::new(target, "", "writer::tests::failed_commit_without_confirming_receipt_prevents_successor_from_overwriting_evidence", None, &["writer-recovery"]));
    cases.push(Case::new(
        target,
        "",
        "writer::tests::queued_extension_write_expires_without_late_mutation",
        None,
        &["writer-recovery"],
    ));
    cases.push(Case::new(target, "", "writer::tests::physical_io_failure_retains_cause_and_prevents_partial_business_publication", None, &["writer-recovery"]));
    let target = (
        "ng-gateway-repository",
        "app_configuration",
        "ng-gateway-repository/tests/app_configuration.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "app_delete_retains_both_sqlite_causes_and_retires_the_failed_checkout",
        None,
        &["writer-recovery"],
    ));
    let target = (
        "ng-gateway-repository",
        "control_operation",
        "ng-gateway-repository/tests/control_operation.rs",
    );
    cases.push(Case::new(target, "", "readonly_and_real_sqlite_full_errors_never_issue_a_dispatch_grant_or_lose_unknown_evidence", None, &["writer-recovery"]));
    let target = (
        "ng-gateway-repository",
        "control_operation",
        "ng-gateway-repository/tests/control_operation/discovery.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "discovery::retained_operations_have_bounded_owner_scoped_history_and_unresolved_discovery",
        None,
        &["writer-recovery"],
    ));
    let target = ("ng-gateway-sdk", "lib", "ng-gateway-sdk/src/ffi/runtime.rs");
    cases.push(Case::new(
        target,
        "",
        "ffi::runtime::tests::blocking_threads_obey_the_original_image_grant",
        None,
        &["native-installation"],
    ));
    let target = (
        "ng-gateway-native",
        "native_initialization",
        "ng-gateway-native/tests/native_initialization.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "failed_initialization_keeps_callback_and_identity_fence_until_process_exit",
        None,
        &["native-installation"],
    ));
    let target = (
        "ng-gateway-native",
        "native_residency",
        "ng-gateway-native/tests/native_residency.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "source_mutation_probe_rejection_cancellation_and_registration_preserve_one_budgeted_owner",
        None,
        &["native-installation"],
    ));
    let target = (
        "ng-gateway-repository",
        "artifact_registration",
        "ng-gateway-repository/tests/artifact_registration.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "installed_artifact_registration_reconciles_identity_and_survives_restart",
        None,
        &["native-installation"],
    ));
    let target = (
        "ng-gateway-repository",
        "lib",
        "ng-gateway-repository/tests/unit/artifact_journal.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "artifact_journal::tests::interrupted_publications_reconcile_only_after_a_provable_outcome",
        None,
        &["native-installation"],
    ));
    cases.push(Case::new(
        target,
        "",
        "artifact_journal::tests::unsafe_marker_or_artifact_paths_never_retire_other_files",
        None,
        &["native-installation"],
    ));
    let target = (
        "ng-gateway-web",
        "lib",
        "ng-gateway-web/src/api/boot/native_upload.rs",
    );
    cases.push(Case::new(target, "", "api::boot::native_upload::tests::publication_and_registration_failure_preserve_exact_file_ownership", None, &["native-installation"]));
    let target = (
        "ng-gateway-common",
        "native_log_generation",
        "ng-gateway-common/tests/native_log_generation.rs",
    );
    cases.push(Case::new(
        target,
        "",
        "both_native_callbacks_retire_with_their_original_logging_run",
        None,
        &["operator-diagnostics"],
    ));
    cases
}
