//! Complete action projections retain native rows, query text, and argument receipts.

use crate::{
    action::parameters,
    native_text::{self, TextError},
    persistence::{
        action::{
            Column as ActionColumn, Entity as Action, Model, Parameters as StoredParameters, Target,
        },
        read_snapshot::ReadSnapshot,
    },
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::{
        action::{ActionInfo, ActionPageQuery, Parameters},
        common::{SortOrder, SortParams},
    },
    error::{storage::StorageError, StorageResult},
    ports::action::{ActionPageBounds, ActionRead, ActionReadError, ActionReader, ActionRows},
    web::input::{InputRetention, RequestInput},
};
use ng_gateway_models::{
    identity::{ActionId, DeviceId},
    query::PageWindowError,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Buffer, Shared},
};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteArguments, SqliteRow},
        Arguments, Row, Sqlite, Type, ValueRef,
    },
    ColumnTrait, ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, EntityTrait,
    PaginatorTrait, QueryFilter, QueryResult, RuntimeErr, TryGetError, TryGetable,
};
use serde_json::Error as JsonError;
use sqlx::{error as sqlx_error, types::Json, Error as SqlxError};
use std::mem::size_of;

/// The complete original ActionInfo projection in declaration order.
const SELECT: &str = "SELECT id,device_id,name,command,inputs,target FROM action";
/// The count uses the same filter and snapshot as the selected rows.
const COUNT: &str = "SELECT COUNT(*) FROM action";

/// Preserve native storage errors separately from capacity and invalid paging.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// Original query, acquisition or field error.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Actual receiving or native parameter backing exceeded the original domain.
    #[error("action receiving capacity exhausted")]
    Capacity,
    /// The observed count cannot be represented by the page metadata.
    #[error(transparent)]
    PageCount(#[from] PageWindowError),
}

impl From<DbErr> for ReadError {
    fn from(error: DbErr) -> Self {
        Self::Storage(StorageError::database(error))
    }
}

impl From<TextError> for ReadError {
    fn from(error: TextError) -> Self {
        match error {
            TextError::Database(error) => Self::Storage(StorageError::database(error)),
            TextError::Capacity => Self::Capacity,
        }
    }
}

/// Keep SQLx query errors in the original storage category.
fn database(error: SqlxError) -> ReadError {
    DbErr::Query(RuntimeErr::SqlxError(error.into())).into()
}

/// Preserve acquisition failures without changing the pool error category.
fn acquire(error: SqlxError) -> ReadError {
    match error {
        SqlxError::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        SqlxError::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
        other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
    }
    .into()
}

/// Reject unsupported row backends before borrowing selected SQLite data.
fn native(row: &QueryResult) -> Result<&SqliteRow, ReadError> {
    row.try_as_sqlite_row().ok_or_else(|| {
        DbErr::BackendNotSupported {
            db: "non-SQLite",
            ctx: "action receiving snapshot",
        }
        .into()
    })
}

/// Preserve immediate DbErr while deferring a required field's NULL.
fn deferred<T: TryGetable>(row: &QueryResult, column: &str) -> Result<Option<T>, ReadError> {
    match row.try_get_nullable("", column) {
        Ok(value) => Ok(Some(value)),
        Err(TryGetError::Null(_)) => Ok(None),
        Err(TryGetError::DbErr(error)) => Err(error.into()),
    }
}

/// Resolve a required NULL only after all original decoding attempts complete.
fn required<T>(value: Option<T>, column: &str) -> Result<T, ReadError> {
    value.ok_or_else(|| DbErr::from(TryGetError::Null(format!("{column:?}"))).into())
}

