//! Inert complete metadata reads only: no resolution, dispatch, control or Session runs.
use crate::{
    action::read::{receive_by_id, ReadError, SqliteActionReader},
    channel_configuration::{
        read::{ActivationEvidence, ReadError as ChannelReadError, SqliteChannelActivationReader},
        ChannelConfigurationRepository,
    },
    driver::DriverRepository,
    persistence::{
        action::Entity, configuration_state::ConfigurationState, driver::Entity as DriverEntity,
    },
};
use ng_gateway_domain::{error::storage::StorageError, ports::driver_read::DriverReadError};
use ng_gateway_runtime::{
    admission::{native::NativeJoinScope, ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Buffer, Shared},
};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteConnectOptions, SqlitePoolOptions},
        ConnectOptions,
    },
    DatabaseConnection, EntityTrait, SqlxSqliteConnector,
};
use serde::Serialize;
use std::{
    error::Error as StdError,
    io::{Error as IoError, Result as StdResult},
    mem::discriminant,
};
use tokio::runtime::Handle;

/// Test setup failures retain their actual native diagnostics.
type TestResult<T = ()> = Result<T, Box<dyn StdError + Send + Sync>>;
/// Fixed complete column projections allow malformed field combinations without mutation workflows.
const ACTION: [(&str, &str); 6] = [
    ("id", "1"),
    ("device_id", "7"),
    ("name", "'name'"),
    ("command", "'command'"),
    ("inputs", "'[]'"),
    ("target", "json_object('kind','parameters')"),
];
/// Every original driver column is selected, including fields unused by artifact identity.
const DRIVER: [(&str, &str); 16] = [
    ("id", "1"),
    ("name", "'driver'"),
    ("description", "NULL"),
    ("driver_type", "'modbus'"),
    ("source", "0"),
    ("version", "'1.0.0'"),
    ("boot_contract", "'boot'"),
    ("sdk_version", "'sdk'"),
    ("os_type", "2"),
    ("os_arch", "1"),
    ("size", "123"),
    ("path", "'/driver'"),
    ("checksum", "'digest'"),
    ("metadata", "'{}'"),
    ("created_at", "NULL"),
    ("updated_at", "NULL"),
];
/// Every activation field is decoded before the original model validation.
const CONFIG: [(&str, &str); 6] = [
    ("channel_id", "1"),
    ("desired_revision", "2"),
    ("applied_revision", "2"),
    ("state", "'active'"),
    ("last_error", "NULL"),
    ("updated_at", "'2026-11-02 01:02:03'"),
];

/// Each fixture has its own connection and native row budget, avoiding cached column-layout reuse.
struct Fixture {
    db: DatabaseConnection,
    rows: ByteBudget,
    native: NativeJoinScope,
}
impl Fixture {
    /// Boot only an empty SQLite pool; all subsequent operations read inert TEMP VIEW data.
    async fn new(
        table: &str,
        fields: &[(&str, &str)],
        overrides: &[(&str, &str)],
    ) -> TestResult<Self> {
        let native_budget = ByteBudget::try_new(64 * 1024 * 1024)?;
        let native = NativeJoinScope::new(&Handle::current(), &native_budget, 2)?;
        let rows = ByteBudget::try_new(16 * 1024 * 1024)?;
        let options = "sqlite::memory:"
            .parse::<SqliteConnectOptions>()?
            .admitted_on(&native)
            .row_data_budget(&rows)
            .max_value_bytes(8 * 1024 * 1024)
            .max_result_rows(1)
            .max_result_bytes(8 * 1024 * 1024)
            .disable_statement_logging();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        let selected = fields
            .iter()
            .map(|(name, expression)| {
                let expression = overrides
                    .iter()
                    .find(|(key, _)| key == name)
                    .map_or(*expression, |(_, value)| *value);
                format!("{expression} AS {name}")
            })
            .collect::<Vec<_>>()
            .join(",");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TEMP VIEW {table} AS SELECT {selected}"
        )))
        .execute(&pool)
        .await?;
        Ok(Self {
            db: SqlxSqliteConnector::from_sqlx_sqlite_pool(pool),
            rows,
            native,
        })
    }
    /// Close and join actual native work before observing caller-data retirement.
    async fn close(self) -> TestResult {
        let Self { db, rows, native } = self;
        let closed = db.close().await;
        let joined = native.shutdown().await;
        closed?;
        joined?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
/// Make the actual receiving capability without reconstructing its original domain.
fn receiving(original: &ByteBudget) -> StdResult<Shared<DataLease>> {
    Shared::try_new(original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })
}
/// Compare complete values and native error families against the unchanged ORM baseline.
fn equivalent<T: Serialize>(
    expected: Result<Option<T>, StorageError>,
    actual: Result<Option<BackingOwner<T, ByteLease>>, StorageError>,
) -> TestResult {
    match (expected, actual) {
        (Ok(expected), Ok(actual)) => assert_eq!(
            expected.map(serde_json::to_value).transpose()?,
            actual.map(|v| serde_json::to_value(&*v)).transpose()?
        ),
        (Err(expected), Err(actual)) => {
            assert_eq!(discriminant(&expected), discriminant(&actual));
            assert_eq!(actual.to_string(), expected.to_string());
        }
        _ => return Err(IoError::other("full model read differs from native ORM").into()),
    }
    Ok(())
}
/// Capacity is deliberately kept outside the native storage baseline.
fn action_error(error: ReadError) -> StorageError {
    match error {
        ReadError::Storage(error) => error,
        other => panic!("unexpected receiving failure: {other}"),
    }
}
/// Capacity is deliberately kept outside the native storage baseline.
fn driver_error(error: DriverReadError) -> StorageError {
    match error {
        DriverReadError::Storage(error) => error,
        other => panic!("unexpected receiving failure: {other}"),
    }
}

