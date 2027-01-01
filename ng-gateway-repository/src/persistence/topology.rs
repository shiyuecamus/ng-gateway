//! SQLite mutation pages share one variable, payload and work budget. All pages
//! use the caller's writer transaction. Only topology entity columns form SQL.

use super::{
    action::{
        self, ActiveModel as ActionActiveModel, Column as ActionColumn, Entity as ActionEntity,
        Model as ActionModel,
    },
    channel,
    device::{
        self, ActiveModel as DeviceActiveModel, Column as DeviceColumn, Entity as DeviceEntity,
        Model as DeviceModel,
    },
    point::{
        self, ActiveModel as PointActiveModel, Column as PointColumn, Entity as PointEntity,
        Model as PointModel,
    },
};
use ng_gateway_domain::error::{
    storage::{StorageError, WriterError},
    NGError, NGResult, StorageResult,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr,
    EntityTrait, IdenStatic, IntoActiveModel, Iterable, QueryFilter, Statement, Value, Values,
};
use serde::Serialize;
use std::{
    io::{Result as StdResult, Write},
    iter, mem,
};

/// The connection factory only lowers SQLITE_LIMIT_LENGTH. Query this SQLite
/// build's variable ceiling and independently cap the statement scratch space.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    variables: usize,
    bytes: usize,
    work: usize,
}

impl Limits {
    pub(crate) async fn read(
        db: &DatabaseTransaction,
        bytes: usize,
        work: usize,
    ) -> StorageResult<Self> {
        let row = db.query_one_raw(Statement::from_string(DatabaseBackend::Sqlite,
            "SELECT CAST(substr(compile_options,length('MAX_VARIABLE_NUMBER=')+1) AS INTEGER) AS slots
             FROM pragma_compile_options WHERE compile_options GLOB 'MAX_VARIABLE_NUMBER=[0-9]*' LIMIT 1"
        )).await.map_err(StorageError::database)?
            .ok_or_else(|| StorageError::database(DbErr::Custom("SQLite variable limit unavailable".into())))?;
        let variables = usize::try_from(
            row.try_get::<i64>("", "slots")
                .map_err(StorageError::database)?,
        )
        .map_err(|_| WriterError::TooLarge)?;
        let limits = Self {
            variables: variables.min(900),
            bytes,
            work,
        };
        limits.rows(0, 1)?;
        Ok(limits)
    }

    fn rows(self, fixed: usize, width: usize) -> StorageResult<usize> {
        self.variables
            .checked_sub(fixed)
            .and_then(|n| n.checked_div(width))
            .map(|n| n.min(self.work).min(self.bytes / size_of::<i64>()))
            .filter(|n| *n > 0)
            .ok_or(WriterError::TooLarge.into())
    }

    /// A statement can exceed the normal scratch page only for an individually
    /// admitted row. Never use a clamped minimum of one for an inadmissible row.
    fn fits(self, used: usize, row: usize) -> StorageResult<bool> {
        if row > self.bytes {
            return Err(WriterError::TooLarge.into());
        }
        Ok(used == 0
            || used
                .checked_add(row)
                .is_some_and(|n| n <= self.bytes.min(1024 * 1024)))
    }
}