/// The first four original attempts keep required NULL deferred until typed inputs.
struct ActionPrefix<'a> {
    /// Required action id, deferred only for SQL NULL.
    pub id: Option<i32>,
    /// Required device id, deferred only for SQL NULL.
    pub device_id: Option<i32>,
    /// Borrowed required action name.
    pub name: Option<&'a str>,
    /// Borrowed required command name.
    pub command: Option<&'a str>,
}
/// All five original fields after native typed inputs and declaration-order NULL resolution.
struct ActionFields<'a> {
    /// Original action identity.
    pub id: i32,
    /// Original device identity.
    pub device_id: i32,
    /// Borrowed selected action name.
    pub name: &'a str,
    /// Borrowed selected command name.
    pub command: &'a str,
    /// Actual typed native Parameters, already admitted by the receiving helper.
    pub inputs: Parameters,
}
impl<'a> ActionPrefix<'a> {
    /// Resolve required SQL NULL in original derive order after every native attempt.
    fn finish(self, inputs: Option<Parameters>) -> Result<ActionFields<'a>, ReadError> {
        Ok(ActionFields {
            id: required(self.id, "id")?,
            device_id: required(self.device_id, "device_id")?,
            name: required(self.name, "name")?,
            command: required(self.command, "command")?,
            inputs: required(inputs, "inputs")?,
        })
    }
}
/// Borrow a complete selected row without exposing SQLx outside Repository.
pub(super) struct ActionRow<'a>(&'a QueryResult);
impl ActionRow<'_> {
    /// Finish the original complete decoder, then own all native model backing locally.
    pub(super) fn receive(
        &self,
        receiving: &Shared<DataLease>,
    ) -> Result<BackingOwner<Model, ByteLease>, ReadError> {
        let mut output = ByteLease::new(receiving.budget().clone());
        let prefix = self.prefix()?;
        let inputs = self
            .inputs_json()?
            .map(|bytes| parameters::receive(bytes, receiving, &mut output))
            .transpose()?;
        let fields = prefix.finish(inputs)?;
        let target = self.target(&mut output)?;
        let value = Model {
            id: fields.id,
            device_id: fields.device_id,
            name: native_text::copy(fields.name, &mut output)?,
            command: native_text::copy(fields.command, &mut output)?,
            inputs: StoredParameters(fields.inputs.0),
            target,
        };
        Ok(BackingOwner::new(value, output))
    }

    /// Bound the native typed target before materializing its owned vectors and strings.
    fn target(&self, output: &mut ByteLease) -> Result<Target, ReadError> {
        let text = required(native_text::text(self.0, "target")?, "target")?;
        if text.len() > 131072 {
            return Err(ReadError::Capacity);
        }
        let size = if text.len() < 64 {
            1024
        } else {
            text.len().saturating_mul(32)
        };
        let _peak = output.budget().reserve(size).ok_or(ReadError::Capacity)?;
        let value: Target =
            serde_json::from_str(text).map_err(|error| native_text::json_error("target", error))?;
        if !output.grow(value.0.retained_bytes()) {
            return Err(ReadError::Capacity);
        }
        Ok(value)
    }

    /// Preserve id/device/name/command DbErr precedence while deferring required NULL.
    fn prefix(&self) -> Result<ActionPrefix<'_>, ReadError> {
        Ok(ActionPrefix {
            id: deferred(self.0, "id")?,
            device_id: deferred(self.0, "device_id")?,
            name: native_text::text(self.0, "name")?,
            command: native_text::text(self.0, "command")?,
        })
    }
    /// Borrow final-field JSON using the exact original typed SQLx compatibility check.
    fn inputs_json(&self) -> Result<Option<&[u8]>, ReadError> {
        let row = native(self.0)?;
        let raw = row.try_get_raw("inputs").map_err(database)?;
        if raw.is_null() {
            return Ok(None);
        }
        if !<Option<Json<StoredParameters>> as Type<Sqlite>>::compatible(&raw.type_info()) {
            return Err(database(SqlxError::ColumnDecode {
                index: format!("{:?}", "inputs"),
                source: sqlx_error::mismatched_types::<Sqlite, Option<Json<StoredParameters>>>(
                    &raw.type_info(),
                ),
            }));
        }
        row.try_get_unchecked("inputs").map(Some).map_err(database)
    }
    /// Preserve the exact native serde diagnostic and original SQL column wrapper.
    pub(super) fn json_error(error: JsonError) -> StorageError {
        native_text::json_error("inputs", error)
    }
}

