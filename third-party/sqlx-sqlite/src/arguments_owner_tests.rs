//! Include as a child test module of `sqlx-sqlite/src/arguments.rs`.
//!
//! Uses existing sqlx-core and ng-gateway-runtime dependencies only. Assumes
//! `retain_data(&Shared<DataLease>)` rejects late/repeated attachment with
//! `io::ErrorKind::InvalidInput`, and the existing buffer owns its named values field.

use super::{SqliteArgumentValue, SqliteArguments, SqliteArgumentsBuffer};
use ng_gateway_runtime::{
    admission::{ByteBudget, DataLease},
    allocation::Shared,
};
use sqlx_core::error::BoxDynError;
use std::{io, sync::Arc};

type TestResult = Result<(), BoxDynError>;

fn receipt(original: &ByteBudget, bytes: usize) -> io::Result<Shared<DataLease>> {
    let credit = original.reserve(bytes).ok_or(io::ErrorKind::OutOfMemory)?;
    Shared::try_new(original, || DataLease::from(credit))
}

fn blob(buffer: &SqliteArgumentsBuffer) -> Result<&Arc<Vec<u8>>, BoxDynError> {
    match buffer.values.first() {
        Some(SqliteArgumentValue::Blob(value)) => Ok(value),
        _ => Err(io::Error::other("first argument is not the owned fixture BLOB").into()),
    }
}

#[test]
fn owned_blob_and_every_arguments_buffer_alias_keep_the_original_receipt() -> TestResult {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let baseline = original.used_bytes();

    // Either public clone layer may be the final holder of the same Arc<Vec>.
    for buffer_is_last in [false, true] {
        let capacity = 4096;
        let owner = receipt(&original, capacity)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(capacity)?;
        assert_eq!(bytes.capacity(), capacity);
        bytes.resize(capacity, 0x5a);
        let address = bytes.as_ptr();
        let charged = original.used_bytes();
        let mut arguments = SqliteArguments::default();
        arguments.retain_data(&owner)?;
        arguments.add(bytes)?;
        drop(owner);

        assert_eq!(blob(&arguments.values)?.as_ptr(), address);
        let arguments_alias = arguments.clone();
        let buffer_alias = arguments.values.clone();
        assert!(Arc::ptr_eq(
            blob(&arguments.values)?,
            blob(&arguments_alias.values)?
        ));
        assert!(Arc::ptr_eq(blob(&arguments.values)?, blob(&buffer_alias)?));
        assert_eq!(Arc::strong_count(blob(&arguments.values)?), 3);
        assert_eq!(original.used_bytes(), charged);
        drop(arguments);

        if buffer_is_last {
            drop(arguments_alias);
            assert_eq!(blob(&buffer_alias)?.as_ptr(), address);
            assert_eq!(&blob(&buffer_alias)?[..], &[0x5a; 4096]);
            assert_eq!(original.used_bytes(), charged);
            drop(buffer_alias);
        } else {
            drop(buffer_alias);
            assert_eq!(blob(&arguments_alias.values)?.as_ptr(), address);
            assert_eq!(&blob(&arguments_alias.values)?[..], &[0x5a; 4096]);
            assert_eq!(original.used_bytes(), charged);
            drop(arguments_alias);
        }
        assert_eq!(original.used_bytes(), baseline);
    }
    Ok(())
}

#[test]
fn late_or_repeated_attachment_never_replaces_the_original_data_owner() -> TestResult {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let foreign = ByteBudget::try_new(1024 * 1024)?;
    let original_baseline = original.used_bytes();
    let foreign_baseline = foreign.used_bytes();
    let owner = receipt(&original, 4096)?;
    let foreign_owner = receipt(&foreign, 8192)?;

    let mut late = SqliteArguments::default();
    late.add(73_i64)?;
    let before_refusal = original.used_bytes();
    let error = late
        .retain_data(&owner)
        .expect_err("a populated buffer cannot acquire a retroactive receipt");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(original.used_bytes(), before_refusal);
    drop(late);

    let mut arguments = SqliteArguments::default();
    arguments.retain_data(&owner)?;
    // Attachment is one-shot even when a caller passes the same identity again.
    let repeated = arguments
        .retain_data(&owner)
        .expect_err("the existing token cannot be rebound");
    assert_eq!(repeated.kind(), io::ErrorKind::InvalidInput);
    let replaced = arguments
        .retain_data(&foreign_owner)
        .expect_err("another original token cannot replace the retained one");
    assert_eq!(replaced.kind(), io::ErrorKind::InvalidInput);
    arguments.add(91_i64)?;
    let charged = original.used_bytes();
    drop(owner);
    drop(foreign_owner);
    assert_eq!(original.used_bytes(), charged);
    assert_eq!(foreign.used_bytes(), foreign_baseline);
    drop(arguments);
    assert_eq!(original.used_bytes(), original_baseline);
    Ok(())
}

#[test]
fn ordinary_default_arguments_keep_existing_owned_encoding_and_clone_behavior() -> TestResult {
    let mut arguments = SqliteArguments::default();
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(32)?;
    bytes.extend_from_slice(b"ordinary unowned SQL argument");
    let address = bytes.as_ptr();
    arguments.add(bytes)?;
    arguments.add(String::from("ordinary text"))?;
    arguments.add(19_i64)?;
    assert_eq!(arguments.values.values.len(), 3);
    assert_eq!(blob(&arguments.values)?.as_ptr(), address);
    let alias = arguments.clone();
    assert!(Arc::ptr_eq(blob(&arguments.values)?, blob(&alias.values)?));
    drop(arguments);
    assert_eq!(&blob(&alias.values)?[..], b"ordinary unowned SQL argument");
    match &alias.values.values[1] {
        SqliteArgumentValue::Text(value) => assert_eq!(value.as_str(), "ordinary text"),
        value => {
            return Err(io::Error::other(format!("unexpected text encoding: {value:?}")).into())
        }
    }
    assert!(matches!(
        alias.values.values[2],
        SqliteArgumentValue::Int64(19)
    ));
    Ok(())
}
