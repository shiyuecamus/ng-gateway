//! Original-domain ownership for the complete control discovery page only.

use super::{ControlError, SqliteControlOperations};
use crate::{
    native_text::{self, TextError},
    persistence::installation::discovery::{
        OWNER_UNRESOLVED_INDEX, TERMINAL_SQL_VALUES, UNRESOLVED_INDEX,
    },
};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use ng_gateway_domain::ports::control_history::{
    ControlHistoryPage, ControlHistoryPosition, ControlHistoryRow, ControlOperationSearch,
};
use ng_gateway_models::control::state::ControlOperationState;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Buffer, Shared},
};
use sea_orm::{
    sqlx::{self, sqlite::SqliteArguments, Arguments, Either, Executor, Sqlite},
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, QueryResult, RuntimeErr,
};
use serde::de::value::Error as ValueError;
use sqlx::Error as SqlxError;
use std::{
    alloc::Layout,
    fmt::{self, Arguments as FmtArguments, Result as FmtResult, Write},
    mem::size_of,
};
use uuid::Uuid;

const SELECT: &str = "SELECT d.record_sequence,o.operation_id,o.principal,o.scope,o.channel_id,o.device_id,o.authority_id,o.state,o.created_at,o.updated_at";
const SNAPSHOT: &str =
    ",(SELECT MAX(record_sequence) FROM control_operation_discovery) AS snapshot_upper";
const DISCOVERY: &str = " FROM control_operation_discovery d";
const INDEXED_BY: &str = " INDEXED BY ";
const OPERATIONS: &str = " JOIN control_operation o ON o.operation_id=d.operation_id WHERE 1=1";
const ORDER: &str = " ORDER BY d.record_sequence DESC LIMIT ?";

impl SqliteControlOperations {
    /// Read the original discovery page, admitting every new result and native argument backing.
    /// The caller keeps this same receipt through the final response or actual receiving owner.
    pub(super) async fn list(
        db: &DatabaseConnection,
        search: ControlOperationSearch<'_>,
        receiving: &Shared<DataLease>,
    ) -> Result<ControlHistoryPage, ControlError> {
        validate_list(&search, receiving)?;
        let sql = ListSql::new(&search, receiving.budget())?;
        let arguments = ListArguments::new(&search, receiving)?;
        let rows = sql.read(db, arguments, receiving).await?;
        PageReceiving::receive(rows, &search, receiving)
    }
}

/// Reject invalid bounds before admitting native arguments or touching the pool.
fn validate_list(
    search: &ControlOperationSearch<'_>,
    receiving: &Shared<DataLease>,
) -> Result<(), ControlError> {
    if !(1..=100).contains(&search.limit)
        || search.unresolved_only && search.state.is_some()
        || search.channel_id.is_some_and(|id| id <= 0)
        || search.device_id.is_some_and(|id| id <= 0)
        || search
            .from
            .zip(search.until)
            .is_some_and(|(from, until)| from >= until)
    {
        let text = receiving
            .format(format_args!("invalid control operation search bounds"))
            .map_err(|_| ControlError::ReceivingCapacity)?;
        return Err(ControlError::InvalidInput(text));
    }
    Ok(())
}

