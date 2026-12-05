//! Exercise the installed reader and single writer through the native artifact ports.

use ng_gateway_domain::{
    domain::{driver::NewDriver, plugin::NewPlugin},
    enums::common::{OsArch, OsType, SourceType},
    error::NGError,
    ports::builtin_artifacts::{BuiltinArtifactStore, DiscoveredArtifacts},
    settings::ControlSettings,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use ng_gateway_sdk::sdk;
use ng_gateway_test_support::sqlite::InstalledSqlite;
use serde_json::json;
use std::error::Error as StdError;

#[tokio::test]
async fn installed_artifact_registration_reconciles_identity_and_survives_restart(
) -> Result<(), Box<dyn StdError>> {
    let database = InstalledSqlite::new().await?;
    let installed = database.open_repository().await?;
    let budget = ByteBudget::try_new(16 * 1024 * 1024)?;
    let receiving = Shared::try_new(&budget, || DataLease::from(ByteLease::new(budget.clone())))?;
    let path = "drivers/custom/test-driver.so";
    let plugin_path = "plugins/custom/test-plugin.so";
    let digest = "c".repeat(64);
    let driver = NewDriver {
        name: "test driver".into(),
        description: None,
        driver_type: "test-driver".into(),
        source: SourceType::Custom,
        version: "1.0".into(),
        boot_contract: "boot".into(),
        sdk_version: sdk::SDK_VERSION.into(),
        os_type: OsType::Linux,
        os_arch: OsArch::Arm64,
        size: 123,
        path: path.into(),
        checksum: digest.clone(),
        metadata: json!({"input": [true, "registered"]}),
    };
    let plugin = NewPlugin {
        name: "test plugin".into(),
        description: None,
        plugin_type: "test-plugin".into(),
        source: SourceType::Custom,
        version: "1.0".into(),
        boot_contract: "boot".into(),
        sdk_version: sdk::SDK_VERSION.into(),
        os_type: OsType::Linux,
        os_arch: OsArch::Arm64,
        size: 456,
        path: plugin_path.into(),
        checksum: digest.clone(),
        metadata: json!({"output": [false, "registered"]}),
    };
    let drivers = installed.driver_registrations();
    let plugins = installed.plugin_registrations();
    let limits = (&ControlSettings::default()).into();
    let mut builtin_driver = NewDriver {
        driver_type: "builtin-driver".into(),
        source: SourceType::BuiltIn,
        path: "drivers/builtin/driver.so".into(),
        ..driver.clone()
    };
    let mut builtin_plugin = NewPlugin {
        plugin_type: "builtin-plugin".into(),
        source: SourceType::BuiltIn,
        path: "plugins/builtin/plugin.so".into(),
        ..plugin.clone()
    };
    installed
        .synchronize(
            DiscoveredArtifacts {
                drivers: vec![builtin_driver.clone()],
                plugins: vec![builtin_plugin.clone()],
            },
            &limits,
            &receiving,
        )
        .await?;
    let builtin_driver_id = drivers
        .registered_artifact(&builtin_driver.path, &digest)
        .await?
        .ok_or("missing builtin driver")?;
    let builtin_plugin_id = plugins
        .registered_artifact(&builtin_plugin.path, &digest)
        .await?
        .ok_or("missing builtin plugin")?;
    assert!(matches!(
        drivers.remove(builtin_driver_id, &receiving).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert!(matches!(
        plugins.remove(builtin_plugin_id).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    builtin_driver.checksum = "b".repeat(64);
    builtin_plugin.checksum = builtin_driver.checksum.clone();
    installed
        .synchronize(
            DiscoveredArtifacts {
                drivers: vec![builtin_driver.clone()],
                plugins: vec![builtin_plugin.clone()],
            },
            &limits,
            &receiving,
        )
        .await?;
    assert_eq!(
        drivers
            .registered_artifact(&builtin_driver.path, &builtin_driver.checksum)
            .await?,
        Some(builtin_driver_id)
    );
    assert_eq!(
        plugins
            .registered_artifact(&builtin_plugin.path, &builtin_plugin.checksum)
            .await?,
        Some(builtin_plugin_id)
    );
    installed
        .synchronize(
            DiscoveredArtifacts {
                drivers: Vec::new(),
                plugins: Vec::new(),
            },
            &limits,
            &receiving,
        )
        .await?;
    assert_eq!(
        drivers
            .registered_artifact(&builtin_driver.path, &builtin_driver.checksum)
            .await?,
        None
    );
    assert_eq!(
        plugins
            .registered_artifact(&builtin_plugin.path, &builtin_plugin.checksum)
            .await?,
        None
    );
    let (left, right) = tokio::join!(
        drivers.register(driver.clone(), &receiving),
        drivers.register(driver, &receiving)
    );
    let driver_id = match (left, right) {
        (Ok(row), Err(NGError::ConfigurationConflict(_)))
        | (Err(NGError::ConfigurationConflict(_)), Ok(row)) => row.id,
        _ => return Err("concurrent registrations must produce one id and one conflict".into()),
    };
    let plugin_id = plugins.register(plugin.clone()).await?;
    assert!(matches!(
        plugins.register(plugin).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert_eq!(
        drivers.registered_artifact(path, &"d".repeat(64)).await?,
        None
    );
    assert_eq!(
        plugins.registered_artifact("other-file", &digest).await?,
        None
    );
    drop((drivers, plugins));
    installed.close().await?;
    drop(installed);

    let installed = database.open_repository().await?;
    let drivers = installed.driver_registrations();
    let plugins = installed.plugin_registrations();
    assert_eq!(
        drivers.registered_artifact(path, &digest).await?,
        Some(driver_id)
    );
    assert_eq!(
        plugins.registered_artifact(plugin_path, &digest).await?,
        Some(plugin_id)
    );
    assert_eq!(
        drivers
            .remove(driver_id, &receiving)
            .await?
            .as_deref()
            .map(String::as_str),
        Some(path)
    );
    assert_eq!(plugins.remove(plugin_id).await?, plugin_path);
    assert_eq!(drivers.registered_artifact(path, &digest).await?, None);
    assert_eq!(
        plugins.registered_artifact(plugin_path, &digest).await?,
        None
    );
    installed.close().await?;
    Ok(())
}
