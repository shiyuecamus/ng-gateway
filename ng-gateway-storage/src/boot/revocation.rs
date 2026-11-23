//! Persistent complete-CRL generations are independent of channel and process lifetimes.

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, Statement};

/// Create one irreversible security floor per authenticated issuer and exact CRL scope.
pub(super) async fn create(db: &DatabaseTransaction) -> Result<(), DbErr> {
    for sql in [
        "CREATE TABLE security_crl_generation (scope TEXT PRIMARY KEY NOT NULL CHECK(length(scope)=64 AND scope NOT GLOB '*[^0-9a-f]*'), number TEXT NOT NULL CHECK(length(number)=40 AND number NOT GLOB '*[^0-9a-f]*'), fingerprint TEXT NOT NULL CHECK(length(fingerprint)=64 AND fingerprint NOT GLOB '*[^0-9a-f]*'), this_update INTEGER NOT NULL CHECK(typeof(this_update)='integer'), next_update INTEGER NOT NULL CHECK(typeof(next_update)='integer' AND next_update>this_update))",
        "CREATE TRIGGER security_crl_generation_monotonic BEFORE UPDATE ON security_crl_generation WHEN NEW.scope<>OLD.scope OR NEW.number<OLD.number OR NEW.this_update<OLD.this_update OR (NEW.number=OLD.number AND (NEW.fingerprint<>OLD.fingerprint OR NEW.this_update<>OLD.this_update OR NEW.next_update<>OLD.next_update)) BEGIN SELECT RAISE(ABORT,'CRL generation rollback or conflicting content'); END",
        "CREATE TRIGGER security_crl_generation_retained BEFORE DELETE ON security_crl_generation BEGIN SELECT RAISE(ABORT,'CRL knowledge cannot be forgotten by topology replacement'); END",
    ] {
        db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql)).await?;
    }
    Ok(())
}
