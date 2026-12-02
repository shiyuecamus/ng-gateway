//! Original Driver ActiveModel query semantics with concrete native data ownership.
use super::{changed_value, read::DriverRow, DriverMutationError, DriverRepository};
use crate::{
    control_operation::{native::AuditArguments, ControlError},
    persistence::driver::{ActiveModel, Column, Entity, Model},
};
use ng_gateway_domain::{
    domain::driver::DriverArtifactIdentity, error::storage::StorageError, json_copy,
    ports::driver_read::DriverReadError,
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use sea_orm::{
    sea_query::Query, ActiveValue, ColumnTrait, ConnectionTrait, DatabaseBackend,
    DatabaseTransaction, DbErr, EntityTrait, Iterable, QueryTrait, Statement, Value,
};

/// Fixed sixteen-column SQL contains only trusted identifiers and placeholders.
/// 8KiB covers the original builder's old/new String-capacity peak; no payload is interpolated.
const SQL_WORK: usize = 8 * 1024;

/// Preserve original DriverMutationError::Database instead of nesting native DB failures.
pub(super) fn native_error(error: ControlError) -> DriverMutationError {
    match error {
        ControlError::Database(error) => DriverMutationError::Database(error),
        error => DriverMutationError::Control(error),
    }
}
/// Keep complete model decoder categories while introducing only explicit receiving refusal.
fn read_error(error: DriverReadError) -> DriverMutationError {
    match error {
        DriverReadError::Storage(StorageError::DBError(error)) => match error.downcast::<DbErr>() {
            Ok(error) => DriverMutationError::Database(*error),
            Err(error) => {
                DriverMutationError::Database(DbErr::Type(StorageError::DBError(error).to_string()))
            }
        },
        DriverReadError::Capacity => DriverMutationError::Control(ControlError::ReceivingCapacity),
        other => DriverMutationError::Database(DbErr::Type(other.to_string())),
    }
}

impl DriverRepository {
    /// Read the same complete original model on the actual caller's locked transaction.
    pub(super) async fn read_transaction(
        transaction: &DatabaseTransaction,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<BackingOwner<Model, ByteLease>>, DriverMutationError> {
        let mut args = AuditArguments::new(receiving)?;
        args.int(id)?;
        let Some(row)=args.one(transaction,"SELECT id,name,description,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata,created_at,updated_at FROM driver WHERE id=? LIMIT 1").await.map_err(native_error)? else{return Ok(None);};
        DriverRow::new(&row, receiving)
            .receive()
            .map(Some)
            .map_err(read_error)
    }
}

/// Admit each actual native identity String clone before the original validation occurs.
pub(super) fn artifact(
    driver: &ActiveModel,
    previous: &Model,
    receiving: &Shared<DataLease>,
) -> Result<BackingOwner<DriverArtifactIdentity, ByteLease>, DriverMutationError> {
    let fields = [
        changed_value(&driver.checksum, &previous.checksum),
        changed_value(&driver.driver_type, &previous.driver_type),
        changed_value(&driver.version, &previous.version),
        changed_value(&driver.boot_contract, &previous.boot_contract),
        changed_value(&driver.sdk_version, &previous.sdk_version),
    ];
    let bytes = fields
        .iter()
        .try_fold(0usize, |n, s| n.checked_add(s.len()))
        .ok_or(ControlError::ReceivingCapacity)?;
    let credit = receiving
        .budget()
        .reserve(bytes)
        .ok_or(ControlError::ReceivingCapacity)?;
    Ok(BackingOwner::new(
        DriverArtifactIdentity {
            checksum: fields[0].clone(),
            driver_type: fields[1].clone(),
            version: fields[2].clone(),
            boot_contract: fields[3].clone(),
            sdk_version: fields[4].clone(),
            os_type: (*changed_value(&driver.os_type, &previous.os_type)).into(),
            os_arch: (*changed_value(&driver.os_arch, &previous.os_arch)).into(),
            size: *changed_value(&driver.size, &previous.size),
        },
        credit,
    ))
}

/// Borrow either native ActiveValue without cloning its application payload.
fn value<T: Into<Value>>(value: &ActiveValue<T>) -> Option<&T> {
    match value {
        ActiveValue::Set(value) | ActiveValue::Unchanged(value) => Some(value),
        ActiveValue::NotSet => None,
    }
}

/// Fund original ActiveModel::get/query/Statement clone peaks before the upstream builder runs.
fn work(
    driver: &ActiveModel,
    receiving: &Shared<DataLease>,
) -> Result<ByteLease, DriverMutationError> {
    let text = [
        value(&driver.name).map(String::as_str),
        value(&driver.description).and_then(|v| v.as_deref()),
        value(&driver.driver_type).map(String::as_str),
        value(&driver.version).map(String::as_str),
        value(&driver.boot_contract).map(String::as_str),
        value(&driver.sdk_version).map(String::as_str),
        value(&driver.path).map(String::as_str),
        value(&driver.checksum).map(String::as_str),
    ]
    .into_iter()
    .flatten()
    .try_fold(0usize, |n, s| n.checked_add(s.len()))
    .and_then(|n| n.checked_mul(3))
    .and_then(|n| n.checked_add(SQL_WORK))
    .ok_or(ControlError::ReceivingCapacity)?;
    let mut credit = if let Some(metadata) = value(&driver.metadata) {
        json_copy::canonical_credit(receiving.budget(), metadata).map_err(ControlError::from)?
    } else {
        ByteLease::new(receiving.budget().clone())
    };
    let extra = credit
        .bytes()
        .checked_mul(2)
        .and_then(|n| n.checked_add(text))
        .ok_or(ControlError::ReceivingCapacity)?;
    if !credit.grow(extra) {
        return Err(ControlError::ReceivingCapacity.into());
    }
    Ok(credit)
}

/// Build the original validated updater and exact RETURNING projection, preserving noop semantics.
fn statement(
    driver: ActiveModel,
    returning: bool,
    receiving: &Shared<DataLease>,
) -> Result<Option<BackingOwner<Statement, ByteLease>>, DriverMutationError> {
    let credit = work(&driver, receiving)?;
    let mut query = Entity::update(driver).validate()?.into_query();
    if query.get_values().is_empty() {
        return Ok(None);
    }
    if returning {
        query.returning(Query::returning().exprs(
            Column::iter().map(|column| {
                column.select_as(column.into_returning_expr(DatabaseBackend::Sqlite))
            }),
        ));
    }
    let statement = sea_orm::StatementBuilder::build(&query, &DatabaseBackend::Sqlite);
    Ok(Some(BackingOwner::new(statement, credit)))
}

/// Execute only the closed Driver value family; DateTimeUtc and JSON use original native bytes.
pub(super) async fn update(
    driver: ActiveModel,
    transaction: &DatabaseTransaction,
    receiving: &Shared<DataLease>,
) -> Result<BackingOwner<Model, ByteLease>, DriverMutationError> {
    let id = match driver.id {
        ActiveValue::Set(id) | ActiveValue::Unchanged(id) => id,
        ActiveValue::NotSet => return Err(DriverMutationError::MissingId),
    };
    let returning = transaction.support_returning();
    let Some(statement) = statement(driver, returning, receiving)? else {
        return DriverRepository::read_transaction(transaction, id, receiving)
            .await?
            .ok_or_else(|| DbErr::RecordNotFound("Failed to find updated item".into()).into());
    };
    // The original builder's complete Values stay funded while the real native copies are made.
    statement
        .consume(|mut statement| async move {
            let mut args = AuditArguments::new(receiving)?;
            bind(&mut args, statement.values.take(), receiving)?;
            // SQL copies are finite metadata from this closed schema and retain native responsibility.
            let sql_bytes = statement
                .sql
                .len()
                .checked_mul(3)
                .ok_or(ControlError::ReceivingCapacity)?;
            let mut sql_credit = receiving
                .budget()
                .reserve(sql_bytes.max(statement.sql.capacity()))
                .ok_or(ControlError::ReceivingCapacity)?;
            // Original Statement has retired all binding payloads; SQL is the only remaining data.
            if !sql_credit.shrink_to(statement.sql.capacity()) {
                return Err(ControlError::ReceivingCapacity.into());
            }
            let sql = BackingOwner::new(statement.sql, sql_credit);
            if returning {
                let row = args
                    .one_owned(transaction, sql)
                    .await
                    .map_err(native_error)?
                    .ok_or(DbErr::RecordNotUpdated)?;
                DriverRow::new(&row, receiving)
                    .receive()
                    .map_err(read_error)
            } else {
                if args
                    .execute_owned(transaction, sql)
                    .await
                    .map_err(native_error)?
                    == 0
                {
                    return Err(DbErr::RecordNotUpdated.into());
                }
                DriverRepository::read_transaction(transaction, id, receiving)
                    .await?
                    .ok_or_else(|| {
                        DbErr::RecordNotFound("Failed to find updated item".into()).into()
                    })
            }
        })
        .await
}

/// Bind only the actual Driver column Value family; no alternate serializer or generic DB layer.
fn bind(
    args: &mut AuditArguments,
    values: Option<sea_orm::Values>,
    receiving: &Shared<DataLease>,
) -> Result<(), DriverMutationError> {
    for value in values.map_or_else(Vec::new, |values| values.0) {
        match value {
            Value::Int(value) => args.nullable_int(value)?,
            Value::SmallInt(value) => args.nullable_int(value.map(i32::from))?,
            Value::BigInt(value) => args.nullable_long(value)?,
            Value::String(value) => args.nullable_text(value.as_deref())?,
            Value::ChronoDateTimeUtc(value) => match value {
                Some(value) => args.timestamp(value)?,
                None => args.nullable_text(None)?,
            },
            Value::Json(value) => match value {
                Some(value) => args.retained(
                    json_copy::to_string(receiving, &value).map_err(ControlError::from)?,
                )?,
                None => args.nullable_text(None)?,
            },
            _ => {
                return Err(DriverMutationError::Database(DbErr::Type(
                    "unexpected Driver ActiveModel binding type".into(),
                )))
            }
        }
    }
    Ok(())
}

/// Original insert builder and full RETURNING expression, including default-value inserts.
fn insert_statement(
    driver: ActiveModel,
    returning: bool,
    receiving: &Shared<DataLease>,
) -> Result<BackingOwner<Statement, ByteLease>, DriverMutationError> {
    let credit = work(&driver, receiving)?;
    let mut query = Entity::insert(driver).into_query();
    if returning {
        query.returning(Query::returning().exprs(
            Column::iter().map(|column| {
                column.select_as(column.into_returning_expr(DatabaseBackend::Sqlite))
            }),
        ));
    }
    let statement = sea_orm::StatementBuilder::build(&query, &DatabaseBackend::Sqlite);
    Ok(BackingOwner::new(statement, credit))
}

/// Preserve pooled autocommit: a decoded-result refusal never rolls back or replays the INSERT.
pub(super) async fn create(
    driver: ActiveModel,
    db: &sea_orm::DatabaseConnection,
    receiving: &Shared<DataLease>,
) -> Result<BackingOwner<Model, ByteLease>, DriverMutationError> {
    let returning = db.support_returning();
    let statement = insert_statement(driver, returning, receiving)?;
    statement
        .consume(|mut statement| async move {
            let mut args = AuditArguments::new(receiving)?;
            bind(&mut args, statement.values.take(), receiving)?;
            let credit = receiving
                .budget()
                .reserve(statement.sql.capacity())
                .ok_or(ControlError::ReceivingCapacity)?;
            let result = args
                .insert_owned(db, BackingOwner::new(statement.sql, credit), returning)
                .await
                .map_err(native_error)?;
            if returning {
                let row = result
                    .row
                    .ok_or_else(|| DbErr::RecordNotFound("Failed to find inserted item".into()))?;
                DriverRow::new(&row, receiving)
                    .receive()
                    .map_err(|error| match error {
                        DriverReadError::Capacity => {
                            DriverMutationError::CommittedResultReceiving(result.last_id)
                        }
                        error => read_error(error),
                    })
            } else {
                if result.affected == 0 {
                    return Err(DbErr::RecordNotInserted.into());
                }
                let id = u64::try_from(result.last_id)
                    .ok()
                    .and_then(|id| i32::try_from(id).ok())
                    .ok_or(DbErr::UnpackInsertId)?;
                DriverRepository::read_by_id(db, id, receiving)
                    .await
                    .map_err(read_error)?
                    .ok_or_else(|| {
                        DbErr::RecordNotFound("Failed to find inserted item".into()).into()
                    })
            }
        })
        .await
}

#[cfg(test)]
#[path = "../../../tests/unit/driver/mutation.rs"]
mod tests;