#[derive(Default)]
struct Measure(usize);
impl Write for Measure {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

fn encoded(value: &impl Serialize) -> StorageResult<usize> {
    let mut size = Measure::default();
    serde_json::to_writer(&mut size, value).map_err(StorageError::database)?;
    Ok(size.0)
}

pub(crate) trait InsertRow: ActiveModelTrait {
    const TABLE: &'static str;
    /// Variable payloads only. Scalar bindings are charged separately.
    fn payload(&self) -> StorageResult<usize>;
}

impl InsertRow for PointActiveModel {
    const TABLE: &'static str = "point";
    fn payload(&self) -> StorageResult<usize> {
        // Two tagged i128 endpoints each require at most 42 ASCII bytes.
        Ok(self.name.try_as_ref().map_or(0, String::len)
            + self.key.try_as_ref().map_or(0, String::len)
            + self
                .unit
                .try_as_ref()
                .and_then(Option::as_ref)
                .map_or(0, String::len)
            + 84
            + self
                .driver_config
                .try_as_ref()
                .map(encoded)
                .transpose()?
                .unwrap_or(0))
    }
}

impl InsertRow for DeviceActiveModel {
    const TABLE: &'static str = "device";
    fn payload(&self) -> StorageResult<usize> {
        Ok(self.device_name.try_as_ref().map_or(0, String::len)
            + self.device_type.try_as_ref().map_or(0, String::len)
            + self
                .driver_config
                .try_as_ref()
                .and_then(Option::as_ref)
                .map(encoded)
                .transpose()?
                .unwrap_or(0))
    }
}

impl InsertRow for ActionActiveModel {
    const TABLE: &'static str = "action";
    fn payload(&self) -> StorageResult<usize> {
        Ok(self.name.try_as_ref().map_or(0, String::len)
            + self.command.try_as_ref().map_or(0, String::len)
            + self
                .inputs
                .try_as_ref()
                .map(encoded)
                .transpose()?
                .unwrap_or(0)
            + self
                .target
                .try_as_ref()
                .map(encoded)
                .transpose()?
                .unwrap_or(0))
    }
}

pub(crate) struct Batch<'a> {
    pub(crate) db: &'a DatabaseTransaction,
    pub(crate) limits: Limits,
}

pub(crate) fn footprint(entity: &'static str, rows: usize, affected: u64) -> StorageResult<()> {
    let expected = u64::try_from(rows).map_err(|_| WriterError::TooLarge)?;
    if affected != expected {
        return Err(StorageError::UnexpectedMutationCount {
            entity,
            expected,
            affected,
        });
    }
    Ok(())
}

impl<'a> Batch<'a> {
    pub(crate) async fn new(
        db: &'a DatabaseTransaction,
        bytes: usize,
        work: usize,
    ) -> StorageResult<Self> {
        Ok(Self {
            db,
            limits: Limits::read(db, bytes, work).await?,
        })
    }

    /// SeaORM inserts all declared entity columns, including nullable fields.
    pub(crate) async fn insert<A: InsertRow>(&self, rows: Vec<A>) -> StorageResult<u64> {
        if rows.is_empty() {
            return Ok(0);
        }
        let width = <A::Entity as EntityTrait>::Column::iter().count();
        let limit = self.limits.rows(0, width)?;
        let total = u64::try_from(rows.len()).map_err(|_| WriterError::TooLarge)?;
        let mut page = Vec::with_capacity(limit.min(rows.len()));
        let mut used = 0;
        for row in rows {
            let size = row
                .payload()?
                .checked_add(width * size_of::<i64>())
                .ok_or(WriterError::TooLarge)?;
            if !self.limits.fits(used, size)? || page.len() == limit {
                self.insert_page(&mut page).await?;
                used = 0;
            }
            page.push(row);
            used += size;
        }
        self.insert_page(&mut page).await?;
        Ok(total)
    }

    async fn insert_page<A: InsertRow>(&self, rows: &mut Vec<A>) -> StorageResult<()> {
        let count = rows.len();
        let affected = A::Entity::insert_many(rows.drain(..))
            .exec_without_returning(self.db)
            .await
            .map_err(StorageError::database)?;
        footprint(A::TABLE, count, affected)
    }

    async fn delete<E: EntityTrait>(
        &self,
        table: &'static str,
        column: E::Column,
        ids: &[i32],
        exact: bool,
    ) -> StorageResult<()> {
        for page in ids.chunks(self.limits.rows(0, 1)?) {
            let result = E::delete_many()
                .filter(column.is_in(page.iter().copied()))
                .exec(self.db)
                .await
                .map_err(StorageError::database)?;
            if exact {
                footprint(table, page.len(), result.rows_affected)?;
            }
        }
        Ok(())
    }