/// One owned SQL String is destroyed before its exact local backing receipt.
struct ActionSql {
    /// Application-owned SQL storage borrowed by the active fetch stream.
    text: String,
    /// Declared after text so its actual backing retires before admission.
    _credit: ByteLease,
}

impl ActionSql {
    /// Reserve actual query backing before allocating or appending any SQL text.
    fn new(original: &ByteBudget, bytes: usize) -> Result<Self, ReadError> {
        let credit = original.reserve(bytes).ok_or(ReadError::Capacity)?;
        let mut text = String::new();
        text.try_reserve_exact(bytes)
            .map_err(|_| ReadError::Capacity)?;
        if text.capacity() != bytes {
            return Err(ReadError::Capacity);
        }
        Ok(Self {
            text,
            _credit: credit,
        })
    }

    /// Build a fixed selection in one admitted String.
    fn selected(original: &ByteBudget, suffix: &str) -> Result<Self, ReadError> {
        let bytes = SELECT
            .len()
            .checked_add(suffix.len())
            .ok_or(ReadError::Capacity)?;
        let mut sql = Self::new(original, bytes)?;
        sql.text.push_str(SELECT);
        sql.text.push_str(suffix);
        Ok(sql)
    }

    /// Build only the fixed whitelist/filter syntax, keeping all caller values bound.
    fn page(
        original: &ByteBudget,
        params: &ActionPageQuery,
        count: bool,
    ) -> Result<Self, ReadError> {
        let prefix = if count { COUNT } else { SELECT };
        let filters = [
            (params.name.is_some(), "name LIKE ?"),
            (params.command.is_some(), "command = ?"),
            (params.device_id.is_some(), "device_id = ?"),
        ];
        let order = Self::order(&params.sort, false);
        let mut bytes = prefix.len();
        let mut first = true;
        for (present, clause) in filters {
            if present {
                let join = if first { " WHERE " } else { " AND " };
                bytes = bytes
                    .checked_add(join.len())
                    .and_then(|n| n.checked_add(clause.len()))
                    .ok_or(ReadError::Capacity)?;
                first = false;
            }
        }
        if !count {
            bytes = bytes
                .checked_add(" ORDER BY ".len())
                .and_then(|n| n.checked_add(order.len()))
                .and_then(|n| n.checked_add(" LIMIT ? OFFSET ?".len()))
                .ok_or(ReadError::Capacity)?;
        }
        let mut sql = Self::new(original, bytes)?;
        sql.text.push_str(prefix);
        first = true;
        for (present, clause) in filters {
            if present {
                sql.text.push_str(if first { " WHERE " } else { " AND " });
                sql.text.push_str(clause);
                first = false;
            }
        }
        if !count {
            sql.text.push_str(" ORDER BY ");
            sql.text.push_str(order);
            sql.text.push_str(" LIMIT ? OFFSET ?");
        }
        Ok(sql)
    }

    /// Build the exact by-device filter and its separate original sort default.
    fn by_device(original: &ByteBudget, sort: &SortParams) -> Result<Self, ReadError> {
        const FILTER: &str = " WHERE device_id = ? ORDER BY ";
        let order = Self::order(sort, true);
        let bytes = SELECT
            .len()
            .checked_add(FILTER.len())
            .and_then(|bytes| bytes.checked_add(order.len()))
            .ok_or(ReadError::Capacity)?;
        let mut sql = Self::new(original, bytes)?;
        sql.text.push_str(SELECT);
        sql.text.push_str(FILTER);
        sql.text.push_str(order);
        Ok(sql)
    }

    /// Preserve the original whitelist, ascending id tie and unknown/default id DESC.
    fn order(sort: &SortParams, by_device: bool) -> &'static str {
        match (
            sort.sort_by.as_deref(),
            sort.sort_order == Some(SortOrder::Desc),
        ) {
            (Some("name"), false) => "name ASC, id ASC",
            (Some("name"), true) => "name DESC, id ASC",
            (Some("id"), false) => "id ASC, id ASC",
            (Some("id"), true) => "id DESC, id ASC",
            _ if by_device => "name ASC, id ASC",
            _ => "id DESC",
        }
    }
}

