//! Schema obligations, grouped by owner and exact libtest coordinate.
use super::Case;

pub(super) fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    let target = (
        "ng-gateway-repository",
        "lib",
        "ng-gateway-repository/tests/unit/installation.rs",
    );
    cases.push(Case::new(
        target,
        "fresh-installation",
        "persistence::installation::tests::fresh_boot_creates_final_schema_and_initial_data",
        None,
        &[],
    ));
    cases.push(Case::new(
        target,
        "file-integrity-and-reopen",
        "persistence::installation::tests::file_backed_boot_reopens_without_reseeding",
        None,
        &[],
    ));
    cases.push(Case::new(
        target,
        "legacy-database-rejected",
        "persistence::installation::tests::prior_database_is_rejected_without_mutation",
        None,
        &[],
    ));
    cases.push(Case::new(
        target,
        "foreign-view-rejected",
        "persistence::installation::tests::foreign_view_only_database_is_rejected_without_adoption",
        None,
        &[],
    ));
    cases.push(Case::new(
        target,
        "catalog-drift-rejected",
        "persistence::installation::tests::schema_drift_is_rejected",
        None,
        &[],
    ));
    cases.push(Case::new(target, "compatible-build-reopen", "persistence::installation::tests::compatible_build_reopens_and_preserves_creation_provenance", None, &[]));
    let target = (
        "ng-gateway-storage",
        "lib",
        "ng-gateway-storage/src/sql/sqlite.rs",
    );
    cases.push(Case::new(
        target,
        "durability-physical-pool",
        "sql::sqlite::tests::every_pool_connection_has_durable_settings",
        None,
        &[],
    ));
    let target = (
        "ng-gateway-repository",
        "lib",
        "ng-gateway-repository/tests/unit/control_operation/list/mod.rs",
    );
    cases.push(Case::new(
        target,
        "unresolved-fixed-query-plan",
        "control_operation::list::tests::unresolved_reads_use_both_boot_partial_indexes",
        None,
        &[],
    ));
    let target = (
        "ng-gateway-repository",
        "control_operation",
        "ng-gateway-repository/tests/control_operation/discovery.rs",
    );
    cases.push(Case::new(
        target,
        "history-cursor-and-owner-scope",
        "discovery::retained_operations_have_bounded_owner_scoped_history_and_unresolved_discovery",
        None,
        &[],
    ));
    cases
}