    /// The same writer snapshot that proved the topology revision must reject
    /// pending feedback before the first child deletion, including parent cascades.
    async fn guard_feedback(&self, ids: &[i32], scope: Removal) -> NGResult<()> {
        for page in ids.chunks(self.limits.rows(0, 1)?) {
            let binds = placeholders(page.len());
            let predicate = match scope {
                Removal::Point => format!("point_id IN ({binds})"),
                Removal::Device => format!("point_id IN (SELECT id FROM point WHERE device_id IN ({binds}))"),
                Removal::Channel => format!("point_id IN (SELECT p.id FROM point p JOIN device d ON d.id=p.device_id WHERE d.channel_id IN ({binds}))"),
            };
            let sql = format!("SELECT 1 FROM operation_feedback WHERE {predicate} AND verdict IN ('waiting','pending') LIMIT 1");
            if self
                .db
                .query_one_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Sqlite,
                    sql,
                    page.iter().copied().map(Value::from),
                ))
                .await
                .map_err(StorageError::database)?
                .is_some()
            {
                return Err(NGError::ConfigurationConflict(
                    "pending feedback still refers to a selected point".into(),
                ));
            }
        }
        Ok(())
    }

    pub(crate) async fn remove(
        &self,
        points: &[i32],
        actions: &[i32],
        devices: &[i32],
    ) -> NGResult<()> {
        self.guard_feedback(points, Removal::Point).await?;
        self.guard_feedback(devices, Removal::Device).await?;
        self.delete::<PointEntity>("point", PointColumn::Id, points, true)
            .await?;
        self.delete::<ActionEntity>("action", ActionColumn::Id, actions, true)
            .await?;
        self.delete::<PointEntity>("point", PointColumn::DeviceId, devices, false)
            .await?;
        self.delete::<ActionEntity>("action", ActionColumn::DeviceId, devices, false)
            .await?;
        self.delete::<DeviceEntity>("device", DeviceColumn::Id, devices, true)
            .await?;
        Ok(())
    }

    pub(crate) async fn remove_channel_children(&self, id: i32) -> NGResult<()> {
        self.guard_feedback(&[id], Removal::Channel).await?;
        for sql in [
            "DELETE FROM point WHERE device_id IN (SELECT id FROM device WHERE channel_id=?)",
            "DELETE FROM action WHERE device_id IN (SELECT id FROM device WHERE channel_id=?)",
            "DELETE FROM device WHERE channel_id=?",
        ] {
            self.db
                .execute_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Sqlite,
                    sql,
                    [id.into()],
                ))
                .await
                .map_err(StorageError::database)?;
        }
        Ok(())
    }
}

enum Removal {
    Point,
    Device,
    Channel,
}

fn placeholders(width: usize) -> String {
    iter::repeat_n("?", width).collect::<Vec<_>>().join(",")
}

/// Only directly compared business fields can enter the SET list. The mask is
/// internal to this process. The durable preview digest covers the actual row.
#[derive(Serialize)]
#[serde(transparent)]
pub(crate) struct Edit<M> {
    pub(crate) row: M,
    #[serde(skip)]
    fields: u32,
}

macro_rules! changes {
    ($table:ident, $( $field:ident => $column:ident ),+ $(,)?) => {
        impl $table::Model {
            pub(crate) fn edit(self, prior: &Self) -> Edit<Self> {
                let mut fields = 0_u32;
                $(if self.$field != prior.$field {
                    fields |= 1_u32 << $table::Column::$column as u32;
                })+
                Edit { row: self, fields }
            }
        }

        impl Edit<$table::Model> {
            pub(crate) fn active(self) -> $table::ActiveModel {
                let mut row: $table::ActiveModel = self.row.into_active_model();
                $(if self.fields & (1_u32 << $table::Column::$column as u32) != 0 {
                    row.$field.reset();
                })+
                row
            }
        }
    };
}

changes!(channel, driver_id => DriverId, name => Name, collection_type => CollectionType,
    period => Period, report_type => ReportType, status => Status,
    connection_policy => ConnectionPolicy, driver_config => DriverConfig);
changes!(device, channel_id => ChannelId, device_name => DeviceName, device_type => DeviceType,
    status => Status, driver_config => DriverConfig);
changes!(point, device_id => DeviceId, name => Name, key => Key, r#type => Type,
    data_type => DataType, access_mode => AccessMode, unit => Unit, min_value => MinValue,
    max_value => MaxValue, transform_data_type => TransformDataType, transform_scale => TransformScale,
    transform_offset => TransformOffset, transform_negate => TransformNegate, driver_config => DriverConfig);
