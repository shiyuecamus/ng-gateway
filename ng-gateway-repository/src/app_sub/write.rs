//! Prepare routing outside a write transaction and compare its preimage on the dedicated writer.

use super::AppSubRepository;
use crate::{
    persistence::{app_sub::Entity, begin_writer},
    writer::{SqliteWriter, WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::app_sub::{AppSubInfo, SubscriptionChange},
    error::{storage::StorageError, NGError, NGResult},
};
use ng_gateway_models::change::{NullablePatch, Patch};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::Shared,
};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait,
    Statement,
};
use std::{fmt::Write as _, mem::size_of, time::Instant};

/// Read only fields used by the route, under one snapshot. Reserve before copying or decoding
/// the variable ID column; the returned lease follows the decoded IDs beyond the transaction.
pub(super) async fn selection(
    tx: &DatabaseTransaction,
    id: i32,
    receiving: &DataLease,
) -> NGResult<(AppSubInfo, ByteLease)> {
    let query = |columns: &str| {
        Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            format!("SELECT {columns} FROM app_sub WHERE id=?"),
            [id.into()],
        )
    };
    let dimensions = tx
        .query_one_raw(query(
            "length(CAST(device_ids AS BLOB)) AS bytes, json_array_length(device_ids) AS ids",
        ))
        .await
        .map_err(StorageError::database)?
        .ok_or_else(|| StorageError::EntityNotFound(format!("northward subscription {id}")))?;
    let length = |name| -> NGResult<usize> {
        let n = dimensions
            .try_get::<Option<i64>>("", name)
            .map_err(StorageError::database)?
            .unwrap_or(0);
        usize::try_from(n).map_err(|_| {
            StorageError::database(DbErr::Type("invalid subscription dimensions".into())).into()
        })
    };
    let ids = length("ids")?;
    let max_slots = if ids == 0 {
        0
    } else {
        ids.max(4)
            .checked_next_power_of_two()
            .ok_or(NGError::DataAdmission)?
    };
    let mut credit = receiving
        .budget()
        .reserve(
            max_slots
                .checked_mul(size_of::<i32>())
                .ok_or(NGError::DataAdmission)?,
        )
        .ok_or(NGError::DataAdmission)?;
    let _text = receiving
        .budget()
        .reserve(length("bytes")?)
        .ok_or(NGError::DataAdmission)?;
    let row = tx
        .query_one_raw(query(
            "app_id, all_devices, priority, CAST(device_ids AS TEXT) AS device_ids",
        ))
        .await
        .map_err(StorageError::database)?
        .ok_or_else(|| StorageError::EntityNotFound(format!("northward subscription {id}")))?;
    let raw: Option<String> = row
        .try_get("", "device_ids")
        .map_err(StorageError::database)?;
    let device_ids: Option<Vec<i32>> = raw
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(StorageError::database)?;
    let actual = device_ids.as_ref().map_or(0, Vec::capacity);
    if actual > max_slots || !credit.shrink_to(actual * size_of::<i32>()) {
        return Err(NGError::DataAdmission);
    }
    Ok((
        AppSubInfo {
            id,
            app_id: row.try_get("", "app_id").map_err(StorageError::database)?,
            all_devices: row
                .try_get("", "all_devices")
                .map_err(StorageError::database)?,
            priority: row
                .try_get("", "priority")
                .map_err(StorageError::database)?,
            device_ids,
        },
        credit,
    ))
}

pub(super) struct Change {
    change: SubscriptionChange,
    receiving: Shared<DataLease>,
    _backing: ByteLease,
}