/// Complete native rows and admitted reference storage for the four Info reads.
struct ActionSnapshot {
    /// Complete native rows and their admitted reference backing.
    rows: Buffer<QueryResult>,
    /// Fixed page metadata, present only for the page query.
    pagination: Option<ActionPageBounds>,
}

impl ActionSnapshot {
    /// Capture the count and filtered rows in one read transaction.
    async fn page(
        db: DatabaseConnection,
        params: ActionPageQuery,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        let window = params.window;
        let page_size = window.page_size();
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        let (total, rows) = ReadSnapshot::page(connection, database, async |snapshot| {
            let total = {
                let sql = ActionSql::page(original, &params, true)?;
                let arguments = Self::arguments(&params, None, original)?;
                let rows = Self::select_rows(snapshot, original, sql, arguments).await?;
                if rows.len() != 1 {
                    return Err(database(SqlxError::Protocol(
                        "action count snapshot is not singular".into(),
                    )));
                }
                let row = rows.first().ok_or_else(|| {
                    database(SqlxError::Protocol(
                        "action count snapshot lost its row".into(),
                    ))
                })?;
                let count: i64 = row.try_get_by_index(0)?;
                u64::try_from(count).map_err(|_| DbErr::Type("negative action count".into()))?
            };
            let sql = ActionSql::page(original, &params, false)?;
            let arguments = Self::arguments(
                &params,
                Some((i64::from(page_size), window.offset())),
                original,
            )?;
            let rows = Self::select_rows(snapshot, original, sql, arguments).await?;
            Ok((total, rows))
        })
        .await?;
        Ok(Self {
            rows,
            pagination: Some(ActionPageBounds {
                total,
                pages: window.page_count(total)?,
                page: window.page(),
                page_size,
            }),
        })
    }

    /// Preserve the complete original list in id ASC order.
    async fn list(
        db: DatabaseConnection,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let sql = ActionSql::selected(original, " ORDER BY id ASC")?;
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        let rows = Self::read_rows(&db, original, sql, arguments).await?;
        Ok(Self {
            rows,
            pagination: None,
        })
    }

    /// Distinguish an absent id from a persisted field failure decoded by Web later.
    async fn detail(
        db: DatabaseConnection,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<Self>, ReadError> {
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let sql = ActionSql::selected(original, " WHERE id = ? LIMIT 1")?;
        let arguments = Self::id_argument(original, id)?;
        let rows = Self::read_rows(&db, original, sql, arguments).await?;
        Ok((!rows.is_empty()).then_some(Self {
            rows,
            pagination: None,
        }))
    }

    /// Read all matching actions without checking whether the parent device exists.
    async fn by_device(
        db: DatabaseConnection,
        device_id: i32,
        sort: SortParams,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        Self::sqlite(&db)?;
        let original = receiving.budget();
        let sql = ActionSql::by_device(original, &sort)?;
        let arguments = Self::id_argument(original, device_id)?;
        let rows = Self::read_rows(&db, original, sql, arguments).await?;
        Ok(Self {
            rows,
            pagination: None,
        })
    }

    /// Borrow rows until the selected snapshot's native receipts retire.
    fn rows(&self) -> impl ExactSizeIterator<Item = ActionRow<'_>> {
        self.rows.iter().map(ActionRow)
    }