/// The sole application SQL allocation remains borrowed by its active stream.
struct ListSql {
    text: String,
    _credit: ByteLease,
}
impl ListSql {
    fn new(
        search: &ControlOperationSearch<'_>,
        original: &ByteBudget,
    ) -> Result<Self, ControlError> {
        let clauses = [
            (search.principal.is_some(), " AND d.principal=?"),
            (search.unresolved_only, " AND d.state NOT IN ("),
            (search.unresolved_only, TERMINAL_SQL_VALUES),
            (search.unresolved_only, ")"),
            (search.state.is_some(), " AND d.state=?"),
            (search.channel_id.is_some(), " AND d.channel_id=?"),
            (search.device_id.is_some(), " AND d.device_id=?"),
            (search.authority_id.is_some(), " AND d.authority_id=?"),
            (search.from.is_some(), " AND d.created_at_key>=?"),
            (search.until.is_some(), " AND d.created_at_key<?"),
            // A validated continuation already places its exclusive bound within the snapshot.
            (search.continuation.is_some(), " AND d.record_sequence<?"),
        ];
        // SQLite can choose the broader owner index when it sees a continuation bound.
        // Require the installed partial index for unresolved continuations without other filters.
        let unresolved_continuation = search.unresolved_only
            && search.continuation.is_some()
            && search.channel_id.is_none()
            && search.device_id.is_none()
            && search.authority_id.is_none()
            && search.from.is_none()
            && search.until.is_none();
        let index = unresolved_continuation.then_some(if search.principal.is_some() {
            OWNER_UNRESOLVED_INDEX
        } else {
            UNRESOLVED_INDEX
        });
        let snapshot = if search.continuation.is_none() {
            SNAPSHOT
        } else {
            ""
        };
        let mut bytes = SELECT
            .len()
            .checked_add(snapshot.len())
            .and_then(|bytes| bytes.checked_add(DISCOVERY.len()))
            .and_then(|bytes| {
                bytes.checked_add(index.map_or(0, |name| INDEXED_BY.len() + name.len()))
            })
            .and_then(|bytes| bytes.checked_add(OPERATIONS.len()))
            .and_then(|bytes| bytes.checked_add(ORDER.len()))
            .ok_or(ControlError::ReceivingCapacity)?;
        for (enabled, clause) in clauses {
            if enabled {
                bytes = bytes
                    .checked_add(clause.len())
                    .ok_or(ControlError::ReceivingCapacity)?;
            }
        }
        let credit = original
            .reserve(bytes)
            .ok_or(ControlError::ReceivingCapacity)?;
        let mut text = String::new();
        text.try_reserve_exact(bytes)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        if text.capacity() != bytes {
            return Err(ControlError::ReceivingCapacity);
        }
        text.push_str(SELECT);
        text.push_str(snapshot);
        text.push_str(DISCOVERY);
        if let Some(name) = index {
            text.push_str(INDEXED_BY);
            text.push_str(name);
        }
        text.push_str(OPERATIONS);
        for (enabled, clause) in clauses {
            if enabled {
                text.push_str(clause);
            }
        }
        text.push_str(ORDER);
        Ok(Self {
            text,
            _credit: credit,
        })
    }

    async fn read(
        self,
        db: &DatabaseConnection,
        arguments: ListArguments,
        receiving: &Shared<DataLease>,
    ) -> Result<Buffer<Option<QueryResult>>, ControlError> {
        if matches!(&db.inner, DatabaseConnectionType::Disconnected) {
            let text = receiving
                .format(format_args!("Disconnected"))
                .map_err(|_| ControlError::ReceivingCapacity)?;
            return Err(DbErr::Conn(RuntimeErr::Internal(text)).into());
        }
        if !matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            return Err(DbErr::BackendNotSupported {
                db: "non-SQLx SQLite",
                ctx: "control operation list",
            }
            .into());
        }
        let mut connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(Self::acquire)?;
        let mut rows = Buffer::default();
        let mut first_error = None;
        let mut completions = 0usize;
        {
            let mut stream = (&mut *connection).fetch_many(sqlx::query_with::<Sqlite, _>(
                sqlx::AssertSqlSafe(self.text.as_str()),
                arguments.values,
            ));
            while let Some(item) = stream.next().await {
                match item {
                    Ok(Either::Right(row)) if first_error.is_none() => {
                        if rows.len() == rows.capacity() {
                            match rows.capacity().checked_mul(2).map(|n| n.max(4)) {
                                Some(capacity) => {
                                    if rows
                                        .try_grow_capacity(receiving.budget(), capacity)
                                        .is_err()
                                    {
                                        first_error = Some(ControlError::ReceivingCapacity);
                                    }
                                }
                                None => first_error = Some(ControlError::ReceivingCapacity),
                            }
                        }
                        // Public From<SqliteRow> moves the native row and its existing data lease.
                        if first_error.is_none()
                            && rows.try_push_with(|| Some(QueryResult::from(row))).is_err()
                        {
                            first_error = Some(ControlError::ReceivingCapacity);
                        }
                    }
                    Ok(Either::Right(_)) => {}
                    Ok(Either::Left(_)) => completions = completions.saturating_add(1),
                    Err(error) if first_error.is_none() => first_error = Some(Self::query(error)),
                    Err(_) => {}
                }
            }
        }
        drop(self);
        if let Some(error) = first_error {
            return Err(error);
        }
        if completions != 1 {
            connection.close().await.map_err(Self::query)?;
            let text = receiving
                .format(format_args!(
                    "control operation list did not produce exactly one completion"
                ))
                .map_err(|_| ControlError::ReceivingCapacity)?;
            return Err(Self::query(SqlxError::Protocol(text)));
        }
        Ok(rows)
    }

    fn query(error: SqlxError) -> ControlError {
        DbErr::Query(RuntimeErr::SqlxError(error.into())).into()
    }
    fn acquire(error: SqlxError) -> ControlError {
        match error {
            SqlxError::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
            SqlxError::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
            other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
        }
        .into()
    }
}

