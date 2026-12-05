//! A retained C callback can only reach the application run which issued it.

use ng_gateway_common::log::{driver, host::Logger, plugin, InstalledLogging};
use ng_gateway_domain::{error::NGError, lifecycle::tasks::ProcessTasks, settings::Settings};
use ng_gateway_runtime::{
    admission::ByteBudget,
    cancellation::{Authority, Cancellation},
    execution::RuntimeOwner,
};
use ng_gateway_sdk::ffi::abi::NgLogSink;
use std::{error::Error, fs, path::Path, time::Duration};
use tokio::{runtime::Builder, time};
use uuid::Uuid;

fn emit(sink: NgLogSink, message: &str) -> Result<(), Box<dyn Error>> {
    let payload = serde_json::to_vec(
        &serde_json::json!({"ts":1,"levelU8":2,"target":"original-native-target","message":message}),
    )?;
    let write = sink
        .emit_json
        .ok_or("creation omitted the native log callback")?;
    // SAFETY: The caller retains the original handle and this initialized payload through the call.
    unsafe {
        write(sink.user_data, payload.as_ptr(), payload.len() as u64);
    }
    Ok(())
}

fn records(directory: &Path) -> Result<String, Box<dyn Error>> {
    let mut records = String::new();
    for entry in fs::read_dir(directory)? {
        records.push_str(&fs::read_to_string(entry?.path())?);
    }
    Ok(records)
}

#[test]
fn both_native_callbacks_retire_with_their_original_logging_run() -> Result<(), Box<dyn Error>> {
    let install = tempfile::tempdir()?;
    let original = ByteBudget::try_new(32 * 1024 * 1024)?;
    let runtime = RuntimeOwner::build(
        Builder::new_multi_thread().worker_threads(2).enable_all(),
        original.clone(),
    )?;
    let begin = |label: &str| -> Result<_, Box<dyn Error>> {
        let settings = Settings::from_toml(
            install.path().join("gateway.toml"),
            &format!(
                "[general]\nruntime_dir={:?}\n[logging.output.file]\nenabled=true\ndir={label:?}\n",
                install.path()
            ),
        )?;
        let shutdown = Cancellation::from(Authority::new(original.clone())?);
        let tasks = ProcessTasks::new(
            &original,
            runtime.context().handle().clone(),
            Uuid::new_v4(),
            8,
            shutdown.clone(),
        )?;
        let mut logger = Logger::new(
            None,
            settings.paths().clone(),
            settings.logging.file_writer,
            &original,
        );
        let logs = runtime.runtime().block_on(InstalledLogging::install(
            &mut logger,
            &settings,
            shutdown.clone(),
            runtime.context(),
            &tasks,
        ))?;
        Ok((logger, logs, shutdown, tasks))
    };
    let stop = |log: &Logger,
                installed: &InstalledLogging,
                shutdown: &Cancellation,
                tasks: &ProcessTasks|
     -> Result<(), Box<dyn Error>> {
        shutdown.cancel();
        installed.close_ingress();
        tasks.registry.close();
        runtime.runtime().block_on(async {
            let retire_logging = async {
                assert!(installed.join_driver().await?);
                assert!(installed.join_plugin().await?);
                installed.join_cleanup().await?;
                assert!(log.retire().await?);
                Ok::<_, NGError>(())
            };
            let (logging, registry) = time::timeout(Duration::from_secs(5), async {
                tokio::join!(retire_logging, tasks.registry.drive())
            })
            .await?;
            logging?;
            registry?;
            Ok::<_, Box<dyn Error>>(())
        })?;
        assert_eq!(tasks.registry.totals(), (1, 0));
        Ok(())
    };
    let (logger, logs, shutdown, tasks) = begin("first")?;
    let old_driver = driver::create_sink(
        &logs.controller(),
        1,
        "wire".into(),
        &original,
        runtime.context().handle(),
    );
    let old_plugin = plugin::create_sink(
        &logs.controller(),
        2,
        "broker".into(),
        &original,
        runtime.context().handle(),
    );
    emit(old_driver.sink(), "first-driver-record")?;
    emit(old_plugin.sink(), "first-plugin-record")?;
    stop(&logger, &logs, &shutdown, &tasks)?;
    let before = records(&install.path().join("first"))?;
    assert!(before.contains("first-driver-record") && before.contains("first-plugin-record"));
    let (logger, logs, shutdown, tasks) = begin("second")?;
    let fresh_driver = driver::create_sink(
        &logs.controller(),
        1,
        "wire".into(),
        &original,
        runtime.context().handle(),
    );
    let fresh_plugin = plugin::create_sink(
        &logs.controller(),
        2,
        "broker".into(),
        &original,
        runtime.context().handle(),
    );
    emit(old_driver.sink(), "stale-driver-record")?;
    emit(old_plugin.sink(), "stale-plugin-record")?;
    emit(fresh_driver.sink(), "current-driver-record")?;
    emit(fresh_plugin.sink(), "current-plugin-record")?;
    stop(&logger, &logs, &shutdown, &tasks)?;
    let current = records(&install.path().join("second"))?;
    assert!(!current.contains("stale-") && !current.contains("first-driver-record"));
    assert!(current.contains("current-driver-record") && current.contains("current-plugin-record"));
    assert!(!records(&install.path().join("first"))?.contains("stale-"));
    Ok(())
}
