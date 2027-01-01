//! Private SQLite mapping for persisted native startup artifacts.

use super::{
    app::{Column as AppColumn, Entity as App},
    begin_writer,
    integer_enum::SourceType as StoredSource,
    plugin::{
        ActiveModel as PluginActiveModel, Column as PluginColumn, Entity as Plugin,
        Model as PluginModel,
    },
};
use crate::{
    driver::DriverRepository,
    installation::SqliteRepository,
    persistence::driver::{
        ActiveModel as DriverActiveModel, Column as DriverColumn, Entity as Driver,
    },
    writer::{input as writer_input, WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use chrono::Utc;
use ng_gateway_domain::{
    domain::{control::ControlCapacity, driver::NewDriver, plugin::NewPlugin},
    error::{
        init::InitContextError,
        storage::{StorageError, WriterError},
        NGError, NGResult,
    },
    ports::builtin_artifacts::{BuiltinArtifactStore, DiscoveredArtifacts},
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::Shared,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    QueryFilter, Set,
};
use serde_json::Value as JsonValue;
use std::collections::{HashMap, HashSet};

/// Variable backing owned by an accepted catalog definition; artifact file contents stay on disk.
pub(crate) trait RegistrationInput {
    fn retained_fields(&self) -> ([usize; 8], &JsonValue);
}

impl RegistrationInput for NewDriver {
    fn retained_fields(&self) -> ([usize; 8], &JsonValue) {
        (
            [
                self.name.capacity(),
                self.description.as_ref().map_or(0, String::capacity),
                self.driver_type.capacity(),
                self.version.capacity(),
                self.boot_contract.capacity(),
                self.sdk_version.capacity(),
                self.path.capacity(),
                self.checksum.capacity(),
            ],
            &self.metadata,
        )
    }
}

impl RegistrationInput for NewPlugin {
    fn retained_fields(&self) -> ([usize; 8], &JsonValue) {
        (
            [
                self.name.capacity(),
                self.description.as_ref().map_or(0, String::capacity),
                self.plugin_type.capacity(),
                self.version.capacity(),
                self.boot_contract.capacity(),
                self.sdk_version.capacity(),
                self.path.capacity(),
                self.checksum.capacity(),
            ],
            &self.metadata,
        )
    }
}

fn charge_definition(
    admission: &mut WriteAdmission,
    value: &impl RegistrationInput,
    work_limit: usize,
) -> Result<(), WriterError> {
    let (fields, json) = value.retained_fields();
    for bytes in fields {
        admission.charge_bytes(bytes)?;
    }
    admission.charge_json(json, work_limit)
}

pub(crate) fn registration_cost<T: RegistrationInput>(
    input: &T,
    work_limit: usize,
) -> Result<WriteAdmission, WriterError> {
    if work_limit == 0 {
        return Err(WriterError::Unavailable);
    }
    let mut admission = WriteAdmission {
        class: WriteClass::Application,
        bytes: size_of::<T>(),
        work: 1,
        deadline: None,
    };
    charge_definition(&mut admission, input, work_limit)?;
    Ok(admission)
}

impl SqliteRepository {
    #[cfg(test)]
    async fn sync_records(
        db: &DatabaseConnection,
        drivers: Vec<NewDriver>,
        plugins: Vec<NewPlugin>,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<()> {
        let tx = begin_writer(db).await?;
        Self::sync_drivers(&tx, drivers, limits, receiving).await?;
        Self::sync_plugins(&tx, plugins).await?;
        tx.commit().await.map_err(StorageError::database)?;
        Ok(())
    }

    async fn sync_drivers(
        db: &DatabaseTransaction,
        disk_drivers: Vec<NewDriver>,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<()> {
        let mut discovered = HashSet::new();
        for driver in &disk_drivers {
            if !discovered.insert((
                driver.driver_type.as_str(),
                driver.version.as_str(),
                driver.os_type as i16,
                driver.os_arch as i16,
            )) {
                return Err(NGError::ConfigurationError(
                    "duplicate builtin driver type, version and platform".into(),
                ));
            }
        }
        if !disk_drivers.is_empty() {
            // Load all existing BuiltIn drivers
            let existing_drivers = Driver::find()
                .filter(DriverColumn::Source.eq(StoredSource::BuiltIn))
                .all(db)
                .await
                .map_err(|e| {
                    NGError::InitContextError(InitContextError::Primitive(format!(
                        "Load existing drivers failed: {}",
                        e
                    )))
                })?;

            // Display names are editable; one exact artifact version retains one ID.
            let mut existing_map = HashMap::new();
            for driver in existing_drivers {
                let key = (
                    driver.driver_type.clone(),
                    driver.version.clone(),
                    driver.os_type as i16,
                    driver.os_arch as i16,
                );
                if existing_map.insert(key, driver).is_some() {
                    return Err(NGError::ConfigurationError(
                        "duplicate persisted builtin driver type, version and platform".into(),
                    ));
                }
            }

            let mut to_insert = Vec::new();

            for new_driver in disk_drivers {
                if let Some(existing) = existing_map.remove(&(
                    new_driver.driver_type.clone(),
                    new_driver.version.clone(),
                    new_driver.os_type as i16,
                    new_driver.os_arch as i16,
                )) {
                    if existing.boot_contract == new_driver.boot_contract
                        && existing.sdk_version == new_driver.sdk_version
                        && existing.size == new_driver.size
                        && existing.path == new_driver.path
                        && existing.checksum == new_driver.checksum
                        && existing.metadata == new_driver.metadata
                    {
                        continue;
                    }
                    let mut active: DriverActiveModel = existing.into();

                    // Update fields
                    active.boot_contract = Set(new_driver.boot_contract);
                    active.sdk_version = Set(new_driver.sdk_version);
                    active.os_type = Set(new_driver.os_type.into());
                    active.os_arch = Set(new_driver.os_arch.into());
                    active.size = Set(new_driver.size);
                    active.path = Set(new_driver.path);
                    active.checksum = Set(new_driver.checksum);
                    active.metadata = Set(new_driver.metadata);
                    active.updated_at = Set(Some(Utc::now()));

                    DriverRepository::update(active, db, limits, receiving)
                        .await
                        .map_err(|error| error.into_received_error(receiving))?;
                } else {
                    // Insert
                    to_insert.push(DriverActiveModel::from(new_driver));
                }
            }

            if !to_insert.is_empty() {
                Driver::insert_many(to_insert).exec(db).await.map_err(|e| {
                    NGError::InitContextError(InitContextError::Primitive(format!(
                        "Insert drivers failed: {}",
                        e
                    )))
                })?;
            }

            // Remove obsolete drivers (exist in DB but not on disk)
            if !existing_map.is_empty() {
                let ids_to_delete: Vec<i32> = existing_map.values().map(|d| d.id).collect();
                tracing::info!(
                    "Removing obsolete builtin drivers: {:?}",
                    existing_map.keys().collect::<Vec<_>>()
                );
                for id in ids_to_delete {
                    DriverRepository::delete(id, db, receiving, |_| Ok(()))
                        .await
                        .map_err(|error| error.into_received_error(receiving))?;
                }
            }
        } else {
            // Disk is empty, but we might have obsolete drivers in DB
            let existing_drivers = Driver::find()
                .filter(DriverColumn::Source.eq(StoredSource::BuiltIn))
                .all(db)
                .await
                .map_err(|e| {
                    NGError::InitContextError(InitContextError::Primitive(format!(
                        "Load existing drivers failed: {}",
                        e
                    )))
                })?;

            if !existing_drivers.is_empty() {
                let ids_to_delete: Vec<i32> = existing_drivers.into_iter().map(|d| d.id).collect();
                tracing::info!(
                    "Removing all builtin drivers as disk directory is empty/scanned empty"
                );
                for id in ids_to_delete {
                    DriverRepository::delete(id, db, receiving, |_| Ok(()))
                        .await
                        .map_err(|error| error.into_received_error(receiving))?;
                }
            }
        }
        Ok(())
    }

    async fn sync_plugins(db: &DatabaseTransaction, disk_plugins: Vec<NewPlugin>) -> NGResult<()> {
        let mut discovered = HashSet::new();
        for plugin in &disk_plugins {
            if !discovered.insert((
                plugin.plugin_type.as_str(),
                plugin.version.as_str(),
                plugin.os_type as i16,
                plugin.os_arch as i16,
            )) {
                return Err(NGError::ConfigurationError(
                    "duplicate builtin plugin type, version and platform".into(),
                ));
            }
        }
        if !disk_plugins.is_empty() {
            // Load all existing BuiltIn plugins
            let existing_plugins = Plugin::find()
                .filter(PluginColumn::Source.eq(StoredSource::BuiltIn))
                .all(db)
                .await
                .map_err(|e| {
                    NGError::InitContextError(InitContextError::Primitive(format!(
                        "Load existing plugins failed: {}",
                        e
                    )))
                })?;

            let mut existing_map = HashMap::new();
            for plugin in existing_plugins {
                let key = (
                    plugin.plugin_type.clone(),
                    plugin.version.clone(),
                    plugin.os_type as i16,
                    plugin.os_arch as i16,
                );
                if existing_map.insert(key, plugin).is_some() {
                    return Err(NGError::ConfigurationError(
                        "duplicate persisted builtin plugin type, version and platform".into(),
                    ));
                }
            }

            let mut to_insert = Vec::new();

            for new_plugin in disk_plugins {
                if let Some(existing) = existing_map.remove(&(
                    new_plugin.plugin_type.clone(),
                    new_plugin.version.clone(),
                    new_plugin.os_type as i16,
                    new_plugin.os_arch as i16,
                )) {
                    if existing.boot_contract == new_plugin.boot_contract
                        && existing.sdk_version == new_plugin.sdk_version
                        && existing.size == new_plugin.size
                        && existing.path == new_plugin.path
                        && existing.checksum == new_plugin.checksum
                        && existing.metadata == new_plugin.metadata
                    {
                        continue;
                    }
                    let mut active: PluginActiveModel = existing.into();

                    // Update fields
                    active.boot_contract = Set(new_plugin.boot_contract);
                    active.sdk_version = Set(new_plugin.sdk_version);
                    active.os_type = Set(new_plugin.os_type.into());
                    active.os_arch = Set(new_plugin.os_arch.into());
                    active.size = Set(new_plugin.size);
                    active.path = Set(new_plugin.path);
                    active.checksum = Set(new_plugin.checksum);
                    active.metadata = Set(new_plugin.metadata);
                    active.updated_at = Set(Some(Utc::now()));

                    active.update(db).await.map_err(|e| {
                        NGError::InitContextError(InitContextError::Primitive(format!(
                            "Update plugin failed: {}",
                            e
                        )))
                    })?;
                } else {
                    // Insert
                    to_insert.push(PluginActiveModel::from(new_plugin));
                }
            }

            if !to_insert.is_empty() {
                Plugin::insert_many(to_insert).exec(db).await.map_err(|e| {
                    NGError::InitContextError(InitContextError::Primitive(format!(
                        "Insert plugins failed: {}",
                        e
                    )))
                })?;
            }

            // Remove obsolete plugins (exist in DB but not on disk)
            if !existing_map.is_empty() {
                tracing::info!(
                    "Removing obsolete builtin plugins: {:?}",
                    existing_map.keys().collect::<Vec<_>>()
                );
                Self::delete_obsolete_plugins(db, existing_map.into_values()).await?;
            }
        } else {
            // Disk is empty, but we might have obsolete plugins in DB
            let existing_plugins = Plugin::find()
                .filter(PluginColumn::Source.eq(StoredSource::BuiltIn))
                .all(db)
                .await
                .map_err(|e| {
                    NGError::InitContextError(InitContextError::Primitive(format!(
                        "Load existing plugins failed: {}",
                        e
                    )))
                })?;

            if !existing_plugins.is_empty() {
                tracing::info!(
                    "Removing all builtin plugins as disk directory is empty/scanned empty"
                );
                Self::delete_obsolete_plugins(db, existing_plugins).await?;
            }
        }
        Ok(())
    }

    async fn delete_obsolete_plugins(
        db: &DatabaseTransaction,
        plugins: impl IntoIterator<Item = PluginModel>,
    ) -> NGResult<()> {
        let plugins = plugins.into_iter().collect::<Vec<_>>();
        for plugin in &plugins {
            if App::find()
                .filter(AppColumn::PluginId.eq(plugin.id))
                .one(db)
                .await
                .map_err(StorageError::database)?
                .is_some()
            {
                return Err(NGError::ConfigurationConflict(format!(
                    "Northward plugin {} version {} is still selected by an app",
                    plugin.plugin_type, plugin.version
                )));
            }
        }
        let ids = plugins
            .into_iter()
            .map(|plugin| plugin.id)
            .collect::<Vec<_>>();
        if !ids.is_empty() {
            Plugin::delete_many()
                .filter(PluginColumn::Id.is_in(ids))
                .exec(db)
                .await
                .map_err(StorageError::database)?;
        }
        Ok(())
    }
}

#[async_trait]
impl BuiltinArtifactStore for SqliteRepository {
    async fn synchronize(
        &self,
        discovered: DiscoveredArtifacts,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<()> {
        let limit = self.writer.application_work_limit();
        if limit == 0 {
            return Err(WriterError::Unavailable.into());
        }
        let mut admission = WriteAdmission {
            class: WriteClass::Control,
            bytes: size_of::<SyncCatalogue>(),
            work: 1,
            deadline: None,
        };
        admission.charge_bytes(
            discovered
                .drivers
                .capacity()
                .checked_mul(size_of::<NewDriver>())
                .ok_or(WriterError::TooLarge)?,
        )?;
        admission.charge_bytes(
            discovered
                .plugins
                .capacity()
                .checked_mul(size_of::<NewPlugin>())
                .ok_or(WriterError::TooLarge)?,
        )?;
        for driver in &discovered.drivers {
            charge_definition(&mut admission, driver, limit)?;
        }
        for plugin in &discovered.plugins {
            charge_definition(&mut admission, plugin, limit)?;
        }
        self.writer
            .submit(admission, || {
                let input = self.writer.retain_input(admission.bytes)?;
                let mut discovered = discovered;
                for driver in &mut discovered.drivers {
                    writer_input::compact_numbers(&mut driver.metadata);
                }
                for plugin in &mut discovered.plugins {
                    writer_input::compact_numbers(&mut plugin.metadata);
                }
                Ok(SyncCatalogue {
                    discovered,
                    limits: *limits,
                    receiving: receiving.clone(),
                    _input: input,
                })
            })
            .await
    }
}

/// Registration of a complete discovery family is one atomic, owned mutation.
struct SyncCatalogue {
    discovered: DiscoveredArtifacts,
    limits: ControlCapacity,
    receiving: Shared<DataLease>,
    _input: ByteLease,
}

impl SyncCatalogue {
    async fn apply(self, tx: &DatabaseTransaction) -> NGResult<()> {
        SqliteRepository::sync_drivers(tx, self.discovered.drivers, &self.limits, &self.receiving)
            .await?;
        SqliteRepository::sync_plugins(tx, self.discovered.plugins).await
    }
}

#[async_trait]
impl WriteCommand for SyncCatalogue {
    type Output = ();
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<()> {
        let tx = begin_writer(db).await?;
        let result = self.apply(&tx).await;
        commit.conclude(tx, result).await
    }
}

#[cfg(test)]
mod builtin_sync_tests {
    use super::*;
    use crate::control_authority::ControlAuthorityRepository;
    use ::uuid::Uuid;
    use ng_gateway_domain::{
        domain::control::{ControlRouteProposal, ControlVerification, ControlVerificationState},
        enums::common::{OsArch, OsType, SourceType},
        settings::ControlSettings,
    };
    use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
    use ng_gateway_sdk::sdk;
    use ng_gateway_test_support::sqlite::InstalledSqlite;
    use sea_orm::{
        ConnectionTrait, Database, DatabaseBackend, QueryOrder, Statement, TransactionTrait,
    };
    use std::error::Error as StdError;

    type TestResult = Result<(), Box<dyn StdError>>;

    async fn database() -> NGResult<(InstalledSqlite, DatabaseConnection)> {
        let installed = InstalledSqlite::new().await?;
        let database = Database::connect(installed.url())
            .await
            .map_err(StorageError::database)?;
        Ok((installed, database))
    }

    fn limits() -> ControlCapacity {
        ControlCapacity::from(&ControlSettings::default())
    }

    #[test]
    fn registration_measures_retained_capacity_and_fences_metadata_work() -> TestResult {
        let mut normal = driver("budget");
        normal.metadata = serde_json::json!({"points": ["x"]});
        let base = registration_cost(&normal, 64)?;
        let mut sparse = String::with_capacity(8192);
        sparse.push('x');
        normal.metadata["points"][0] = sparse.into();
        let retained = registration_cost(&normal, 64)?;
        assert!(retained.bytes >= base.bytes + 8191);
        assert!(matches!(
            registration_cost(&normal, 2),
            Err(WriterError::TooLarge)
        ));
        normal.size = i64::MAX;
        assert_eq!(registration_cost(&normal, 64)?.bytes, retained.bytes);
        Ok(())
    }

    fn driver(protocol: &str) -> NewDriver {
        NewDriver {
            name: format!("package {protocol}"),
            description: None,
            driver_type: protocol.into(),
            source: SourceType::BuiltIn,
            version: "0.0.0-boot".into(),
            boot_contract: sdk::SDK_BOOT_CONTRACT.into(),
            sdk_version: sdk::SDK_VERSION.into(),
            os_type: OsType::Linux,
            os_arch: OsArch::Arm64,
            size: 100,
            path: format!("drivers/builtin/{protocol}.so"),
            checksum: "a".repeat(64),
            metadata: serde_json::json!({}),
        }
    }

    fn plugin(protocol: &str) -> NewPlugin {
        NewPlugin {
            name: format!("package {protocol}"),
            description: None,
            plugin_type: protocol.into(),
            source: SourceType::BuiltIn,
            version: "0.0.0-boot".into(),
            boot_contract: sdk::SDK_BOOT_CONTRACT.into(),
            sdk_version: sdk::SDK_VERSION.into(),
            os_type: OsType::Linux,
            os_arch: OsArch::Arm64,
            size: 100,
            path: format!("plugins/builtin/{protocol}.so"),
            checksum: "a".repeat(64),
            metadata: serde_json::json!({}),
        }
    }

    #[tokio::test]
    async fn distinct_builtin_versions_keep_independent_driver_and_plugin_ids() -> TestResult {
        let (_installed, database) = database().await?;
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let boot_driver = driver("iec61850");
        let mut next_driver = boot_driver.clone();
        next_driver.version = "1.0.0".into();
        next_driver.path = "drivers/builtin/iec61850-1.0.0.so".into();
        next_driver.checksum = "b".repeat(64);
        let boot_plugin = plugin("opcua");
        let mut next_plugin = boot_plugin.clone();
        next_plugin.version = "1.0.0".into();
        next_plugin.path = "plugins/builtin/opcua-1.0.0.so".into();
        next_plugin.checksum = "b".repeat(64);
        SqliteRepository::sync_records(
            &database,
            vec![boot_driver.clone(), next_driver.clone()],
            vec![boot_plugin.clone(), next_plugin.clone()],
            &limits(),
            &receiving,
        )
        .await?;
        let drivers = Driver::find()
            .order_by_asc(DriverColumn::Id)
            .all(&database)
            .await?;
        let plugins = Plugin::find()
            .order_by_asc(PluginColumn::Id)
            .all(&database)
            .await?;
        assert_eq!(drivers.len(), 2);
        assert_eq!(plugins.len(), 2);
        assert_ne!(drivers[0].id, drivers[1].id);
        assert_ne!(plugins[0].id, plugins[1].id);
        SqliteRepository::sync_records(
            &database,
            vec![next_driver.clone(), boot_driver],
            vec![next_plugin.clone(), boot_plugin],
            &limits(),
            &receiving,
        )
        .await?;
        assert_eq!(
            Driver::find()
                .order_by_asc(DriverColumn::Id)
                .all(&database)
                .await?,
            drivers
        );
        assert_eq!(
            Plugin::find()
                .order_by_asc(PluginColumn::Id)
                .all(&database)
                .await?,
            plugins
        );
        assert!(SqliteRepository::sync_records(
            &database,
            vec![next_driver.clone(), next_driver],
            vec![],
            &limits(),
            &receiving
        )
        .await
        .is_err());
        assert!(SqliteRepository::sync_records(
            &database,
            vec![],
            vec![next_plugin.clone(), next_plugin],
            &limits(),
            &receiving
        )
        .await
        .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn selected_plugin_version_cannot_disappear_during_builtin_sync() -> TestResult {
        let (_installed, database) = database().await?;
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let boot = plugin("opcua");
        let mut next = boot.clone();
        next.version = "1.0.0".into();
        next.path = "plugins/builtin/opcua-1.0.0.so".into();
        next.checksum = "b".repeat(64);
        SqliteRepository::sync_records(
            &database,
            vec![],
            vec![boot.clone(), next.clone()],
            &limits(),
            &receiving,
        )
        .await?;
        let before = Plugin::find()
            .order_by_asc(PluginColumn::Id)
            .all(&database)
            .await?;
        database.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO app(plugin_id,name,config,retry_policy,queue_policy) VALUES(?,'fixture','{}','{}','{}')",
            [before[0].id.into()],
        )).await?;
        assert!(SqliteRepository::sync_records(
            &database,
            vec![],
            vec![next.clone()],
            &limits(),
            &receiving
        )
        .await
        .is_err());
        assert_eq!(
            Plugin::find()
                .order_by_asc(PluginColumn::Id)
                .all(&database)
                .await?,
            before
        );
        assert!(
            SqliteRepository::sync_records(&database, vec![], vec![], &limits(), &receiving)
                .await
                .is_err()
        );
        App::delete_many().exec(&database).await?;
        SqliteRepository::sync_records(&database, vec![], vec![next], &limits(), &receiving)
            .await?;
        let after = Plugin::find().all(&database).await?;
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, before[1].id);
        Ok(())
    }

    #[tokio::test]
    async fn rejected_artifact_change_rolls_back_earlier_updates_and_keeps_definitions_queryable(
    ) -> TestResult {
        let (_installed, database) = database().await?;
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let first = driver("modbus");
        let second = driver("iec61850");
        SqliteRepository::sync_records(
            &database,
            vec![first.clone(), second.clone()],
            vec![],
            &limits(),
            &receiving,
        )
        .await?;
        let before = Driver::find()
            .order_by_asc(DriverColumn::Id)
            .all(&database)
            .await?;
        database.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,
            "CREATE TRIGGER unresolved_control_fixture BEFORE UPDATE ON driver WHEN OLD.driver_type = 'iec61850' BEGIN SELECT RAISE(ABORT, 'unresolved control freezes artifact'); END;".to_owned())).await?;
        SqliteRepository::sync_records(
            &database,
            vec![first.clone(), second.clone()],
            vec![],
            &limits(),
            &receiving,
        )
        .await?;
        let mut changed_first = first;
        changed_first.checksum = "c".repeat(64);
        let mut changed_second = second;
        changed_second.checksum = "b".repeat(64);
        let result = SqliteRepository::sync_records(
            &database,
            vec![changed_first, changed_second],
            vec![],
            &limits(),
            &receiving,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            Driver::find()
                .order_by_asc(DriverColumn::Id)
                .all(&database)
                .await?,
            before
        );
        Ok(())
    }

    #[tokio::test]
    async fn renamed_builtin_keeps_its_version_id_and_duplicate_discovery_is_atomic() -> TestResult
    {
        let (_installed, database) = database().await?;
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let first = driver("modbus");
        SqliteRepository::sync_records(
            &database,
            vec![first.clone()],
            vec![],
            &limits(),
            &receiving,
        )
        .await?;
        let before = Driver::find()
            .one(&database)
            .await?
            .ok_or("missing seed driver")?;
        let mut renamed = first;
        renamed.name = "changed package label".into();
        SqliteRepository::sync_records(
            &database,
            vec![renamed.clone()],
            vec![],
            &limits(),
            &receiving,
        )
        .await?;
        let after = Driver::find()
            .one(&database)
            .await?
            .ok_or("missing updated driver")?;
        assert_eq!(after.id, before.id);
        assert_eq!(
            after.name, before.name,
            "operator display name is preserved"
        );
        assert_eq!(after.version, "0.0.0-boot");
        assert!(SqliteRepository::sync_records(
            &database,
            vec![renamed.clone(), renamed],
            vec![],
            &limits(),
            &receiving
        )
        .await
        .is_err());
        assert_eq!(Driver::find().all(&database).await?, vec![after]);
        Ok(())
    }

    #[tokio::test]
    async fn changed_builtin_atomically_invalidates_verified_routes_and_keeps_their_audit(
    ) -> TestResult {
        let (_installed, database) = database().await?;
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let limits = limits();
        let first = driver("modbus");
        SqliteRepository::sync_records(&database, vec![first.clone()], vec![], &limits, &receiving)
            .await?;
        let registered = Driver::find()
            .one(&database)
            .await?
            .ok_or("missing driver")?;
        database.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "INSERT INTO channel(id,driver_id,name,collection_type,period,report_type,status,connection_policy,driver_config) VALUES(1,?,'fixture',1,500,0,0,'{}','{}')", [registered.id.into()],
        )).await?;
        database.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,
            "INSERT INTO device(id,channel_id,device_name,device_type,status,driver_config) VALUES(7,1,'fixture','fixture',0,'{}')",
        )).await?;
        let authority = Uuid::new_v4().try_into()?;
        let setup_tx = database.begin().await?;
        ControlAuthorityRepository::create(
            &setup_tx,
            authority,
            "fixture".into(),
            "test:engineer",
            &limits,
            &receiving,
        )
        .await?;
        let verification = || ControlVerification {
            principal: "test:engineer".into(),
            reason: "Fixture identity confirmed".into(),
            evidence: serde_json::json!({"isolated":true}),
        };
        ControlAuthorityRepository::verify(
            &setup_tx,
            authority,
            1_i64.try_into()?,
            verification(),
            &limits,
            &receiving,
        )
        .await?;
        ControlAuthorityRepository::propose_route(
            &setup_tx,
            ControlRouteProposal {
                authority_id: authority,
                channel_id: 1.try_into()?,
                device_id: 7.try_into()?,
                expected_revision: None,
                route_snapshot: serde_json::json!({"fixture":true}),
            },
            "test:engineer",
            "Fixture route",
            &limits,
            &receiving,
        )
        .await?;
        let before = ControlAuthorityRepository::verify_route(
            &setup_tx,
            7.try_into()?,
            1_i64.try_into()?,
            verification(),
            &limits,
            &receiving,
        )
        .await?;
        setup_tx.commit().await?;
        let mut updated = first;
        updated.checksum = "b".repeat(64);
        SqliteRepository::sync_records(&database, vec![updated], vec![], &limits, &receiving)
            .await?;
        let after = ControlAuthorityRepository::read_route(&database, 7.try_into()?, &receiving)
            .await?
            .ok_or("missing route")?;
        assert_eq!(after.state, ControlVerificationState::Unverified);
        assert!(after.revision > before.revision);
        assert_ne!(
            after.configuration_fingerprint,
            before.configuration_fingerprint
        );
        assert!(after.verified_by.is_none());
        let recorded = database
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT principal,kind FROM control_authority_event ORDER BY id DESC LIMIT 1",
            ))
            .await?
            .ok_or("missing invalidation evidence")?;
        assert_eq!(
            recorded.try_get::<String>("", "principal")?,
            "system:driver-lifecycle"
        );
        assert_eq!(recorded.try_get::<String>("", "kind")?, "routeProposed");
        Ok(())
    }
}