/// Every actual bound payload is admitted before encoding and retained by SQLx itself.
struct ListArguments {
    values: SqliteArguments,
    owner: Shared<DataLease>,
}
impl ListArguments {
    fn new(
        search: &ControlOperationSearch<'_>,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ControlError> {
        let original = receiving.budget();
        let owner = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ControlError::ReceivingCapacity)?;
        let mut values = SqliteArguments::default();
        values
            .retain_data(&owner)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        let mut args = Self { values, owner };
        if let Some(principal) = search.principal {
            args.display(format_args!("{principal}"))?;
        }
        if let Some(state) = search.state {
            args.display(format_args!("{state}"))?;
        }
        if let Some(id) = search.channel_id {
            args.int(id)?;
        }
        if let Some(id) = search.device_id {
            args.int(id)?;
        }
        if let Some(id) = search.authority_id {
            args.display(format_args!("{id}"))?;
        }
        if let Some(from) = search.from {
            args.creation_key(from)?;
        }
        if let Some(until) = search.until {
            args.creation_key(until)?;
        }
        if let Some(position) = search.continuation {
            args.long(position.before())?;
        }
        args.long(i64::from(search.limit) + 1)?;
        Ok(args)
    }
    fn display(&mut self, value: FmtArguments<'_>) -> Result<(), ControlError> {
        let text = self
            .owner
            .format(value)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        self.values
            .add(text)
            .map_err(SqlxError::Encode)
            .map_err(ListSql::query)
    }
    fn int(&mut self, value: i32) -> Result<(), ControlError> {
        self.owner
            .grow(size_of::<i32>())
            .map_err(|_| ControlError::ReceivingCapacity)?;
        self.values
            .add(value)
            .map_err(SqlxError::Encode)
            .map_err(ListSql::query)
    }
    fn long(&mut self, value: i64) -> Result<(), ControlError> {
        self.owner
            .grow(size_of::<i64>())
            .map_err(|_| ControlError::ReceivingCapacity)?;
        self.values
            .add(value)
            .map_err(SqlxError::Encode)
            .map_err(ListSql::query)
    }
    fn creation_key(&mut self, value: DateTime<Utc>) -> Result<(), ControlError> {
        let text = self.key_text(value)?;
        self.values
            .add(text)
            .map_err(SqlxError::Encode)
            .map_err(ListSql::query)
    }
    fn key_text(&self, value: DateTime<Utc>) -> Result<String, ControlError> {
        // The original key has no separator before the minimum-nine-digit nanos.
        // Preserve leap-second ten-digit nanos and signed/long years as well.
        let naive = value.naive_utc();
        let formatted = naive.format("%Y-%m-%dT%H:%M:%S");
        let nanos = value.timestamp_subsec_nanos();
        let mut count = Length(0);
        formatted
            .write_to(&mut count)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        write!(&mut count, "{nanos:09}").map_err(|_| ControlError::ReceivingCapacity)?;
        self.owner
            .grow(count.0)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        let mut text = String::new();
        text.try_reserve_exact(count.0)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        if text.capacity() != count.0 {
            return Err(ControlError::ReceivingCapacity);
        }
        formatted
            .write_to(&mut text)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        write!(&mut text, "{nanos:09}").map_err(|_| ControlError::ReceivingCapacity)?;
        Ok(text)
    }
}

