//! Draft child unit module for `third-party/sqlx-sqlite/src/statement/virtual.rs`.
//!
//! Include beside that file with `#[cfg(test)]`,
//! `#[path = "virtual_reset_tests.rs"] mod virtual_reset_tests;` after placing
//! this file in the same directory. Uses only existing crate dependencies
//! and safe `EstablishParams`, `ConnectionHandle`, and `StatementHandle` wrappers.
//! No worker, runtime, allocation observer, or physical-allocation fault is used.

use super::VirtualStatement;
use crate::{
    connection::establish::EstablishParams,
    error::{DatabaseError, Error},
    SqliteConnectOptions,
};
use libsqlite3_sys::{SQLITE_CONSTRAINT_CHECK, SQLITE_CONSTRAINT_UNIQUE, SQLITE_OK};
use std::error::Error as StdError;

type TestResult = Result<(), Box<dyn StdError>>;

/// Each handle has a different real constraint failure and an actual retained
/// BLOB binding. Reset must clear both bindings while reporting the first error.
#[test]
fn reset_clears_every_binding_after_constraint_errors_and_preserves_first_error() -> TestResult {
    let options: SqliteConnectOptions = "sqlite::memory:".parse()?;
    let params = EstablishParams::from_options(&options)?;
    let mut connection = params.establish()?;
    connection.handle.exec(
        "CREATE TABLE reset_first (payload BLOB, \
         CONSTRAINT first_payload_must_be_null CHECK (payload IS NULL)); \
         CREATE TABLE reset_second (payload BLOB UNIQUE); \
         INSERT INTO reset_second(payload) VALUES (X'09');",
    )?;

    // Preparing/stepping the handles separately is deliberate: it gives the
    // existing virtual statement two distinct pending reset errors. No new
    // binding is supplied after reset, so a successful replay requires NULL.
    let mut statement = VirtualStatement::new(
        "INSERT INTO reset_first(payload) VALUES (?1); \
         INSERT INTO reset_second(payload) VALUES (?1);",
        true,
    )?;
    let first = {
        let prepared = statement
            .prepare_next(&mut connection.handle)?
            .ok_or("first reset fixture statement was not prepared")?;
        assert_eq!(prepared.handle.bind_blob(1, &[7_u8; 4096]), SQLITE_OK);
        prepared
            .handle
            .step()
            .expect_err("non-NULL BLOB must fail the named CHECK constraint")
    };
    let second = {
        let prepared = statement
            .prepare_next(&mut connection.handle)?
            .ok_or("second reset fixture statement was not prepared")?;
        assert_eq!(prepared.handle.bind_blob(1, &[9_u8]), SQLITE_OK);
        prepared
            .handle
            .step()
            .expect_err("duplicate BLOB must fail the UNIQUE constraint")
    };
    let check_code = SQLITE_CONSTRAINT_CHECK.to_string();
    let unique_code = SQLITE_CONSTRAINT_UNIQUE.to_string();
    assert_eq!(first.code().as_deref(), Some(check_code.as_str()));
    assert_eq!(second.code().as_deref(), Some(unique_code.as_str()));
    assert_ne!(first.code(), second.code());
    assert_eq!(statement.handles.len(), 2);

    let reset_error = statement
        .reset()
        .expect_err("reset must retain the first real SQLite evaluation error");
    assert!(
        matches!(&reset_error, Error::Database(error)
            if error.code() == first.code() && error.message() == first.message()),
        "later cleanup must not replace or erase the first error: {reset_error:?}"
    );
    assert!(statement.index.is_none());

    // Directly step the already prepared handles without rebinding or calling
    // reset/clear on either handle. Both inserts accept NULL, and both reject
    // their respective old BLOB. Evaluate both before asserting their results.
    let first_replay = statement.handles[0].step();
    let second_replay = statement.handles[1].step();
    assert!(
        matches!(first_replay, Ok(false)),
        "first handle retained its old BLOB after reset error: {first_replay:?}"
    );
    assert!(
        matches!(second_replay, Ok(false)),
        "later handle was not reset and cleared after the first error: {second_replay:?}"
    );
    statement.reset()?;

    let mut verify = VirtualStatement::new(
        "SELECT count(*) FROM reset_first WHERE payload IS NULL; \
         SELECT count(*) FROM reset_second WHERE payload IS NULL;",
        false,
    )?;
    for table in ["reset_first", "reset_second"] {
        let prepared = verify
            .prepare_next(&mut connection.handle)?
            .ok_or("NULL-binding verification statement was not prepared")?;
        assert!(prepared.handle.step()?, "missing count row for {table}");
        assert_eq!(prepared.handle.column_int64(0), 1, "{table}");
        assert!(!prepared.handle.step()?, "unexpected extra row for {table}");
    }
    verify.reset()?;
    Ok(())
}