    /// Create a native argument receipt in the actual original receiving domain.
    fn argument_owner(original: &ByteBudget) -> Result<Shared<DataLease>, ReadError> {
        Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ReadError::Capacity)
    }

    /// Own the identifier through actual SQLite execution.
    fn id_argument(original: &ByteBudget, id: i32) -> Result<SqliteArguments, ReadError> {
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        owner
            .grow(size_of::<i32>())
            .map_err(|_| ReadError::Capacity)?;
        arguments
            .add(id)
            .map_err(SqlxError::Encode)
            .map_err(database)?;
        Ok(arguments)
    }

    /// Own every selected SQL parameter before passing it to the native worker.
    fn arguments(
        params: &ActionPageQuery,
        paging: Option<(i64, i64)>,
        original: &ByteBudget,
    ) -> Result<SqliteArguments, ReadError> {
        let owner = Self::argument_owner(original)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        arguments.reserve(5, 0);
        for (text, fuzzy) in [
            (params.name.as_deref(), true),
            (params.command.as_deref(), false),
        ] {
            if let Some(text) = text {
                let bytes = text
                    .len()
                    .checked_add(if fuzzy { 2 } else { 0 })
                    .ok_or(ReadError::Capacity)?;
                owner.grow(bytes).map_err(|_| ReadError::Capacity)?;
                let mut value = String::new();
                value
                    .try_reserve_exact(bytes)
                    .map_err(|_| ReadError::Capacity)?;
                if value.capacity() != bytes {
                    return Err(ReadError::Capacity);
                }
                if fuzzy {
                    value.push('%');
                }
                value.push_str(text);
                if fuzzy {
                    value.push('%');
                }
                arguments
                    .add(value)
                    .map_err(SqlxError::Encode)
                    .map_err(database)?;
            }
        }
        if let Some(device_id) = params.device_id {
            owner
                .grow(size_of::<i32>())
                .map_err(|_| ReadError::Capacity)?;
            arguments
                .add(device_id)
                .map_err(SqlxError::Encode)
                .map_err(database)?;
        }
        if let Some((page_size, offset)) = paging {
            owner
                .grow(2 * size_of::<i64>())
                .map_err(|_| ReadError::Capacity)?;
            arguments
                .add(page_size)
                .map_err(SqlxError::Encode)
                .map_err(database)?;
            arguments
                .add(offset)
                .map_err(SqlxError::Encode)
                .map_err(database)?;
        }
        Ok(arguments)
    }

    /// Guard the public SQLite getter rather than panicking for unsupported backends.
    fn sqlite(db: &DatabaseConnection) -> Result<(), ReadError> {
        if matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            Ok(())
        } else {
            Err(DbErr::BackendNotSupported {
                db: "non-SQLite",
                ctx: "action receiving snapshot",
            }
            .into())
        }
    }

    /// Drain every result and completion before exposing native rows for field decoding.
    async fn read_rows(
        db: &DatabaseConnection,
        original: &ByteBudget,
        sql: ActionSql,
        arguments: SqliteArguments,
    ) -> Result<Buffer<QueryResult>, ReadError> {
        let connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        ReadSnapshot::statement(connection, database, async |snapshot| {
            Self::select_rows(snapshot, original, sql, arguments).await
        })
        .await
    }

    async fn select_rows(
        snapshot: &mut ReadSnapshot<'_>,
        original: &ByteBudget,
        sql: ActionSql,
        arguments: SqliteArguments,
    ) -> Result<Buffer<QueryResult>, ReadError> {
        snapshot
            .rows(
                original,
                sqlx::AssertSqlSafe(sql.text.as_str()),
                arguments,
                || ReadError::Capacity,
                database,
                "action snapshot did not produce exactly one completion",
            )
            .await
    }
}

/// The installed pool owns both complete receiving and the management row projection.
pub struct SqliteActionReader {
    db: DatabaseConnection,
}

impl SqliteActionReader {
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Admit and decode all five stored fields before projecting the control device.
    pub async fn control_device_id(
        &self,
        id: ActionId,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<DeviceId>, ReadError> {
        let received = receive_by_id(&self.db, id.into(), receiving).await?;
        received
            .map(|action| {
                DeviceId::try_from(action.device_id).map_err(|_| {
                    ReadError::from(DbErr::Type("invalid action device identity".into()))
                })
            })
            .transpose()
    }
}

/// Read and receive all five persisted fields before exposing even a scalar projection.
pub(crate) async fn receive_by_id(
    db: &DatabaseConnection,
    id: i32,
    receiving: &Shared<DataLease>,
) -> Result<Option<BackingOwner<Model, ByteLease>>, ReadError> {
    let Some(snapshot) = ActionSnapshot::detail(db.clone(), id, receiving).await? else {
        return Ok(None);
    };
    let value = snapshot
        .rows()
        .next()
        .ok_or_else(|| DbErr::Type("action detail snapshot lost its row".into()))?
        .receive(receiving)?;
    Ok(Some(value))
}

#[async_trait(?Send)]
impl ActionReader for SqliteActionReader {
    async fn command_exists(
        &self,
        device_id: i32,
        command: &str,
        excluded: Option<i32>,
    ) -> StorageResult<bool> {
        let query = match excluded {
            Some(id) => Action::find().filter(ActionColumn::Id.ne(id)),
            None => Action::find(),
        };
        let count = query
            .filter(ActionColumn::DeviceId.eq(device_id))
            .filter(ActionColumn::Command.eq(command))
            .count(&self.db)
            .await
            .map_err(StorageError::database)?;
        Ok(count > 0)
    }