/// A counting writer is used only by this list's deterministic numeric/time encoders.
struct Length(usize);
impl Write for Length {
    fn write_str(&mut self, value: &str) -> FmtResult {
        self.0 = self.0.checked_add(value.len()).ok_or(fmt::Error)?;
        Ok(())
    }
}

/// Partial DTOs retire before this temporary exact backing lease on every failure.
struct PageReceiving<'a> {
    credit: ByteLease,
    receiving: &'a Shared<DataLease>,
}
impl<'a> PageReceiving<'a> {
    fn receive(
        mut rows: Buffer<Option<QueryResult>>,
        search: &ControlOperationSearch<'_>,
        receiving: &'a Shared<DataLease>,
    ) -> Result<ControlHistoryPage, ControlError> {
        let limit = search.limit as usize;
        let has_more = rows.len() > limit;
        let selected = rows.len().min(limit);
        // Drop the lookahead native row before inspecting cursor or any DTO field.
        for row in rows.iter_mut().skip(selected) {
            drop(row.take());
        }
        let mut receiver = Self {
            credit: ByteLease::new(receiving.budget().clone()),
            receiving,
        };
        let continuation = if has_more {
            let row = rows
                .get(selected.saturating_sub(1))
                .and_then(Option::as_ref)
                .ok_or_else(|| receiver.invalid("control page unexpectedly lacks a cursor row"))?;
            let before = row.try_get("", "record_sequence")?;
            receiver.positive_sequence(before)?;
            let upper = match search.continuation {
                Some(position) => position.upper(),
                None => rows
                    .first()
                    .and_then(Option::as_ref)
                    .ok_or_else(|| {
                        receiver.invalid("control page unexpectedly lacks its first row")
                    })?
                    .try_get("", "snapshot_upper")?,
            };
            Some(
                ControlHistoryPosition::new(upper, before)
                    .ok_or_else(|| receiver.invalid("invalid persisted control history bounds"))?,
            )
        } else {
            None
        };
        // The capacity comes from rows actually returned after lookahead, never the requested limit.
        let bytes = Layout::array::<ControlHistoryRow>(selected)
            .map_err(|_| ControlError::ReceivingCapacity)?
            .size();
        if !receiver.credit.grow(bytes) {
            return Err(ControlError::ReceivingCapacity);
        }
        let mut items = Vec::new();
        items
            .try_reserve_exact(selected)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        if items.capacity() != selected {
            return Err(ControlError::ReceivingCapacity);
        }
        for row in rows.iter_mut().take(selected) {
            let row = row.take().ok_or_else(|| {
                receiver.invalid("control page unexpectedly lacks a selected row")
            })?;
            items.push(receiver.summary(&row)?);
        }
        BackingOwner::new(
            ControlHistoryPage {
                items,
                continuation,
            },
            receiver.credit,
        )
        .transfer(receiving)
        .map_err(|_| ControlError::ReceivingCapacity)
    }
    fn invalid(&self, text: &'static str) -> ControlError {
        match self.receiving.format(format_args!("{text}")) {
            Ok(text) => ControlError::InvalidInput(text),
            Err(_) => ControlError::ReceivingCapacity,
        }
    }
    fn positive_sequence(&self, value: i64) -> Result<u64, ControlError> {
        let value =
            u64::try_from(value).map_err(|_| self.invalid("negative persisted control counter"))?;
        if value == 0 {
            return Err(self.invalid("zero persisted control counter"));
        }
        Ok(value)
    }
    fn string(&mut self, value: &str) -> Result<String, ControlError> {
        if !self.credit.grow(value.len()) {
            return Err(ControlError::ReceivingCapacity);
        }
        let mut text = String::new();
        text.try_reserve_exact(value.len())
            .map_err(|_| ControlError::ReceivingCapacity)?;
        if text.capacity() != value.len() {
            return Err(ControlError::ReceivingCapacity);
        }
        text.push_str(value);
        Ok(text)
    }
    fn native_error(error: TextError) -> ControlError {
        match error {
            TextError::Database(error) => error.into(),
            TextError::Capacity => ControlError::ReceivingCapacity,
        }
    }
    fn null(&self, column: &'static str) -> ControlError {
        match self.receiving.format(format_args!(
            "A null value was encountered while decoding {column:?}"
        )) {
            Ok(text) => DbErr::Type(text).into(),
            Err(_) => ControlError::ReceivingCapacity,
        }
    }
    fn text<'r>(
        &self,
        row: &'r QueryResult,
        column: &'static str,
    ) -> Result<&'r str, ControlError> {
        native_text::text(row, column)
            .map_err(Self::native_error)?
            .ok_or_else(|| self.null(column))
    }
    fn date(&self, row: &QueryResult, column: &'static str) -> Result<DateTime<Utc>, ControlError> {
        native_text::date(row, column, self.receiving)
            .map_err(Self::native_error)?
            .ok_or_else(|| self.null(column))
    }
    fn state(&self, value: &str) -> Result<ControlOperationState, ControlError> {
        // serde_core 1.0.229 unknown_variant streams the literal variant and
        // this closed derived enum's OneOf list into value::Error's Box<str>.
        const VARIANTS: [&str; 16] = [
            "registered",
            "dispatching",
            "selected",
            "releasePending",
            "releasePendingLate",
            "awaitingTermination",
            "serviceAccepted",
            "partialServiceAccepted",
            "partialProtocolCompleted",
            "protocolSucceeded",
            "protocolRejected",
            "failedBeforeDispatch",
            "cancelled",
            "expired",
            "indeterminate",
            "resolvedByOperator",
        ];
        let mut length = "unknown variant `"
            .len()
            .checked_add("`, expected one of ".len())
            .and_then(|n| n.checked_add(value.len()))
            .ok_or(ControlError::ReceivingCapacity)?;
        for (index, variant) in VARIANTS.iter().enumerate() {
            length = length
                .checked_add(variant.len())
                .and_then(|n| n.checked_add(2))
                .and_then(|n| n.checked_add(if index == 0 { 0 } else { 2 }))
                .ok_or(ControlError::ReceivingCapacity)?;
        }
        let peak = length
            .checked_add(
                length
                    .checked_mul(2)
                    .ok_or(ControlError::ReceivingCapacity)?
                    .max(8),
            )
            .ok_or(ControlError::ReceivingCapacity)?;
        let _working = self
            .receiving
            .budget()
            .reserve(peak)
            .ok_or(ControlError::ReceivingCapacity)?;
        value.parse().map_err(|error: ValueError| {
            match self.receiving.format(format_args!("{error}")) {
                Ok(text) => ControlError::Database(DbErr::Type(text)),
                Err(_) => ControlError::ReceivingCapacity,
            }
        })
    }
    fn summary(&mut self, row: &QueryResult) -> Result<ControlHistoryRow, ControlError> {
        // This is the original immediate-error field order, not derive/deferred-NULL behavior.
        let sequence = self.positive_sequence(row.try_get("", "record_sequence")?)?;
        Ok(ControlHistoryRow {
            record_sequence: sequence,
            operation_id: Uuid::parse_str(self.text(row, "operation_id")?)
                .map_err(|_| self.invalid("invalid stored operation UUID"))?,
            principal: self.string(self.text(row, "principal")?)?,
            scope: self.string(self.text(row, "scope")?)?,
            channel_id: row.try_get("", "channel_id")?,
            device_id: row.try_get("", "device_id")?,
            authority_id: self.text(row, "authority_id")?.parse()?,
            state: self.state(self.text(row, "state")?)?,
            created_at: self.date(row, "created_at")?,
            updated_at: self.date(row, "updated_at")?,
        })
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/control_operation/list/mod.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/control_operation/discovery_rows.rs"]
mod fixture;

#[cfg(test)]
#[path = "../../../tests/unit/control_operation/list_native.rs"]
mod native_tests;
