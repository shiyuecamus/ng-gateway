//! Native artifact startup belongs to runtime assembly; protected mutations use repositories.
use ng_gateway_error::{init::InitContextError, NGError, NGResult};
use ng_gateway_models::{
    constants::{BUILTIN_DIR, DRIVER_DIR, PLUGIN_DIR},
    domain::{control::ControlCapacity, driver::NewDriver, plugin::NewPlugin},
    entities::{
        app::{Column as AppColumn, Entity as App},
        driver::{ActiveModel as DriverActiveModel, Column as DriverColumn, Entity as Driver},
        plugin::{
            ActiveModel as PluginActiveModel, Column as PluginColumn, Entity as Plugin,
            Model as PluginModel,
        },
    },
    enums::common::SourceType,
};
use ng_gateway_repository::driver::DriverRepository;
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use ng_gateway_sdk::{
    bin_inspect::BinaryOsType, northward::probe::probe_north_library,
    plugin_identity::resident::NativeImageRegistry, southward::probe::probe_driver_library,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait,
    IntoActiveModel, QueryFilter, Set, TransactionTrait,
};
use std::{
    collections::{HashMap, HashSet},
    env,
    path::Path,
    sync::Arc,
};
use tokio::fs::{metadata, read_dir, try_exists};

/// Discover native packages and publish their protected definitions before runtime activation.
pub(crate) struct BuiltinArtifacts;