impl Change {
    pub(super) async fn submit(
        writer: &SqliteWriter,
        change: SubscriptionChange,
        receiving: Shared<DataLease>,
        deadline: Option<Instant>,
    ) -> NGResult<i32> {
        let (previous, assigned, output) = match &change {
            SubscriptionChange::Create { input, .. } => {
                (None, input.device_ids.as_ref(), input.device_ids.as_ref())
            }
            SubscriptionChange::Update { patch, expected } => {
                let previous = expected.row.device_ids.as_ref();
                match &patch.device_ids {
                    NullablePatch::Keep => (previous, None, previous),
                    NullablePatch::Clear => (previous, None, None),
                    NullablePatch::Set(ids) => (previous, Some(ids), Some(ids)),
                }
            }
            SubscriptionChange::Delete { .. } => (None, None, None),
        };
        let slots = previous
            .map_or(0, Vec::capacity)
            .checked_add(assigned.map_or(0, Vec::capacity))
            .ok_or(NGError::DataAdmission)?;
        let transferred = slots
            .checked_mul(size_of::<i32>())
            .ok_or(NGError::DataAdmission)?;
        let encoded = output
            .map(|v| selection_bytes(v.len()))
            .transpose()?
            .unwrap_or(0);
        let bytes = transferred
            .checked_add(encoded)
            .and_then(|n| n.checked_add(size_of::<Self>()))
            .ok_or(NGError::DataAdmission)?;
        let work = previous
            .map_or(0, Vec::len)
            .checked_add(output.map_or(0, Vec::len))
            .and_then(|n| n.checked_add(5))
            .ok_or(NGError::DataAdmission)?;
        let additional = transferred
            .saturating_sub(receiving.bytes())
            .checked_add(encoded)
            .ok_or(NGError::DataAdmission)?;
        writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Application,
                    bytes,
                    work,
                    deadline,
                },
                || {
                    Ok(Self {
                        change,
                        receiving,
                        _backing: writer.retain_input(additional)?,
                    })
                },
            )
            .await
    }

    async fn apply(
        change: SubscriptionChange,
        receiving: &DataLease,
        tx: &DatabaseTransaction,
    ) -> NGResult<i32> {
        match change {
            SubscriptionChange::Create { input, expected } => {
                if AppSubRepository::app_state(tx, input.app_id).await? != expected {
                    return Err(NGError::ConfigurationConflict(
                        "northward application changed while preparing its subscription".into(),
                    ));
                }
                let ids = input
                    .device_ids
                    .as_deref()
                    .map(encode_selection)
                    .transpose()?;
                // The installed writer uses BEGIN IMMEDIATE. The predicate and insert
                // share one SQLite statement and preserve the existing catalogue format.
                let result = tx.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                    "INSERT INTO app_sub(app_id,all_devices,device_ids,priority) SELECT ?,?,?,? WHERE NOT EXISTS (SELECT 1 FROM app_sub WHERE app_id=?)",
                    [input.app_id.into(), input.all_devices.into(), ids.into(), input.priority.into(), input.app_id.into()]))
                    .await.map_err(StorageError::database)?;
                if result.rows_affected() == 0 {
                    return Err(NGError::ConfigurationConflict(format!(
                        "northward app {} already has a saved subscription",
                        input.app_id
                    )));
                }
                one(result.rows_affected())?;
                Ok(input.app_id)
            }
            SubscriptionChange::Update { patch, expected } => {
                let (current, _credit) = selection(tx, patch.id, receiving).await?;
                AppSubRepository::require_unique(tx, current.app_id, patch.id).await?;
                if current != expected.row
                    || AppSubRepository::app_state(tx, current.app_id).await? != expected.app
                {
                    return Err(NGError::ConfigurationConflict(
                        "northward subscription changed while preparing its replacement".into(),
                    ));
                }
                let all = match patch.all_devices {
                    Patch::Set(next) => next,
                    Patch::Keep => current.all_devices,
                };
                let priority = match patch.priority {
                    Patch::Set(next) => next,
                    Patch::Keep => current.priority,
                };
                let ids = match patch.device_ids {
                    NullablePatch::Keep => current.device_ids,
                    NullablePatch::Clear => None,
                    NullablePatch::Set(values) => Some(values),
                };
                let ids = ids.as_deref().map(encode_selection).transpose()?;
                let result = tx
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "UPDATE app_sub SET all_devices=?,device_ids=?,priority=? WHERE id=?",
                        [all.into(), ids.into(), priority.into(), patch.id.into()],
                    ))
                    .await
                    .map_err(StorageError::database)?;
                one(result.rows_affected())?;
                Ok(current.app_id)
            }
            SubscriptionChange::Delete { id } => {
                let owner = tx
                    .query_one_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "SELECT app_id FROM app_sub WHERE id=?",
                        [id.into()],
                    ))
                    .await
                    .map_err(StorageError::database)?
                    .ok_or_else(|| {
                        StorageError::EntityNotFound(format!("northward subscription {id}"))
                    })?;
                let app_id = owner
                    .try_get("", "app_id")
                    .map_err(StorageError::database)?;
                let result = Entity::delete_by_id(id)
                    .exec(tx)
                    .await
                    .map_err(StorageError::database)?;
                one(result.rows_affected)?;
                Ok(app_id)
            }
        }
    }
}

fn selection_bytes(count: usize) -> NGResult<usize> {
    count
        .checked_mul(12)
        .and_then(|n| n.checked_add(2))
        .ok_or(NGError::DataAdmission)
}

/// Encode only the ordered signed identifiers in the already admitted SQL argument.
fn encode_selection(ids: &[i32]) -> NGResult<String> {
    let mut json = String::new();
    json.try_reserve_exact(selection_bytes(ids.len())?)
        .map_err(|_| NGError::DataAdmission)?;
    json.push('[');
    for (index, id) in ids.iter().enumerate() {
        if index > 0 {
            json.push(',');
        }
        write!(json, "{id}").map_err(|_| NGError::DataAdmission)?;
    }
    json.push(']');
    Ok(json)
}

fn one(affected: u64) -> Result<(), StorageError> {
    if affected == 1 {
        Ok(())
    } else {
        Err(StorageError::UnexpectedMutationCount {
            entity: "northward subscription",
            expected: 1,
            affected,
        })
    }
}

#[async_trait]
impl WriteCommand for Change {
    type Output = i32;
    type Error = NGError;

    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<i32> {
        let tx = begin_writer(db).await?;
        let Self {
            change,
            receiving,
            _backing,
        } = self;
        let result = Self::apply(change, &receiving, &tx).await;
        commit.conclude(tx, result).await
    }
}
