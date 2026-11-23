//! Actual SQLite bulk mutations use explicit transactions and exact declared footprints.

use crate::{action::ActionRepository, device::DeviceRepository, point::PointRepository};
use ng_gateway_error::storage::StorageError;
use ng_gateway_models::{
    entities::{action, device, point},
    enums::common::{AccessMode, DataPointType, DataType, Status},
};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectOptions, ConnectionTrait, Database, DatabaseBackend,
    DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter, Statement, TransactionTrait,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A fresh boot schema exercises the real foreign keys, defaults and JSON conversions.
async fn database() -> Result<DatabaseConnection, Box<dyn std::error::Error>> {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options).await?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "PRAGMA foreign_keys=ON",
    ))
    .await?;
    ng_gateway_storage::boot::initialize(&db).await?;
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
        [ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.into(), ng_gateway_sdk::sdk::SDK_VERSION.into(), "a".repeat(64).into()],
    )).await?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'fixture','{}','{}')",
    )).await?;
    Ok(db)
}

/// Explicit fixture identity avoids relying on unspecified SQLite RETURNING row order.
fn device_row(index: i32, base: i32) -> device::ActiveModel {
    device::ActiveModel {
        id: Set(base + index),
        channel_id: Set(1),
        device_name: Set(format!("device-{base}-{index}")),
        device_type: Set("fixture".into()),
        status: Set(Status::Enabled),
        driver_config: Set(Some(serde_json::json!({"index": index}))),
    }
}

/// Every entity crosses multiple batches and its stored identity/content remain exact.
#[tokio::test]
async fn empty_and_multi_batch_mutations_preserve_exact_stored_content() -> TestResult {
    let db = database().await?;
    let transaction = db.begin().await?;
    assert_eq!(
        DeviceRepository::create_many(Vec::new(), &transaction).await?,
        0
    );
    assert_eq!(
        PointRepository::create_many(Vec::new(), &transaction).await?,
        0
    );
    assert_eq!(
        ActionRepository::create_many(Vec::new(), &transaction).await?,
        0
    );
    let devices = (0..201).map(|index| device_row(index, 1_000)).collect();
    assert_eq!(
        DeviceRepository::create_many(devices, &transaction).await?,
        201
    );
    let points = (0..201)
        .map(|index| {
            let mut model = point::ActiveModel {
                id: Set(2_000 + index),
                device_id: Set(1_000 + index),
                name: Set(format!("point-{index}")),
                key: Set(format!("key-{index}")),
                r#type: Set(DataPointType::Telemetry),
                data_type: Set(DataType::Int32),
                access_mode: Set(AccessMode::ReadWrite),
                transform_negate: Set(false),
                driver_config: Set(serde_json::json!({"index": index})),
                ..Default::default()
            };
            // SeaORM2 admits rows with different column sets; omitted nullable data remains NULL.
            if index % 2 != 0 {
                model.unit = Set(Some("A".into()));
            }
            model
        })
        .collect();
    assert_eq!(
        PointRepository::create_many(points, &transaction).await?,
        201
    );
    let actions = (0..201)
        .map(|index| action::ActiveModel {
            id: Set(3_000 + index),
            device_id: Set(1_000 + index),
            name: Set(format!("action-{index}")),
            command: Set(format!("set-{index}")),
            inputs: Set(action::Parameters(Vec::new())),
        })
        .collect();
    assert_eq!(
        ActionRepository::create_many(actions, &transaction).await?,
        201
    );
    transaction.commit().await?;
    for index in 0..201 {
        let device = device::Entity::find_by_id(1_000 + index)
            .one(&db)
            .await?
            .ok_or("missing exact device identity")?;
        assert_eq!(device.device_name, format!("device-1000-{index}"));
        assert_eq!(
            device.driver_config,
            Some(serde_json::json!({"index": index}))
        );
        let point = point::Entity::find_by_id(2_000 + index)
            .one(&db)
            .await?
            .ok_or("missing exact point identity")?;
        assert_eq!(point.device_id, device.id);
        assert_eq!(point.key, format!("key-{index}"));
        assert_eq!(
            point.unit,
            if index % 2 != 0 {
                Some("A".into())
            } else {
                None
            }
        );
        assert_eq!(point.driver_config, serde_json::json!({"index": index}));
        let action = action::Entity::find_by_id(3_000 + index)
            .one(&db)
            .await?
            .ok_or("missing exact action identity")?;
        assert_eq!(action.device_id, device.id);
        assert_eq!(action.command, format!("set-{index}"));
        assert!(action.inputs.0.is_empty());
    }
    Ok(())
}

/// An ignored row after a successful batch fails the original footprint and all rows roll back.
#[tokio::test]
async fn ignored_row_rejects_the_footprint_and_rolls_back_prior_batches() -> TestResult {
    let db = database().await?;
    let transaction = db.begin().await?;
    transaction.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "CREATE TRIGGER ignored_bulk BEFORE INSERT ON device WHEN NEW.device_name='ignored' BEGIN SELECT RAISE(IGNORE); END",
    )).await?;
    let rows = (0..201)
        .map(|index| {
            let mut row = device_row(index, 10_000);
            if index == 150 {
                row.device_name = Set("ignored".into());
            }
            row
        })
        .collect();
    let error = DeviceRepository::create_many(rows, &transaction)
        .await
        .expect_err("an ignored declared row cannot be accepted as a complete mutation");
    match error {
        StorageError::UnexpectedMutationCount {
            entity,
            expected,
            affected,
        } => {
            assert_eq!(entity, "device");
            assert_eq!(expected, affected + 1);
        }
        error => return Err(format!("wrong mutation failure: {error}").into()),
    }
    let partial = device::Entity::find()
        .filter(device::Column::Id.between(10_000, 10_200))
        .count(&transaction)
        .await?;
    assert!(partial > 0 && partial < 201);
    transaction.rollback().await?;
    let retained = device::Entity::find()
        .filter(device::Column::Id.between(10_000, 10_200))
        .count(&db)
        .await?;
    assert_eq!(retained, 0);
    Ok(())
}