impl BuiltinArtifacts {
    pub(crate) async fn sync(
        db: &DatabaseConnection,
        images: Arc<NativeImageRegistry>,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<()> {
        tracing::info!("Starting builtin artifacts synchronization...");

        // Complete both bounded native scans before opening the database transaction.
        let drivers = Self::scan_builtin_drivers(Arc::clone(&images)).await?;
        let plugins = Self::scan_builtin_plugins(images).await?;
        Self::sync_records(db, drivers, plugins, limits, receiving).await?;
        tracing::info!("Builtin artifacts synchronization completed.");
        Ok(())
    }

    /// Commit one complete discovery result or retain every previous definition.
    async fn sync_records(
        db: &DatabaseConnection,
        drivers: Vec<NewDriver>,
        plugins: Vec<NewPlugin>,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<()> {
        let transaction = db.begin().await?;
        let result = async {
            Self::sync_drivers(&transaction, drivers, limits, receiving).await?;
            Self::sync_plugins(&transaction, plugins).await
        }
        .await;
        if let Err(error) = result {
            transaction.rollback().await?;
            return Err(error);
        }
        transaction.commit().await?;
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
                .filter(DriverColumn::Source.eq(SourceType::BuiltIn))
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
                    active.os_type = Set(new_driver.os_type);
                    active.os_arch = Set(new_driver.os_arch);
                    active.size = Set(new_driver.size);
                    active.path = Set(new_driver.path);
                    active.checksum = Set(new_driver.checksum);
                    active.metadata = Set(new_driver.metadata);
                    active.updated_at = Set(Some(chrono::Utc::now()));

                    DriverRepository::update(active, db, limits, receiving)
                        .await
                        .map_err(|error| error.into_received_error(receiving))?;
                } else {
                    // Insert
                    to_insert.push(new_driver.into_active_model());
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
                    DriverRepository::delete(id, db, receiving)
                        .await
                        .map_err(|error| error.into_received_error(receiving))?;
                }
            }
        } else {
            // Disk is empty, but we might have obsolete drivers in DB
            let existing_drivers = Driver::find()
                .filter(DriverColumn::Source.eq(SourceType::BuiltIn))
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
                    DriverRepository::delete(id, db, receiving)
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
                .filter(PluginColumn::Source.eq(SourceType::BuiltIn))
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
                    active.os_type = Set(new_plugin.os_type);
                    active.os_arch = Set(new_plugin.os_arch);
                    active.size = Set(new_plugin.size);
                    active.path = Set(new_plugin.path);
                    active.checksum = Set(new_plugin.checksum);
                    active.metadata = Set(new_plugin.metadata);
                    active.updated_at = Set(Some(chrono::Utc::now()));

                    active.update(db).await.map_err(|e| {
                        NGError::InitContextError(InitContextError::Primitive(format!(
                            "Update plugin failed: {}",
                            e
                        )))
                    })?;
                } else {
                    // Insert
                    to_insert.push(new_plugin.into_active_model());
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
                .filter(PluginColumn::Source.eq(SourceType::BuiltIn))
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
                .await?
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
                .await?;
        }
        Ok(())
    }

    async fn scan_builtin_drivers(
        images: Arc<NativeImageRegistry>,
    ) -> Result<Vec<NewDriver>, DbErr> {
        let directory = Path::new(DRIVER_DIR).join(BUILTIN_DIR);
        if !try_exists(&directory)
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?
        {
            return Ok(Vec::new());
        }
        let mut entries = read_dir(&directory)
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?;
        let mut records = Vec::new();
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?
        {
            let path = entry.path();
            if !metadata(&path)
                .await
                .map_err(|error| DbErr::Custom(error.to_string()))?
                .is_file()
                || path.extension().and_then(|extension| extension.to_str())
                    != Some(BinaryOsType::current().expected_driver_ext())
            {
                continue;
            }
            let probe = probe_driver_library(Arc::clone(&images), &path)
                .await
                .map_err(|error| {
                    DbErr::Custom(format!(
                        "Failed to inspect builtin {}: {error}",
                        path.display()
                    ))
                })?;
            let metadata = serde_json::to_value(&probe.metadata)
                .map_err(|error| DbErr::Custom(error.to_string()))?;
            records.push(NewDriver {
                name: probe.name,
                description: probe.description,
                driver_type: probe.driver_type,
                source: SourceType::BuiltIn,
                version: probe.version,
                boot_contract: probe.boot_contract,
                sdk_version: probe.sdk_version,
                os_type: probe.os_type.into(),
                os_arch: probe.os_arch.into(),
                size: probe.size,
                path: normalize_runtime_relative_path(&path),
                checksum: probe.checksum,
                metadata,
            });
        }
        Ok(records)
    }

    async fn scan_builtin_plugins(
        images: Arc<NativeImageRegistry>,
    ) -> Result<Vec<NewPlugin>, DbErr> {
        let directory = Path::new(PLUGIN_DIR).join(BUILTIN_DIR);
        if !try_exists(&directory)
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?
        {
            return Ok(Vec::new());
        }
        let mut entries = read_dir(&directory)
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?;
        let mut records = Vec::new();
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?
        {
            let path = entry.path();
            if !metadata(&path)
                .await
                .map_err(|error| DbErr::Custom(error.to_string()))?
                .is_file()
                || path.extension().and_then(|extension| extension.to_str())
                    != Some(BinaryOsType::current().expected_driver_ext())
            {
                continue;
            }
            let probe = probe_north_library(Arc::clone(&images), &path)
                .await
                .map_err(|error| {
                    DbErr::Custom(format!(
                        "Failed to inspect builtin {}: {error}",
                        path.display()
                    ))
                })?;
            let metadata = serde_json::to_value(&probe.metadata)
                .map_err(|error| DbErr::Custom(error.to_string()))?;
            records.push(NewPlugin {
                name: probe.name,
                description: probe.description,
                plugin_type: probe.plugin_type,
                source: SourceType::BuiltIn,
                version: probe.version,
                boot_contract: probe.boot_contract,
                sdk_version: probe.sdk_version,
                os_type: probe.os_type.into(),
                os_arch: probe.os_arch.into(),
                size: probe.size,
                path: normalize_runtime_relative_path(&path),
                checksum: probe.checksum,
                metadata,
            });
        }
        Ok(records)
    }
}

/// Normalize an artifact path so it can be stored in the database safely.
///
/// # Design
/// - Always prefer runtime-root-relative paths (e.g. `drivers/builtin/libng_driver_xxx.so`).
/// - If an absolute path is provided, we try to strip the current working directory prefix.
///   This makes the path stable when users relocate `general.runtime_dir`.
fn normalize_runtime_relative_path(path: &Path) -> String {
    if path.is_absolute() {
        if let Ok(cwd) = env::current_dir() {
            if let Ok(rel) = path.strip_prefix(&cwd) {
                return rel.to_string_lossy().to_string();
            }
        }
    }
    path.to_string_lossy().to_string()
}