changes!(action, device_id => DeviceId, name => Name, command => Command,
    inputs => Inputs, target => Target);

/// Original point, device and action identifiers are unique in an admitted
/// projection. Rechecking the footprint in the writer detects a missed row
/// even if a trigger discards one of the updates.
impl Batch<'_> {
    pub(crate) async fn update<M, A>(
        &self,
        table: &'static str,
        mut changes: Vec<Edit<M>>,
        project: fn(Edit<M>) -> A,
    ) -> StorageResult<()>
    where
        M: Send,
        A: ActiveModelTrait,
    {
        changes.retain(|edit| edit.fields != 0);
        changes.sort_unstable_by_key(|edit| edit.fields);
        let mut remaining = changes.into_iter().peekable();
        while let Some(first) = remaining.next() {
            let shape = first.fields;
            let mut first = project(first);
            if remaining.peek().is_none_or(|next| next.fields != shape) {
                A::Entity::update(first)
                    .exec_without_returning(self.db)
                    .await
                    .map_err(StorageError::database)?;
                continue;
            }
            let columns = <A::Entity as EntityTrait>::Column::iter()
                .filter(|column| column.as_str() == "id" || first.get(*column).is_set())
                .collect::<Vec<_>>();
            if columns.first().is_none_or(|column| column.as_str() != "id")
                || columns.len() != shape.count_ones() as usize + 1
            {
                return Err(StorageError::database(DbErr::Custom(
                    "invalid topology edit columns".into(),
                )));
            }
            let width = columns.len();
            let mut window = ValuesPage::new(self, width, 0)?;
            let names = columns
                .iter()
                .map(|c| format!("\"{}\"", c.as_str()))
                .collect::<Vec<_>>();
            let set = names
                .iter()
                .skip(1)
                .map(|name| format!("{name}=patch.{name}"))
                .collect::<Vec<_>>()
                .join(",");
            let prefix = format!("WITH patch({}) AS (VALUES ", names.join(","));
            let suffix =
                format!(") UPDATE \"{table}\" SET {set} FROM patch WHERE \"{table}\".id=patch.id");
            let mut row = Vec::with_capacity(width);
            loop {
                for &column in &columns {
                    let value = first.take(column).into_value().ok_or_else(|| {
                        StorageError::database(DbErr::Custom("missing changed field".into()))
                    })?;
                    row.push(sql_value(value)?);
                }
                if !window.can_append(&row)? {
                    window.execute(table, &prefix, &suffix).await?;
                }
                window.append(&mut row);
                let Some(next) = remaining.next_if(|next| next.fields == shape) else {
                    break;
                };
                first = project(next);
            }
            window.execute(table, &prefix, &suffix).await?;
        }
        Ok(())
    }
}

/// SQLite stores these JSON fields as UTF-8 text. Bind the same bytes whose
/// size was checked, without asking SQLx to repeat the JSON conversion.
fn sql_value(value: Value) -> StorageResult<Value> {
    match value {
        Value::Json(Some(input)) => Ok(Value::String(Some(
            serde_json::to_string(&input).map_err(StorageError::database)?,
        ))),
        value => Ok(value),
    }
}

/// A bounded relation of SQL parameters without a temporary table or a
/// per-connection schema. Column names are constant or generated by SeaORM.
pub(crate) struct ValuesPage<'a> {
    db: &'a DatabaseTransaction,
    limits: Limits,
    rows: usize,
    width: usize,
    max_rows: usize,
    used: usize,
    values: Vec<Value>,
}

impl<'a> ValuesPage<'a> {
    pub(crate) fn new(batch: &Batch<'a>, width: usize, fixed: usize) -> StorageResult<Self> {
        let max_rows = batch.limits.rows(fixed, width)?;
        Ok(Self {
            db: batch.db,
            limits: batch.limits,
            rows: 0,
            width,
            max_rows,
            used: 0,
            values: Vec::new(),
        })
    }

    pub(crate) fn can_append(&self, row: &[Value]) -> StorageResult<bool> {
        if row.len() != self.width {
            return Err(StorageError::database(DbErr::Custom(
                "invalid mutation row width".into(),
            )));
        }
        Ok(self.limits.fits(self.used, binding_bytes(row))? && self.rows < self.max_rows)
    }