    async fn ids_by_device(
        &self,
        request: RequestInput<i32>,
    ) -> Result<RequestInput<Vec<i32>>, ActionReadError> {
        const QUERY: &str = "SELECT id FROM action WHERE device_id = ? ORDER BY id ASC";
        ActionSnapshot::sqlite(&self.db)?;
        let receiving = request.storage_credit();
        let original = receiving.budget();
        let mut sql = ActionSql::new(original, QUERY.len())?;
        sql.text.push_str(QUERY);
        let arguments = ActionSnapshot::id_argument(original, *request)?;
        let rows = ActionSnapshot::read_rows(&self.db, original, sql, arguments).await?;
        request.check().map_err(|_| ActionReadError::Capacity)?;
        let mut ids = Buffer::try_with_capacity(original, rows.len())
            .map_err(|_| ActionReadError::Capacity)?;
        for row in rows.iter() {
            let id = row.try_get::<i32>("", "id").map_err(ReadError::from)?;
            ids.try_push_with(|| id)
                .map_err(|_| ActionReadError::Capacity)?;
        }
        drop(rows);
        let ids = ids
            .transfer(receiving)
            .map_err(|_| ActionReadError::Capacity)?;
        request.check().map_err(|_| ActionReadError::Capacity)?;
        Ok(request.map(|_| ids))
    }

    async fn read(
        &self,
        selection: ActionRead,
        retention: &InputRetention,
        consume: &mut dyn for<'rows> FnMut(Option<&'rows dyn ActionRows>),
    ) -> Result<(), ActionReadError> {
        let receiving = retention.storage_credit();
        let db = self.db.clone();
        let snapshot = match selection {
            ActionRead::Page(query) => Some(ActionSnapshot::page(db, query, receiving).await?),
            ActionRead::List => Some(ActionSnapshot::list(db, receiving).await?),
            ActionRead::Detail(id) => ActionSnapshot::detail(db, id, receiving).await?,
            ActionRead::ByDevice { device_id, sort } => {
                Some(ActionSnapshot::by_device(db, device_id, sort, receiving).await?)
            }
        };
        let rows = snapshot.map(|snapshot| SelectedActionRows {
            snapshot,
            receiving,
        });
        consume(rows.as_ref().map(|rows| rows as &dyn ActionRows));
        Ok(())
    }
}

struct SelectedActionRows<'a> {
    snapshot: ActionSnapshot,
    receiving: &'a Shared<DataLease>,
}

impl ActionRows for SelectedActionRows<'_> {
    fn pagination(&self) -> Option<ActionPageBounds> {
        self.snapshot.pagination
    }

    fn fields_at(&self, index: usize) -> Option<Result<ActionInfo, ActionReadError>> {
        let row = ActionRow(self.snapshot.rows.get(index)?);
        let received = row.receive(self.receiving).map_err(ActionReadError::from);
        Some(received.and_then(|received| {
            let value = received.map(|model| ActionInfo {
                id: model.id,
                device_id: model.device_id,
                name: model.name,
                command: model.command,
                inputs: Parameters(model.inputs.0),
                target: model.target.0,
            });
            value
                .transfer(self.receiving)
                .map_err(|_| ActionReadError::Capacity)
        }))
    }
}

impl From<ReadError> for ActionReadError {
    fn from(error: ReadError) -> Self {
        match error {
            ReadError::Storage(error) => Self::Storage(error),
            ReadError::Capacity => Self::Capacity,
            ReadError::PageCount(error) => Self::PageCount(error),
        }
    }
}
