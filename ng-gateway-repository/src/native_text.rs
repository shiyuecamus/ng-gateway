//! Concrete SQLite text, JSON, date and time-parameter primitives for selected DTO reads.
use ng_gateway_error::storage::StorageError;
use ng_gateway_runtime::admission::{ByteLease, DataLease};
use ng_gateway_runtime::allocation::Shared;
use sea_orm::prelude::DateTimeUtc;
use sea_orm::{
    sqlx::{self, sqlite::SqliteRow, Row, Sqlite, Type, TypeInfo, ValueRef},
    DbErr, QueryResult, RuntimeErr,
};
use std::fmt;

/// Original SQLite field failures or refused text backing for selected DTO reads.
pub(crate) enum TextError {
    /// Preserve the original storage error without formatting a replacement string.
    Storage(StorageError),
    /// The original byte domain or fallible text allocation refused admission.
    Capacity,
}
impl TextError {
    /// Identify only the native missing-column exception accepted by SeaORM Option<T>.
    pub(crate) fn is_column_missing(&self) -> bool {
        match self {
            Self::Storage(StorageError::DBError(DbErr::Query(RuntimeErr::SqlxError(error)))) => {
                matches!(error.as_ref(), sqlx::Error::ColumnNotFound(_))
            }
            _ => false,
        }
    }
}

impl From<DbErr> for TextError {
    fn from(error: DbErr) -> Self {
        Self::Storage(error.into())
    }
}
fn database(error: sqlx::Error) -> TextError {
    DbErr::Query(RuntimeErr::SqlxError(error.into())).into()
}
fn native(row: &QueryResult) -> Result<&SqliteRow, TextError> {
    row.try_as_sqlite_row().ok_or_else(|| {
        DbErr::BackendNotSupported {
            db: "non-SQLite",
            ctx: "account text read",
        }
        .into()
    })
}
/// Borrow nullable native text with the same SQL type checks as the original String decoder.
pub(crate) fn text<'a>(row: &'a QueryResult, column: &str) -> Result<Option<&'a str>, TextError> {
    let row = native(row)?;
    let raw = row.try_get_raw(column).map_err(database)?;
    if !raw.is_null() && !<Option<String> as Type<Sqlite>>::compatible(&raw.type_info()) {
        return Err(database(sqlx::Error::ColumnDecode {
            index: format!("{column:?}"),
            source: sqlx::error::mismatched_types::<Sqlite, Option<String>>(&raw.type_info()),
        }));
    }
    row.try_get_unchecked(column).map_err(database)
}
/// Borrow optional JSON bytes after the native JSON type check, without a second BLOB check.
pub(crate) fn json<'a>(row: &'a QueryResult, column: &str) -> Result<Option<&'a [u8]>, TextError> {
    let row = native(row)?;
    let raw = row.try_get_raw(column).map_err(database)?;
    if raw.is_null() {
        return Ok(None);
    }
    if !<sqlx::types::Json<serde_json::Value> as Type<Sqlite>>::compatible(&raw.type_info()) {
        return Err(database(sqlx::Error::ColumnDecode {
            index: format!("{column:?}"),
            source: sqlx::error::mismatched_types::<Sqlite, Option<serde_json::Value>>(
                &raw.type_info(),
            ),
        }));
    }
    row.try_get_unchecked(column).map(Some).map_err(database)
}
/// Keep the native serde error attached to its original SQL column.
pub(crate) fn json_error(column: &str, error: serde_json::Error) -> StorageError {
    StorageError::DBError(DbErr::Query(RuntimeErr::SqlxError(
        sqlx::Error::ColumnDecode {
            index: format!("{column:?}"),
            source: Box::new(error),
        }
        .into(),
    )))
}
/// Preserve native nullable dates and pre-admit any input-bearing error text.
pub(crate) fn date(
    row: &QueryResult,
    column: &str,
    receiving: &Shared<DataLease>,
) -> Result<Option<DateTimeUtc>, TextError> {
    let sqlite = native(row)?;
    let raw = sqlite.try_get_raw(column).map_err(database)?;
    if raw.is_null() || !<Option<DateTimeUtc> as Type<Sqlite>>::compatible(&raw.type_info()) {
        return row
            .try_get_nullable::<Option<DateTimeUtc>>("", column)
            .map_err(DbErr::from)
            .map_err(TextError::from);
    }
    let numeric = matches!(raw.type_info().name(), "INTEGER" | "INT4" | "REAL");
    // The selected bundled SQLite proof is the same as Driver's: numeric stringify
    // needs 32 bytes in addition to the row's original eight-byte numeric payload.
    let length = if numeric {
        32
    } else {
        sqlite
            .try_get_unchecked::<&str, _>(column)
            .map_err(database)?
            .len()
    };
    let peak = length
        .checked_add("invalid datetime: ".len())
        .and_then(|n| n.checked_mul(3))
        .and_then(|n| n.checked_add(if numeric { 32 } else { 0 }))
        .ok_or(TextError::Capacity)?;
    let mut credit = receiving
        .budget()
        .reserve(peak)
        .ok_or(TextError::Capacity)?;
    match row.try_get_nullable::<Option<DateTimeUtc>>("", column) {
        Ok(value) => Ok(value),
        Err(error) => {
            receiving
                .merge(&mut credit)
                .map_err(|_| TextError::Capacity)?;
            Err(DbErr::from(error).into())
        }
    }
}
/// Native NaiveDateTime encoding uses this exact formatter, without RFC3339.
/// write_to iterates the fixed numeric/static pattern directly; Display would
/// allocate an intermediate String and cannot be used for admission counting.
pub(crate) fn time_parameter(
    value: DateTimeUtc,
    owner: &Shared<DataLease>,
) -> Result<String, TextError> {
    struct Count(usize);
    impl fmt::Write for Count {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            self.0 = self.0.checked_add(text.len()).ok_or(fmt::Error)?;
            Ok(())
        }
    }
    let naive = value.naive_utc();
    let formatted = naive.format("%F %T%.f");
    let mut count = Count(0);
    formatted
        .write_to(&mut count)
        .map_err(|_| TextError::Capacity)?;
    owner.grow(count.0).map_err(|_| TextError::Capacity)?;
    let mut text = String::new();
    text.try_reserve_exact(count.0)
        .map_err(|_| TextError::Capacity)?;
    if text.capacity() != count.0 {
        return Err(TextError::Capacity);
    }
    formatted
        .write_to(&mut text)
        .map_err(|_| TextError::Capacity)?;
    Ok(text)
}

/// Copy borrowed native UTF-8 only after admitting its exact owned String backing.
/// The caller declares this receipt before every partial record and retires it last.
pub(crate) fn copy(value: &str, output: &mut ByteLease) -> Result<String, TextError> {
    if !output.grow(value.len()) {
        return Err(TextError::Capacity);
    }
    let mut text = String::new();
    text.try_reserve_exact(value.len())
        .map_err(|_| TextError::Capacity)?;
    if text.capacity() != value.len() {
        return Err(TextError::Capacity);
    }
    text.push_str(value);
    Ok(text)
}
