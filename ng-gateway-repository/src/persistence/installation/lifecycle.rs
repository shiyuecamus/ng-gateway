//! Bounded installation-local run evidence. Unresolved physical controls have their own ledger.

use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr};

/// Keep this run and its immediate predecessor. A sealed watermark describes local forwarding;
/// the process retirement record is published only after the database and remaining owners exit.
pub(super) async fn create(db: &DatabaseTransaction) -> Result<(), DbErr> {
    db.execute_unprepared(
        "CREATE TABLE gateway_run (
            slot INTEGER PRIMARY KEY CHECK(slot IN (0,1)),
            run_id TEXT NOT NULL UNIQUE CHECK(length(run_id)=36),
            started_at_ms INTEGER NOT NULL CHECK(typeof(started_at_ms)='integer'),
            publication_wakes INTEGER,
            final_dispatches INTEGER,
            fully_admitted_dispatches INTEGER,
            CHECK (
                (publication_wakes IS NULL AND final_dispatches IS NULL AND fully_admitted_dispatches IS NULL)
                OR (typeof(publication_wakes)='integer' AND publication_wakes>=0
                    AND typeof(final_dispatches)='integer' AND final_dispatches>=0
                    AND typeof(fully_admitted_dispatches)='integer'
                    AND fully_admitted_dispatches BETWEEN 0 AND final_dispatches)
            )
        )",
    )
    .await?;
    Ok(())
}
