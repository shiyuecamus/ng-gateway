#![allow(clippy::rc_buffer)]

use std::{io, mem::size_of, sync::Arc};

use libsqlite3_sys::{SQLITE_BLOB, SQLITE_FLOAT, SQLITE_INTEGER, SQLITE_NULL, SQLITE_TEXT};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};

use sqlx_core::column::ColumnIndex;
use sqlx_core::error::Error;
use sqlx_core::ext::ustr::UStr;
use sqlx_core::row::{debug_row, Row};
use sqlx_core::HashMap;

use crate::statement::StatementHandle;
use crate::{Sqlite, SqliteColumn, SqliteValue, SqliteValueRef};

/// Implementation of [`Row`] for SQLite.
pub struct SqliteRow {
    pub(crate) values: Box<[SqliteValue]>,
    pub(crate) columns: Arc<Vec<SqliteColumn>>,
    pub(crate) column_names: Arc<HashMap<UStr, usize>>,
    // Declared last so native values are freed before their host charge.
    _data_lease: Option<ByteLease>,
}

/// Refusal while materializing query output; a write may already have executed.
///
/// Returned as the source of `sqlx_core::Error::Decode`. This driver refusal is
/// distinct from native `SQLITE_TOOBIG` and does not imply transaction rollback.
#[derive(Debug, thiserror::Error)]
pub enum SqliteResultLimitError {
    /// The execution would publish more than its configured number of rows.
    #[error("SQLite query result exceeds max_result_rows={limit}; a write may have executed")]
    Rows { limit: usize },
    /// All result columns and rows together exceed the execution's data limit.
    #[error("SQLite query result exceeds max_result_bytes={limit}; a write may have executed")]
    Bytes { limit: usize },
    /// Still-retained rows exhaust the original explicit host data domain.
    #[error("SQLite retained row data exceeds host budget={limit}; a write may have executed")]
    RetainedData { limit: usize },
    /// The result cannot be represented in the target's addressable size domain.
    #[error("SQLite result data size overflow; a write may have executed")]
    SizeOverflow,
}

/// Per-execution output accounting shared across all of its native statements.
pub(crate) struct QueryResultLimits {
    max_rows: Option<usize>,
    max_bytes: Option<usize>,
    data_budget: Option<ByteBudget>,
    rows: usize,
    bytes: usize,
    refused: bool,
}

impl QueryResultLimits {
    /// Start a new execution without carrying counters from a cached statement.
    pub(crate) fn new(
        max_rows: Option<usize>,
        max_bytes: Option<usize>,
        data_budget: Option<ByteBudget>,
    ) -> Self {
        Self {
            max_rows,
            max_bytes,
            data_budget,
            rows: 0,
            bytes: 0,
            refused: false,
        }
    }

    /// Stop this execution after its first output refusal.
    pub(crate) fn is_refused(&self) -> bool {
        self.refused
    }

    /// Admit before duplication, preserving typed refusal and terminal state.
    fn admit(&mut self, statement: &StatementHandle) -> Result<Option<ByteLease>, Error> {
        let result = self.try_admit(statement);
        if result.is_err() {
            self.refused = true;
        }
        result.map_err(Error::decode)
    }

