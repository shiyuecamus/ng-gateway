//! Independent SQL observations and seed data for installed SQLite tests.

use ng_gateway_domain::{
    domain::{
        channel::{encoded_connection_policy, NewChannel},
        configuration::ConfigurationState,
    },
    enums::common::{AccessMode, CollectionType, DataPointType, ReportType, Status},
    error::PolicyError,
};
use ng_gateway_models::{
    identity::ConfigurationRevision,
    value::{
        data_type::DataType,
        range::{NumericBound, RangeError},
    },
};
use ng_gateway_sdk::engineering::AssetDigest;
use sea_orm::{
    entity::prelude::DateTimeUtc, raw_sql, ColIdx, ConnectionTrait, DatabaseBackend,
    DatabaseTransaction, DbErr, FromQueryResult, QueryResult, Statement, TryGetError, TryGetable,
    Value,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use std::{any, collections::BTreeSet, sync::Arc};
use uuid::Uuid;

/// Pin the exact SCL proposal once. The publication row owns only its reference.
pub async fn seal_worksheet(
    tx: &DatabaseTransaction,
    digest: AssetDigest,
    proposal: &str,
) -> Result<Uuid, DbErr> {
    let draft = Uuid::new_v4().to_string();
    let id = Uuid::new_v4();
    let source = id.to_string();
    let asset = digest.to_string();
    let intent = Sha256::digest(proposal.as_bytes()).to_vec();
    let request = Uuid::new_v4().to_string();
    let origin: [u8; 32] = digest.into();
    let origin = origin.to_vec();
    for statement in [
        raw_sql!(
            Sqlite,
            r#"
            INSERT INTO commissioning_draft(
                draft_id,installation_id,owner,request_id,request_digest,protocol,revision,state,target,created_ms,expires_ms)
            SELECT {draft},installation_id,1,{request},zeroblob(32),'iec61850',1,'editing',json_object(),1,2
              FROM gateway_boot
        "#
        ),
        raw_sql!(
            Sqlite,
            r#"
            INSERT INTO commissioning_source(
                source_id,draft_id,draft_revision,sealed,kind,label,digest,asset_digest,scope,entries,charged_bytes,complete,gaps,created_ms)
            VALUES({source},{draft},1,1,'scl','SCL',{origin},{asset},json_object(),0,261,1,0,1)
        "#
        ),
        raw_sql!(
            Sqlite,
            r#"
            INSERT INTO commissioning_iec61850(draft_id,source_id,intent,binding,proposal)
            VALUES({draft},{source},{intent},zeroblob(32),{proposal})
        "#
        ),
        raw_sql!(
            Sqlite,
            "UPDATE commissioning_draft SET state='published' WHERE draft_id={draft}"
        ),
    ] {
        assert_eq!(tx.execute_raw(statement).await?.rows_affected(), 1);
    }
    Ok(id)
}

/// Build the fixture's real SQLite statement with bound parameters.
pub fn statement(sql: &str, values: impl IntoIterator<Item = Value>) -> Statement {
    Statement::from_sql_and_values(DatabaseBackend::Sqlite, sql, values)
}

/// Independent parser for the two durable logical endpoint representations.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(transparent)]
pub struct SqliteBound(pub NumericBound);

impl TryGetable for SqliteBound {
    fn try_get_by<I: ColIdx>(row: &QueryResult, index: I) -> Result<Self, TryGetError> {
        let raw = String::try_get_by(row, index)?;
        let invalid = || DbErr::TryIntoErr {
            from: "String",
            into: "StoredBound",
            source: Arc::new(RangeError::InvalidBound),
        };
        let value = if let Some(text) = raw.strip_prefix("i:") {
            let integer = text.parse::<i128>().map_err(|_| invalid())?;
            if integer.to_string() != text {
                return Err(invalid().into());
            }
            integer.into()
        } else if let Some(text) = raw.strip_prefix("f:") {
            let bits = u64::from_str_radix(text, 16).map_err(|_| invalid())?;
            if format!("{bits:016x}") != text {
                return Err(invalid().into());
            }
            f64::from_bits(bits).try_into().map_err(|_| invalid())?
        } else {
            return Err(invalid().into());
        };
        Ok(Self(value))
    }
}

/// Observe the real SQLite integer independently of the production row adapter.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(transparent)]
pub struct SqliteInteger<T>(pub T);

impl<T: DeserializeOwned> TryGetable for SqliteInteger<T> {
    fn try_get_by<I: ColIdx>(row: &QueryResult, index: I) -> Result<Self, TryGetError> {
        let stored = i16::try_get_by(row, index)?;
        serde_json::from_value(Json::from(stored))
            .map(Self)
            .map_err(|_| {
                let path = any::type_name::<T>();
                let name = path.rsplit("::").next().unwrap_or(path);
                DbErr::Type(format!("unexpected value for {name} enum: {stored}")).into()
            })
    }
}

pub fn integer<T: DeserializeOwned>(
    row: &QueryResult,
    prefix: &str,
    column: &str,
) -> Result<T, DbErr> {
    row.try_get::<SqliteInteger<T>>(prefix, column)
        .map(|value| value.0)
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChannelRow {
    pub id: i32,
    pub driver_id: i32,
    pub name: String,
    pub collection_type: CollectionType,
    pub period: Option<u32>,
    pub report_type: ReportType,
    pub status: Status,
    pub connection_policy: Json,
    pub driver_config: Json,
}

impl FromQueryResult for ChannelRow {
    fn from_query_result(row: &QueryResult, prefix: &str) -> Result<Self, DbErr> {
        Ok(Self {
            id: row.try_get(prefix, "id")?,
            driver_id: row.try_get(prefix, "driver_id")?,
            name: row.try_get(prefix, "name")?,
            collection_type: integer(row, prefix, "collection_type")?,
            period: row.try_get(prefix, "period")?,
            report_type: integer(row, prefix, "report_type")?,
            status: integer(row, prefix, "status")?,
            connection_policy: row.try_get(prefix, "connection_policy")?,
            driver_config: row.try_get(prefix, "driver_config")?,
        })
    }
}

impl ChannelRow {
    pub async fn read<C: ConnectionTrait>(db: &C, id: i32) -> Result<Option<Self>, DbErr> {
        Self::find_by_statement(statement("SELECT * FROM channel WHERE id=?", [id.into()]))
            .one(db)
            .await
    }

    pub async fn ids<C: ConnectionTrait>(db: &C) -> Result<BTreeSet<i32>, DbErr> {
        db.query_all_raw(statement("SELECT id FROM channel", []))
            .await?
            .into_iter()
            .map(|row| row.try_get("", "id"))
            .collect()
    }

    pub async fn insert<C: ConnectionTrait>(db: &C, channel: NewChannel) -> Result<i32, DbErr> {
        let policy =
            encoded_connection_policy(&channel.connection_policy).map_err(|error| match error {
                PolicyError::Invalid(message) => DbErr::Type(message),
                PolicyError::Json(error) => DbErr::Json(error.to_string()),
            })?;
        let id = db
            .execute_raw(statement(
                "INSERT INTO channel(name,driver_id,collection_type,period,report_type,connection_policy,driver_config) VALUES(?,?,?,?,?,?,?)",
                [
                    channel.name.into(), channel.driver_id.into(), (channel.collection_type as i16).into(),
                    channel.period.into(), (channel.report_type as i16).into(), policy.into(), channel.driver_config.into(),
                ],
            ))
            .await?
            .last_insert_id();
        i32::try_from(id).map_err(|error| DbErr::Type(error.to_string()))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceRow {
    pub id: i32,
    pub channel_id: i32,
    pub device_name: String,
    pub device_type: String,
    pub status: Status,
    pub driver_config: Option<Json>,
}

impl FromQueryResult for DeviceRow {
    fn from_query_result(row: &QueryResult, prefix: &str) -> Result<Self, DbErr> {
        Ok(Self {
            id: row.try_get(prefix, "id")?,
            channel_id: row.try_get(prefix, "channel_id")?,
            device_name: row.try_get(prefix, "device_name")?,
            device_type: row.try_get(prefix, "device_type")?,
            status: integer(row, prefix, "status")?,
            driver_config: row.try_get(prefix, "driver_config")?,
        })
    }
}

impl DeviceRow {
    pub async fn read<C: ConnectionTrait>(db: &C, id: i32) -> Result<Option<Self>, DbErr> {
        Self::find_by_statement(statement("SELECT * FROM device WHERE id=?", [id.into()]))
            .one(db)
            .await
    }

    pub async fn first<C: ConnectionTrait>(db: &C) -> Result<Option<Self>, DbErr> {
        Self::find_by_statement(statement("SELECT * FROM device ORDER BY id LIMIT 1", []))
            .one(db)
            .await
    }

    pub async fn all<C: ConnectionTrait>(db: &C) -> Result<Vec<Self>, DbErr> {
        Self::find_by_statement(statement("SELECT * FROM device ORDER BY id", []))
            .all(db)
            .await
    }

    pub async fn for_channel<C: ConnectionTrait>(
        db: &C,
        channel_id: i32,
    ) -> Result<Vec<Self>, DbErr> {
        Self::find_by_statement(statement(
            "SELECT * FROM device WHERE channel_id=? ORDER BY id",
            [channel_id.into()],
        ))
        .all(db)
        .await
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PointRow {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub key: String,
    pub r#type: DataPointType,
    pub data_type: DataType,
    pub access_mode: AccessMode,
    pub unit: Option<String>,
    pub min_value: Option<NumericBound>,
    pub max_value: Option<NumericBound>,
    pub transform_data_type: Option<DataType>,
    pub transform_scale: Option<f64>,
    pub transform_offset: Option<f64>,
    pub transform_negate: bool,
    pub driver_config: Json,
}

impl FromQueryResult for PointRow {
    fn from_query_result(row: &QueryResult, prefix: &str) -> Result<Self, DbErr> {
        Ok(Self {
            id: row.try_get(prefix, "id")?,
            device_id: row.try_get(prefix, "device_id")?,
            name: row.try_get(prefix, "name")?,
            key: row.try_get(prefix, "key")?,
            r#type: integer(row, prefix, "type")?,
            data_type: integer(row, prefix, "data_type")?,
            access_mode: integer(row, prefix, "access_mode")?,
            unit: row.try_get(prefix, "unit")?,
            min_value: row
                .try_get::<Option<SqliteBound>>(prefix, "min_value")?
                .map(|v| v.0),
            max_value: row
                .try_get::<Option<SqliteBound>>(prefix, "max_value")?
                .map(|v| v.0),
            transform_data_type: row
                .try_get::<Option<SqliteInteger<DataType>>>(prefix, "transform_data_type")?
                .map(|value| value.0),
            transform_scale: row.try_get(prefix, "transform_scale")?,
            transform_offset: row.try_get(prefix, "transform_offset")?,
            transform_negate: row.try_get(prefix, "transform_negate")?,
            driver_config: row.try_get(prefix, "driver_config")?,
        })
    }
}

impl PointRow {
    pub async fn read<C: ConnectionTrait>(db: &C, id: i32) -> Result<Option<Self>, DbErr> {
        Self::find_by_statement(statement("SELECT * FROM point WHERE id=?", [id.into()]))
            .one(db)
            .await
    }

    pub async fn first<C: ConnectionTrait>(db: &C) -> Result<Option<Self>, DbErr> {
        Self::find_by_statement(statement("SELECT * FROM point ORDER BY id LIMIT 1", []))
            .one(db)
            .await
    }

    pub async fn all<C: ConnectionTrait>(db: &C) -> Result<Vec<Self>, DbErr> {
        Self::find_by_statement(statement("SELECT * FROM point ORDER BY id", []))
            .all(db)
            .await
    }

    pub async fn for_device<C: ConnectionTrait>(
        db: &C,
        device_id: i32,
    ) -> Result<Vec<Self>, DbErr> {
        Self::find_by_statement(statement(
            "SELECT * FROM point WHERE device_id=? ORDER BY id",
            [device_id.into()],
        ))
        .all(db)
        .await
    }
}

#[derive(Clone, Debug, PartialEq, FromQueryResult)]
pub struct ActionRow {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub command: String,
    pub inputs: Json,
}

impl ActionRow {
    pub async fn for_device<C: ConnectionTrait>(
        db: &C,
        device_id: i32,
    ) -> Result<Vec<Self>, DbErr> {
        Self::find_by_statement(statement(
            "SELECT * FROM action WHERE device_id=? ORDER BY id",
            [device_id.into()],
        ))
        .all(db)
        .await
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigurationRow {
    pub channel_id: i32,
    pub desired_revision: i64,
    pub applied_revision: Option<i64>,
    pub state: ConfigurationState,
    pub last_error: Option<String>,
    pub updated_at: DateTimeUtc,
}

impl FromQueryResult for ConfigurationRow {
    fn from_query_result(row: &QueryResult, prefix: &str) -> Result<Self, DbErr> {
        Ok(Self {
            channel_id: row.try_get(prefix, "channel_id")?,
            desired_revision: row.try_get(prefix, "desired_revision")?,
            applied_revision: row.try_get(prefix, "applied_revision")?,
            state: configuration_state(row, prefix, "state")?,
            last_error: row.try_get(prefix, "last_error")?,
            updated_at: row.try_get(prefix, "updated_at")?,
        })
    }
}

/// Decode the persisted names independently of the repository's row types.
pub fn configuration_state(
    row: &QueryResult,
    prefix: &str,
    column: &str,
) -> Result<ConfigurationState, DbErr> {
    match row.try_get::<String>(prefix, column)?.as_str() {
        "pending" => Ok(ConfigurationState::Pending),
        "activating" => Ok(ConfigurationState::Activating),
        "confirming" => Ok(ConfigurationState::Confirming),
        "blocked" => Ok(ConfigurationState::Blocked),
        "active" => Ok(ConfigurationState::Active),
        "disabled" => Ok(ConfigurationState::Disabled),
        "failed" => Ok(ConfigurationState::Failed),
        state => Err(DbErr::Type(format!(
            "unexpected value for ConfigurationState enum: {state}"
        ))),
    }
}

impl ConfigurationRow {
    pub fn desired_revision_value(&self) -> Result<u64, DbErr> {
        ConfigurationRevision::try_from(self.desired_revision)
            .map(u64::from)
            .map_err(|error| DbErr::Type(error.to_string()))
    }

    pub async fn read<C: ConnectionTrait>(db: &C, channel_id: i32) -> Result<Option<Self>, DbErr> {
        let row = Self::decode(db, channel_id).await?;
        if let Some(row) = &row {
            row.validate()?;
        }
        Ok(row)
    }

    pub async fn list<C: ConnectionTrait>(db: &C, ids: &[i32]) -> Result<Vec<Self>, DbErr> {
        let ids = ids.iter().copied().collect::<BTreeSet<_>>();
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            rows.extend(Self::decode(db, id).await?);
        }
        for row in &rows {
            row.validate()?;
        }
        Ok(rows)
    }

    async fn decode<C: ConnectionTrait>(db: &C, channel_id: i32) -> Result<Option<Self>, DbErr> {
        Self::find_by_statement(statement(
            "SELECT * FROM channel_configuration WHERE channel_id=?",
            [channel_id.into()],
        ))
        .one(db)
        .await
    }

    fn validate(&self) -> Result<(), DbErr> {
        self.state
            .validate_stored(
                self.desired_revision,
                self.applied_revision,
                self.last_error.as_deref(),
            )
            .map_err(|error| DbErr::Type(error.to_string()))
    }

    pub async fn seed<C: ConnectionTrait>(db: &C, channel_id: i32) -> Result<(), DbErr> {
        db.execute_raw(statement(
            "INSERT INTO channel_configuration(channel_id,desired_revision,applied_revision,state,last_error,updated_at) VALUES(?,1,NULL,'pending',NULL,CURRENT_TIMESTAMP)",
            [channel_id.into()],
        ))
        .await?;
        Ok(())
    }
}

/// Independently compare a receiver to SQLite count, ordering, and page boundaries.
pub async fn page_observation<Row: FromQueryResult, C: ConnectionTrait>(
    db: &C,
    table: &str,
    filter: Vec<(&str, Value)>,
    ordering: &str,
    page: u32,
    size: u32,
) -> Result<(u64, Vec<Row>), DbErr> {
    let predicate = if filter.is_empty() {
        String::new()
    } else {
        let terms = filter.iter().map(|(sql, _)| *sql).collect::<Vec<_>>();
        format!(" WHERE {}", terms.join(" AND "))
    };
    let mut values = filter
        .into_iter()
        .map(|(_, value)| value)
        .collect::<Vec<_>>();
    let count = db
        .query_one_raw(statement(
            &format!("SELECT COUNT(*) AS total FROM {table}{predicate}"),
            values.iter().cloned(),
        ))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("fixture row count".into()))?
        .try_get::<i64>("", "total")?;
    let count = u64::try_from(count).map_err(|error| DbErr::Type(error.to_string()))?;
    let offset = u64::from(page.saturating_sub(1)) * u64::from(size);
    values.push(i64::from(size).into());
    values.push(
        i64::try_from(offset)
            .map_err(|error| DbErr::Type(error.to_string()))?
            .into(),
    );
    let rows = Row::find_by_statement(statement(
        &format!("SELECT * FROM {table}{predicate} ORDER BY {ordering} LIMIT ? OFFSET ?"),
        values,
    ))
    .all(db)
    .await?;
    Ok((count, rows))
}