#[cfg(test)]
mod builtin_sync_tests {
    use super::*;
    use ng_gateway_models::{
        domain::control::{ControlRouteProposal, ControlVerification, ControlVerificationState},
        enums::common::{OsArch, OsType},
        settings::ControlSettings,
    };
    use ng_gateway_repository::control_authority::ControlAuthorityRepository;
    use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
    use sea_orm::{ConnectionTrait, Database, DatabaseBackend, QueryOrder, Statement};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    async fn database() -> Result<DatabaseConnection, DbErr> {
        let database = Database::connect("sqlite::memory:").await?;
        ng_gateway_storage::boot::initialize(&database).await?;
        Ok(database)
    }

    fn limits() -> ControlCapacity {
        ControlCapacity::from(&ControlSettings::default())
    }

    fn driver(protocol: &str) -> NewDriver {
        NewDriver {
            name: format!("package {protocol}"),
            description: None,
            driver_type: protocol.into(),
            source: SourceType::BuiltIn,
            version: "0.0.0-boot".into(),
            boot_contract: ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.into(),
            sdk_version: ng_gateway_sdk::sdk::SDK_VERSION.into(),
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
            boot_contract: ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.into(),
            sdk_version: ng_gateway_sdk::sdk::SDK_VERSION.into(),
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
        let database = database().await?;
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
        BuiltinArtifacts::sync_records(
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
        BuiltinArtifacts::sync_records(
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
        assert!(BuiltinArtifacts::sync_records(
            &database,
            vec![next_driver.clone(), next_driver],
            vec![],
            &limits(),
            &receiving
        )
        .await
        .is_err());
        assert!(BuiltinArtifacts::sync_records(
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
        let database = database().await?;
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let boot = plugin("opcua");
        let mut next = boot.clone();
        next.version = "1.0.0".into();
        next.path = "plugins/builtin/opcua-1.0.0.so".into();
        next.checksum = "b".repeat(64);
        BuiltinArtifacts::sync_records(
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
        assert!(BuiltinArtifacts::sync_records(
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
            BuiltinArtifacts::sync_records(&database, vec![], vec![], &limits(), &receiving)
                .await
                .is_err()
        );
        App::delete_many().exec(&database).await?;
        BuiltinArtifacts::sync_records(&database, vec![], vec![next], &limits(), &receiving)
            .await?;
        let after = Plugin::find().all(&database).await?;
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, before[1].id);
        Ok(())
    }

    #[tokio::test]
    async fn rejected_artifact_change_rolls_back_earlier_updates_and_keeps_definitions_queryable(
    ) -> TestResult {
        let database = database().await?;
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let first = driver("modbus");
        let second = driver("iec61850");
        BuiltinArtifacts::sync_records(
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
        BuiltinArtifacts::sync_records(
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
        let result = BuiltinArtifacts::sync_records(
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
        let database = database().await?;
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let first = driver("modbus");
        BuiltinArtifacts::sync_records(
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
        BuiltinArtifacts::sync_records(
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
        assert!(BuiltinArtifacts::sync_records(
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
        let database = database().await?;
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let limits = limits();
        let first = driver("modbus");
        BuiltinArtifacts::sync_records(&database, vec![first.clone()], vec![], &limits, &receiving)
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
        let authority = uuid::Uuid::new_v4().try_into()?;
        ControlAuthorityRepository::create(
            &database,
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
            &database,
            authority,
            1,
            verification(),
            &limits,
            &receiving,
        )
        .await?;
        ControlAuthorityRepository::propose_route(
            &database,
            ControlRouteProposal {
                authority_id: authority,
                channel_id: 1,
                device_id: 7,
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
            &database,
            7,
            1,
            verification(),
            &limits,
            &receiving,
        )
        .await?;
        let mut updated = first;
        updated.checksum = "b".repeat(64);
        BuiltinArtifacts::sync_records(&database, vec![updated], vec![], &limits, &receiving)
            .await?;
        let after = ControlAuthorityRepository::read_route(&database, 7, &receiving)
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