    pub(crate) fn append(&mut self, row: &mut Vec<Value>) {
        if self.values.capacity() == 0 {
            self.values.reserve_exact(self.max_rows * self.width);
        }
        self.used += binding_bytes(row);
        self.rows += 1;
        self.values.append(row);
    }

    /// The prior set may be empty or have several grants. Only targets the
    /// operator explicitly replaced can retire authority. The primary key
    /// prefix is complete for both relations.
    pub(crate) async fn remove_access(&mut self) -> StorageResult<()> {
        if self.rows == 0 {
            return Ok(());
        }
        if self.width != 3 {
            return Err(WriterError::TooLarge.into());
        }
        let keys = iter::repeat_n("(?,?,?)", self.rows)
            .collect::<Vec<_>>()
            .join(",");
        for table in ["control_exposure", "feedback_definition"] {
            let statement=Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                format!("DELETE FROM {table} WHERE (device_id,target_kind,target_id) IN (VALUES {keys})"),
                self.values.iter().cloned());
            self.db
                .execute_raw(statement)
                .await
                .map_err(StorageError::database)?;
        }
        self.values.clear();
        self.used = 0;
        self.rows = 0;
        Ok(())
    }

    pub(crate) async fn execute(
        &mut self,
        table: &'static str,
        prefix: &str,
        suffix: &str,
    ) -> StorageResult<()> {
        if self.rows == 0 {
            return Ok(());
        }
        let tuple = format!("({})", placeholders(self.width));
        let rows = iter::repeat_n(tuple.as_str(), self.rows)
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("{prefix}{rows}{suffix}");
        // Transfer the admitted array itself. Draining it into another
        // collection would keep two binding pages live through SQLite.
        let statement = Statement {
            db_backend: DatabaseBackend::Sqlite,
            sql,
            values: Some(Values(mem::take(&mut self.values))),
        };
        let result = self
            .db
            .execute_raw(statement)
            .await
            .map_err(StorageError::database)?;
        footprint(table, self.rows, result.rows_affected())?;
        self.used = 0;
        self.rows = 0;
        Ok(())
    }
}

fn binding_bytes(row: &[Value]) -> usize {
    row.iter()
        .map(|v| match v {
            Value::String(Some(text)) => text.len(),
            Value::Bytes(Some(bytes)) => bytes.len(),
            _ => size_of::<i64>(),
        })
        .sum()
}
/// The approved projection supplies identical rows to the runtime validator and
/// the writer. Only changed values participate in generated UPDATE statements.
#[derive(Default, Serialize)]
pub(crate) struct Members {
    pub devices: Vec<DeviceModel>,
    pub edited_devices: Vec<Edit<DeviceModel>>,
    pub removed_devices: Vec<i32>,
    pub removed_actions: Vec<i32>,
    pub edited_actions: Vec<Edit<ActionModel>>,
    pub added: Vec<PointModel>,
    pub edited: Vec<Edit<PointModel>>,
    pub removed: Vec<i32>,
    pub actions: Vec<ActionModel>,
}

impl Members {
    pub(crate) async fn write(self, batch: &Batch<'_>) -> NGResult<()> {
        batch
            .remove(&self.removed, &self.removed_actions, &self.removed_devices)
            .await?;
        batch
            .update("device", self.edited_devices, Edit::<DeviceModel>::active)
            .await?;
        batch
            .insert(
                self.devices
                    .into_iter()
                    .map(IntoActiveModel::into_active_model)
                    .collect(),
            )
            .await?;
        batch
            .update("action", self.edited_actions, Edit::<ActionModel>::active)
            .await?;
        batch
            .update("point", self.edited, Edit::<PointModel>::active)
            .await?;
        batch
            .insert(
                self.added
                    .into_iter()
                    .map(IntoActiveModel::into_active_model)
                    .collect(),
            )
            .await?;
        batch
            .insert(
                self.actions
                    .into_iter()
                    .map(IntoActiveModel::into_active_model)
                    .collect(),
            )
            .await?;
        Ok(())
    }
}
