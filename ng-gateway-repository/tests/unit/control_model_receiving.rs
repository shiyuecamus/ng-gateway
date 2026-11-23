//! Inert complete metadata reads only: no resolution, dispatch, control or Session runs.
use crate::{
    action::ActionRepository, channel_configuration::ChannelConfigurationRepository,
    driver::DriverRepository,
};
use ng_gateway_error::storage::StorageError;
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
    DatabaseConnection, SqlxSqliteConnector,
};
use serde::Serialize;
use std::{io, mem::discriminant};
use tokio::runtime::Handle;

/// Test setup failures retain their actual native diagnostics.
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
/// Fixed complete column projections allow malformed field combinations without mutation workflows.
const ACTION: [(&str, &str); 5] = [
    ("id", "1"),
    ("device_id", "7"),
    ("name", "'name'"),
    ("command", "'command'"),
    ("inputs", "'[]'"),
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
fn receiving(original: &ByteBudget) -> io::Result<Shared<DataLease>> {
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
        _ => return Err(io::Error::other("full model read differs from native ORM").into()),
    }
    Ok(())
}
/// Capacity is deliberately kept outside the native storage baseline.
fn action_error(error: crate::action::read::ReadError) -> StorageError {
    match error {
        crate::action::read::ReadError::Storage(error) => error,
        other => panic!("unexpected receiving failure: {other}"),
    }
}
/// Capacity is deliberately kept outside the native storage baseline.
fn driver_error(error: crate::driver::read::ReadError) -> StorageError {
    match error {
        crate::driver::read::ReadError::Storage(error) => error,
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
        equivalent(
            ActionRepository::find_by_id(&fixture.db, 1).await,
            ActionRepository::read_by_id(&fixture.db, 1, &receipt)
                .await
                .map_err(action_error),
        )?;
        assert!(ActionRepository::read_by_id(&fixture.db, 2, &receipt)
            .await?
            .is_none());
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
            DriverRepository::find_by_id(&fixture.db, 1).await,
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
        let expected = ChannelConfigurationRepository::get(&fixture.db, 1).await;
        let actual = ChannelConfigurationRepository::read(&fixture.db, 1, &receipt).await;
        match (expected, actual) {
            (Ok(a), Ok(b)) => assert_eq!(a.as_ref(), b.as_deref()),
            (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
            _ => {
                return Err(
                    io::Error::other("configuration full read differs from original").into(),
                )
            }
        }
        assert!(
            ChannelConfigurationRepository::read(&fixture.db, 2, &receipt)
                .await?
                .is_none()
        );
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
    let occupied = Buffer::try_new(&original, original.limit() - original.used_bytes(), |_| {
        0_u8
    })?;
    assert!(matches!(
        ActionRepository::read_by_id(&fixture.db, 1, &receipt).await,
        Err(crate::action::read::ReadError::Capacity)
    ));
    drop(occupied);
    let row_baseline = fixture.rows.used_bytes();
    let value = ActionRepository::read_by_id(&fixture.db, 1, &receipt)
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
    let small = ByteBudget::try_new(4096)?;
    let receipt = receiving(&small)?;
    assert!(matches!(
        ChannelConfigurationRepository::read(&fixture.db, 1, &receipt).await,
        Err(crate::channel_configuration::read::ReadError::Capacity)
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
    let actual = ChannelConfigurationRepository::read(&fixture.db, 1, &receipt)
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