#[tokio::test]
async fn action_complete_native_values_and_trailing_json_first_errors() -> TestResult {
    for overrides in [
        vec![],
        vec![("inputs", "'[{}]'")],
        vec![("name", "NULL"), ("inputs", "'[{}]'")],
        vec![("command", "42"), ("inputs", "'bad'")],
        vec![("inputs", "'null'")],
        vec![("inputs", "X'5b5d'")],
    ] {
        let fixture = Fixture::new("action", &ACTION, &overrides).await?;
        let original = ByteBudget::try_new(16 * 1024 * 1024)?;
        let receipt = receiving(&original)?;
        let expected = Entity::find_by_id(1)
            .one(&fixture.db)
            .await
            .map_err(StorageError::database);
        let received = receive_by_id(&fixture.db, 1, &receipt).await;
        let reader = SqliteActionReader::new(fixture.db.clone());
        match (
            &received,
            reader.control_device_id(1.try_into()?, &receipt).await,
        ) {
            (Ok(Some(model)), Ok(Some(device_id))) => {
                assert_eq!(model.device_id, i32::from(device_id))
            }
            (Err(full), Err(projected)) => {
                assert_eq!(discriminant(full), discriminant(&projected));
                assert_eq!(full.to_string(), projected.to_string());
            }
            _ => {
                return Err(
                    IoError::other("control device read differs from full receiving").into(),
                )
            }
        }
        equivalent(expected, received.map_err(action_error))?;
        assert!(receive_by_id(&fixture.db, 2, &receipt).await?.is_none());
        drop(reader);
        fixture.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn driver_complete_native_values_metadata_dates_and_deferred_null() -> TestResult {
    for overrides in [
        vec![],
        vec![("metadata", "'bad'")],
        vec![("name", "NULL"), ("metadata", "'bad'")],
        vec![("metadata", "'{}'"), ("updated_at", "'bad-date'")],
        vec![("source", "999"), ("metadata", "'bad'")],
        vec![("name", "NULL"), ("updated_at", "'bad-date'")],
        vec![("metadata", "X'6e756c6c'")],
    ] {
        let fixture = Fixture::new("driver", &DRIVER, &overrides).await?;
        let original = ByteBudget::try_new(16 * 1024 * 1024)?;
        let receipt = receiving(&original)?;
        equivalent(
            DriverEntity::find_by_id(1)
                .one(&fixture.db)
                .await
                .map_err(StorageError::database),
            DriverRepository::read_by_id(&fixture.db, 1, &receipt)
                .await
                .map_err(driver_error),
        )?;
        assert!(DriverRepository::read_by_id(&fixture.db, 2, &receipt)
            .await?
            .is_none());
        fixture.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn configuration_full_decode_precedes_original_validation() -> TestResult {
    for overrides in [
        vec![],
        vec![("desired_revision", "0"), ("updated_at", "'bad-date'")],
        vec![("desired_revision", "NULL"), ("state", "'invalid'")],
        vec![("state", "'failed'"), ("last_error", "'problem'")],
        vec![("state", "'failed'"), ("last_error", "' '")],
        vec![("desired_revision", "0")],
        vec![("applied_revision", "3")],
        vec![("state", "NULL"), ("updated_at", "'bad-date'")],
    ] {
        let fixture = Fixture::new("channel_configuration", &CONFIG, &overrides).await?;
        let original = ByteBudget::try_new(16 * 1024 * 1024)?;
        let receipt = receiving(&original)?;
        let reader = SqliteChannelActivationReader::new(fixture.db.clone());
        let expected = ChannelConfigurationRepository::get(&fixture.db, 1).await;
        let actual = reader.read(1, &receipt).await;
        match (expected, actual) {
            (Ok(a), Ok(b)) => {
                assert_eq!(a.as_ref(), b.as_ref().map(ActivationEvidence::model));
                if let Some((model, evidence)) = a.as_ref().zip(b.as_ref()) {
                    let revision = model.desired_revision_value()?;
                    assert_eq!(
                        evidence.active_at(revision)?,
                        model.state == ConfigurationState::Active
                            && model.applied_revision_value()? == Some(revision)
                    );
                    assert!(!evidence.active_at(revision + 1)?);
                }
            }
            (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
            _ => {
                return Err(IoError::other("configuration full read differs from original").into())
            }
        }
        assert!(reader.read(2, &receipt).await?.is_none());
        fixture.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn complete_action_owner_refuses_recovers_and_retires_after_last_alias() -> TestResult {
    let payload = format!("'{}'", "x".repeat(64 * 1024));
    let fixture = Fixture::new("action", &ACTION, &[("name", &payload)]).await?;
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receipt = receiving(&original)?;
    let reader = SqliteActionReader::new(fixture.db.clone());
    let occupied = Buffer::try_new(&original, original.limit() - original.used_bytes(), |_| {
        0_u8
    })?;
    assert!(matches!(
        receive_by_id(&fixture.db, 1, &receipt).await,
        Err(ReadError::Capacity)
    ));
    assert!(matches!(
        reader.control_device_id(1.try_into()?, &receipt).await,
        Err(ReadError::Capacity)
    ));
    drop(occupied);
    let row_baseline = fixture.rows.used_bytes();
    let control_baseline = original.used_bytes();
    assert_eq!(
        reader
            .control_device_id(1.try_into()?, &receipt)
            .await?
            .map(i32::from),
        Some(7)
    );
    assert_eq!(
        reader.control_device_id(2.try_into()?, &receipt).await?,
        None
    );
    assert_eq!(fixture.rows.used_bytes(), row_baseline);
    assert_eq!(original.used_bytes(), control_baseline);
    assert_eq!(receipt.bytes(), 0);
    drop(reader);
    let value = receive_by_id(&fixture.db, 1, &receipt)
        .await?
        .ok_or("missing action")?;
    assert_eq!(fixture.rows.used_bytes(), row_baseline);
    assert_eq!(receipt.bytes(), 0);
    drop(receipt);
    let value = Shared::try_new(&original, || value)?;
    let alias = value.clone();
    drop(value);
    assert_eq!(alias.name.len(), 64 * 1024);
    assert!(original.used_bytes() > baseline);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn driver_metadata_owner_is_independent_of_native_rows_and_request_receipt() -> TestResult {
    let payload = format!("'{{\"payload\":\"{}\"}}'", "x".repeat(64 * 1024));
    let fixture = Fixture::new("driver", &DRIVER, &[("metadata", &payload)]).await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receipt = receiving(&original)?;
    let value = DriverRepository::read_by_id(&fixture.db, 1, &receipt)
        .await?
        .ok_or("missing driver")?;
    assert_eq!(receipt.bytes(), 0);
    drop(receipt);
    fixture.close().await?;
    let value = Shared::try_new(&original, || value)?;
    let alias = value.clone();
    drop(value);
    assert_eq!(
        alias.metadata["payload"].as_str().map(str::len),
        Some(64 * 1024)
    );
    assert!(original.used_bytes() > baseline);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn configuration_diagnostic_capacity_recovers_and_preserves_native_state_error() -> TestResult
{
    let payload = format!("'{}'", "x".repeat(64 * 1024));
    let fixture = Fixture::new("channel_configuration", &CONFIG, &[("state", &payload)]).await?;
    let reader = SqliteChannelActivationReader::new(fixture.db.clone());
    let small = ByteBudget::try_new(4096)?;
    let receipt = receiving(&small)?;
    assert!(matches!(
        reader.read(1, &receipt).await,
        Err(ChannelReadError::Capacity)
    ));
    assert_eq!(receipt.bytes(), 0);
    drop(receipt);
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receipt = receiving(&original)?;
    let expected = ChannelConfigurationRepository::get(&fixture.db, 1)
        .await
        .err()
        .ok_or("state accepted")?;
    let actual = reader
        .read(1, &receipt)
        .await
        .err()
        .ok_or("state accepted")?;
    assert_eq!(actual.to_string(), expected.to_string());
    assert!(receipt.bytes() >= 64 * 1024);
    drop(expected);
    fixture.close().await?;
    let error = Shared::try_new(&original, || BackingOwner::new(actual, receipt))?;
    let alias = error.clone();
    drop(error);
    assert!(alias
        .to_string()
        .contains("unexpected value for ConfigurationState enum:"));
    assert!(original.used_bytes() > baseline);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