    /// Account logical data and reserve retained row capacity in the original domain.
    fn try_admit(
        &mut self,
        statement: &StatementHandle,
    ) -> Result<Option<ByteLease>, SqliteResultLimitError> {
        if self.max_rows.is_none() && self.max_bytes.is_none() && self.data_budget.is_none() {
            return Ok(None);
        }
        let rows = self
            .rows
            .checked_add(1)
            .ok_or(SqliteResultLimitError::SizeOverflow)?;
        if let Some(limit) = self.max_rows {
            if rows > limit {
                return Err(SqliteResultLimitError::Rows { limit });
            }
        }
        let mut payload = 0_usize;
        if self.max_bytes.is_some() || self.data_budget.is_some() {
            for index in 0..statement.column_count() {
                let bytes = match statement.column_type(index) {
                    SQLITE_INTEGER | SQLITE_FLOAT => size_of::<i64>(),
                    SQLITE_TEXT | SQLITE_BLOB => statement.column_bytes(index),
                    SQLITE_NULL => 0,
                    _ => return Err(SqliteResultLimitError::SizeOverflow),
                };
                payload = payload
                    .checked_add(bytes)
                    .ok_or(SqliteResultLimitError::SizeOverflow)?;
            }
        }
        let bytes = self
            .bytes
            .checked_add(payload)
            .ok_or(SqliteResultLimitError::SizeOverflow)?;
        if let Some(limit) = self.max_bytes {
            if bytes > limit {
                return Err(SqliteResultLimitError::Bytes { limit });
            }
        }
        let lease = if let Some(budget) = &self.data_budget {
            // Two bytes per column cover native text terminators. This is row
            // data/capacity admission, not exact SQLite private-heap accounting.
            let charge = size_of::<SqliteValue>()
                .checked_add(2)
                .and_then(|slot| slot.checked_mul(statement.column_count()))
                .and_then(|slots| slots.checked_add(size_of::<SqliteRow>()))
                .and_then(|storage| storage.checked_add(payload))
                .ok_or(SqliteResultLimitError::SizeOverflow)?;
            Some(
                budget
                    .reserve(charge)
                    .ok_or(SqliteResultLimitError::RetainedData {
                        limit: budget.limit(),
                    })?,
            )
        } else {
            None
        };
        self.rows = rows;
        self.bytes = bytes;
        Ok(lease)
    }
}

// Accessing values from the statement object is
// safe across threads as long as we don't call [sqlite3_step]

// we block ourselves from doing that by only exposing
// a set interface on [StatementHandle]

unsafe impl Send for SqliteRow {}
unsafe impl Sync for SqliteRow {}

impl SqliteRow {
    /// Materialize owned values without aborting on an allocation refusal.
    pub(crate) fn try_current(
        statement: &StatementHandle,
        columns: &Arc<Vec<SqliteColumn>>,
        column_names: &Arc<HashMap<UStr, usize>>,
        limits: &mut QueryResultLimits,
    ) -> Result<Self, Error> {
        let data_lease = limits.admit(statement)?;
        let size = statement.column_count();
        let mut values = Vec::new();
        values
            .try_reserve_exact(size)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        // Keep the final boxed-slice conversion free of an infallible shrink.
        if values.capacity() != size {
            return Err(io::Error::from(io::ErrorKind::OutOfMemory).into());
        }

        for i in 0..size {
            values.push(unsafe {
                let raw = statement.column_value(i);

                SqliteValue::try_dup(raw, Some(columns[i].type_info.clone()))
                    .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?
            });
        }

        Ok(Self {
            values: values.into_boxed_slice(),
            columns: Arc::clone(columns),
            column_names: Arc::clone(column_names),
            _data_lease: data_lease,
        })
    }
}

impl Row for SqliteRow {
    type Database = Sqlite;

    fn columns(&self) -> &[SqliteColumn] {
        &self.columns
    }

    fn try_get_raw<I>(&self, index: I) -> Result<SqliteValueRef<'_>, Error>
    where
        I: ColumnIndex<Self>,
    {
        let index = index.index(self)?;
        Ok(SqliteValueRef::value(&self.values[index]))
    }
}

impl ColumnIndex<SqliteRow> for &'_ str {
    fn index(&self, row: &SqliteRow) -> Result<usize, Error> {
        row.column_names
            .get(*self)
            .ok_or_else(|| Error::ColumnNotFound((*self).into()))
            .copied()
    }
}

impl std::fmt::Debug for SqliteRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        debug_row(self, f)
    }
}

// #[cfg(feature = "any")]
// impl From<SqliteRow> for crate::any::AnyRow {
//     #[inline]
//     fn from(row: SqliteRow) -> Self {
//         crate::any::AnyRow {
//             columns: row.columns.iter().map(|col| col.clone().into()).collect(),
//             kind: crate::any::row::AnyRowKind::Sqlite(row),
//         }
//     }
// }
