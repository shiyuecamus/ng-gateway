use super::*;
use ng_gateway_domain::{
    domain::{
        resource_quota::{
            app_configuration::AppConfigurationQuotaPatch,
            auth_admission::AuthAdmissionQuotaPatch,
            control_admission::ControlAdmissionQuotaPatch,
            engineering_admission::EngineeringAdmissionQuotaPatch,
            ethernet_capture::EthernetCaptureQuotaPatch,
            native_libraries::NativeLibraryQuotaPatch,
            northward_events::{NorthwardEventsQuotaKey, NorthwardEventsQuotaPatch},
            northward_queue::{NorthwardEventQueueLimit, NorthwardEventQueueQuotaPatch},
            southward_configuration::SouthwardConfigurationQuotaPatch,
            southward_materials::SouthwardMaterialQuotaPatch,
            southward_retained_state::SouthwardRetainedStateQuotaPatch,
            web_http_ingress::HttpIngressQuotaPatch,
            web_template_workbook::WebTemplateWorkbookQuotaPatch,
            QuotaEffectMode,
        },
        system_settings::PatchNorthwardSettingsRequest,
    },
    error::auth::AuthError,
};
use std::error::Error;
#[cfg(unix)]
use std::os::unix::fs as unix_fs;

type TestResult = Result<(), Box<dyn Error>>;

#[test]
fn first_workbook_write_persists_the_actual_web_profile_for_untouched_defaults() -> TestResult {
    let root = tempfile::tempdir()?;
    let source = root.path().join("gateway.toml");
    fs::write(
        &source,
        "# selected file\n[web.template_import]\nmax_jobs = 2\n",
    )?;
    let settings = Settings::new(source.to_string_lossy().into_owned())?;
    let baseline = WebTemplateWorkbookQuotaPatch::values(&settings);
    let configuration_before = configuration::<WebTemplateWorkbookQuotaPatch>(&settings)?;
    assert!(configuration_before
        .fields
        .iter()
        .all(|field| !field.file_value_present));
    let patch = WebTemplateWorkbookQuotaPatch {
        max_entries: Some(QuotaAmount(1)),
        ..Default::default()
    };
    let proposed = preview(
        &settings,
        configuration_before.source_hash.as_deref(),
        patch,
    )?;
    let mut expected = baseline;
    expected.template.limits.max_entries = 1;
    assert_eq!(proposed.desired, expected);
    let prepared = QuotaFileWriter::open(&settings)?
        .prepare(configuration_before.source_hash.as_deref(), patch)?;
    let after = prepared.after_hash().to_owned();
    let persisted = prepared.persist(|| Ok(()))?;
    assert_eq!(
        persisted.confirm_persisted::<WebTemplateWorkbookQuotaPatch>(&after)?,
        expected
    );
    let captured = fs::read_to_string(source)?;
    assert!(captured.contains("# selected file"));
    let configuration_after = configuration::<WebTemplateWorkbookQuotaPatch>(&settings)?;
    assert!(configuration_after
        .fields
        .iter()
        .all(|field| field.file_value_present));
    Ok(())
}

#[test]
fn editing_a_present_partial_workbook_table_keeps_its_existing_defaults() -> TestResult {
    let root = tempfile::tempdir()?;
    let source = root.path().join("gateway.toml");
    fs::write(
        &source,
        "[general.runtime]\nmanaged_bytes = 1073741824\nstorage_bytes = 1073741824\n\
         [web.template_import]\ncapacity_bytes = 536870912\n\
         [web.template_import.limits]\nmax_entries = 12 # keep\n",
    )?;
    let settings = Settings::new(source.to_string_lossy().into_owned())?;
    let configuration_before = configuration::<WebTemplateWorkbookQuotaPatch>(&settings)?;
    let mut expected = WebTemplateWorkbookQuotaPatch::values(&settings);
    assert_eq!(expected.template.limits.max_file_bytes, 16 * 1024 * 1024);
    expected.template.limits.max_entries = 13;
    let patch = WebTemplateWorkbookQuotaPatch {
        max_entries: Some(QuotaAmount(13)),
        ..Default::default()
    };
    let prepared = QuotaFileWriter::open(&settings)?
        .prepare(configuration_before.source_hash.as_deref(), patch)?;
    let after = prepared.after_hash().to_owned();
    let committed = prepared.persist(|| Ok(()))?;
    assert_eq!(
        committed.confirm_persisted::<WebTemplateWorkbookQuotaPatch>(&after)?,
        expected
    );
    assert!(fs::read_to_string(source)?.contains("max_entries = 13 # keep"));
    let config = configuration::<WebTemplateWorkbookQuotaPatch>(&settings)?;
    assert_eq!(
        config
            .fields
            .iter()
            .filter(|field| field.file_value_present)
            .count(),
        1
    );
    Ok(())
}

#[test]
fn http_ingress_file_uses_exact_restart_definition() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("gateway.toml");
    fs::write(
        &path,
        "[web]\nmax_pending_requests = 8\nmanagement_json_bytes = 4096\n\
         json_body_timeout_ms = 6000\nworkers = 2\n",
    )?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let config = configuration::<HttpIngressQuotaPatch>(&settings)?;
    assert_eq!(config.fields.len(), 3);
    assert!(config
        .fields
        .iter()
        .all(|field| matches!(field.effect_mode, QuotaEffectMode::RestartProcess)));
    let source_hash = config.source_hash.as_deref();
    let invalid = HttpIngressQuotaPatch {
        management_json_bytes: Some(QuotaAmount(1023)),
        ..Default::default()
    };
    assert!(matches!(
        preview(&settings, source_hash, invalid),
        Err(NGError::ConfigurationError(_))
    ));
    let proposal = HttpIngressQuotaPatch {
        max_pending_requests: Some(QuotaAmount(16)),
        management_json_bytes: Some(QuotaAmount(1024)),
        json_body_timeout_ms: Some(QuotaAmount(4500)),
    };
    let prepared = QuotaFileWriter::open(&settings)?.prepare(source_hash, proposal)?;
    let desired_hash = prepared.after_hash().to_owned();
    let committed = prepared.persist(|| Ok(()))?;
    let observed = committed.confirm_persisted::<HttpIngressQuotaPatch>(&desired_hash)?;
    assert_eq!(
        (
            observed.max_pending_requests,
            observed.management_json_bytes,
            observed.json_body_timeout_ms
        ),
        (16, 1024, 4500)
    );
    assert_eq!(settings.web.max_pending_requests, 8);
    assert_eq!(
        Settings::new(path.to_string_lossy().into_owned())?
            .web
            .workers,
        2
    );
    Ok(())
}

#[test]
fn auth_job_and_crypto_settings_follow_the_original_startup_policy() -> TestResult {
    let root = tempfile::tempdir()?;
    let p = root.path().join("gateway.toml");
    fs::write(
        &p,
        "[web.authentication]\nmax_pending = 8\nmax_crypto_workers = 2\n\
                   request_timeout_ms = 4000\nmax_sessions = 16\n",
    )?;
    let settings = Settings::new(p.to_string_lossy().into_owned())?;
    let v = configuration::<AuthAdmissionQuotaPatch>(&settings)?;
    assert_eq!(v.fields.len(), 3);
    assert!(v
        .fields
        .iter()
        .all(|f| matches!(f.effect_mode, QuotaEffectMode::RestartProcess)));
    let hash = v.source_hash.as_deref();
    let wrong = AuthAdmissionQuotaPatch {
        max_crypto_workers: Some(QuotaAmount(9)),
        ..Default::default()
    };
    assert!(matches!(
        preview(&settings, hash, wrong),
        Err(NGError::ConfigurationError(_))
    ));
    let patch = AuthAdmissionQuotaPatch {
        max_pending: Some(QuotaAmount(6)),
        max_crypto_workers: Some(QuotaAmount(3)),
        request_timeout_ms: Some(QuotaAmount(6500)),
    };
    let prepared = QuotaFileWriter::open(&settings)?.prepare(hash, patch)?;
    let desired_hash = prepared.after_hash().to_owned();
    let committed = prepared.persist(|| Ok(()))?;
    let observed = committed.confirm_persisted::<AuthAdmissionQuotaPatch>(&desired_hash)?;
    assert_eq!(
        (
            observed.max_pending,
            observed.max_crypto_workers,
            observed.request_timeout_ms
        ),
        (6, 3, 6500)
    );
    assert_eq!(settings.web.authentication.max_pending, 8);
    assert_eq!(
        Settings::new(p.to_string_lossy().into_owned())?
            .web
            .authentication
            .max_sessions,
        16
    );
    Ok(())
}

#[test]
fn selected_engineering_file_enforces_model_reservation_and_restarts() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("gateway.toml");
    fs::write(
        &path,
        "[general.engineering]\nmax_jobs = 2\nmax_cached_models = 8\n\
         model_pool_bytes = 65536\nmax_model_bytes = 16384\nmax_input_bytes = 8192\n",
    )?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let config = configuration::<EngineeringAdmissionQuotaPatch>(&settings)?;
    assert_eq!(config.fields.len(), 4);
    assert!(config
        .fields
        .iter()
        .all(|f| matches!(f.effect_mode, QuotaEffectMode::RestartProcess)));
    let invalid = EngineeringAdmissionQuotaPatch {
        model_pool_bytes: Some(QuotaAmount(16383)),
        ..Default::default()
    };
    assert!(matches!(
        preview(&settings, config.source_hash.as_deref(), invalid),
        Err(NGError::ConfigurationError(_))
    ));
    let proposal = EngineeringAdmissionQuotaPatch {
        max_jobs: Some(QuotaAmount(3)),
        max_cached_models: Some(QuotaAmount(4)),
        model_pool_bytes: Some(QuotaAmount(32768)),
        max_model_bytes: Some(QuotaAmount(8192)),
    };
    let work =
        QuotaFileWriter::open(&settings)?.prepare(config.source_hash.as_deref(), proposal)?;
    let hash = work.after_hash().to_owned();
    let writer = work.persist(|| Ok(()))?;
    let captured = writer.confirm_persisted::<EngineeringAdmissionQuotaPatch>(&hash)?;
    assert_eq!(
        (
            captured.max_jobs,
            captured.max_cached_models,
            captured.model_pool_bytes,
            captured.max_model_bytes
        ),
        (3, 4, 32768, 8192)
    );
    assert_eq!(settings.general.engineering.max_jobs, 2);
    let next = Settings::new(path.to_string_lossy().into_owned())?;
    assert_eq!(next.general.engineering.max_input_bytes, 8192);
    Ok(())
}

#[test]
fn native_image_quota_preserves_original_toml_and_rejects_cross_limits() -> TestResult {
    let fixture = tempfile::tempdir()?;
    let path = fixture.path().join("gateway.toml");
    fs::write(
        &path,
        "[general.native_libraries]\nmax_images = 4\nmax_concurrent_loads = 2\n\
         max_total_bytes = 8192\nmax_image_bytes = 4096\n\
         [general.southward]\nmaterial_max_compiling = 3\n",
    )?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let current = configuration::<NativeLibraryQuotaPatch>(&settings)?;
    assert_eq!(current.fields.len(), 4);
    assert!(current
        .fields
        .iter()
        .all(|field| matches!(field.effect_mode, QuotaEffectMode::RestartProcess)));
    for patch in [
        NativeLibraryQuotaPatch {
            max_images: Some(QuotaAmount(1)),
            ..Default::default()
        },
        NativeLibraryQuotaPatch {
            max_total_bytes: Some(QuotaAmount(4095)),
            ..Default::default()
        },
    ] {
        assert!(matches!(
            preview(&settings, current.source_hash.as_deref(), patch),
            Err(NGError::ConfigurationError(_))
        ));
    }
    let next = NativeLibraryQuotaPatch {
        max_images: Some(QuotaAmount(3)),
        max_concurrent_loads: Some(QuotaAmount(1)),
        max_image_bytes: Some(QuotaAmount(2048)),
        max_total_bytes: Some(QuotaAmount(4096)),
    };
    let prepared =
        QuotaFileWriter::open(&settings)?.prepare(current.source_hash.as_deref(), next)?;
    let fingerprint = prepared.after_hash().to_owned();
    let writer = prepared.persist(|| Ok(()))?;
    let desired = writer.confirm_persisted::<NativeLibraryQuotaPatch>(&fingerprint)?;
    assert_eq!(
        (
            desired.max_images,
            desired.max_concurrent_loads,
            desired.max_image_bytes,
            desired.max_total_bytes
        ),
        (3, 1, 2048, 4096)
    );
    assert_eq!(settings.general.native_libraries.max_images, 4);
    let restarted = Settings::new(path.to_string_lossy().into_owned())?;
    assert_eq!(restarted.general.southward.material_max_compiling(), 3);
    Ok(())
}

#[test]
fn control_stage_quota_uses_shared_request_bound_and_preserves_other_settings() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("gateway.toml");
    fs::write(
        &path,
        "[general.control]\nmax_preflight = 16\nmax_pending = 32\nmax_operations = 900\n",
    )?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let view = configuration::<ControlAdmissionQuotaPatch>(&settings)?;
    assert_eq!(view.fields.len(), 4);
    assert!(view
        .fields
        .iter()
        .all(|field| matches!(field.effect_mode, QuotaEffectMode::HotAdmission)));
    let source = view.source_hash.as_deref();
    let invalid = ControlAdmissionQuotaPatch {
        max_preflight_bytes: Some(QuotaAmount(65_535)),
        ..Default::default()
    };
    assert!(matches!(
        preview(&settings, source, invalid),
        Err(NGError::ConfigurationError(_))
    ));
    let patch = ControlAdmissionQuotaPatch {
        max_pending: Some(QuotaAmount(12)),
        max_preflight: Some(QuotaAmount(8)),
        max_pending_bytes: Some(QuotaAmount(1_048_576)),
        max_preflight_bytes: Some(QuotaAmount(524_288)),
    };
    let pending = QuotaFileWriter::open(&settings)?.prepare(source, patch)?;
    let fingerprint = pending.after_hash().to_owned();
    let writer = pending.persist(|| Ok(()))?;
    let desired = writer.confirm_persisted::<ControlAdmissionQuotaPatch>(&fingerprint)?;
    assert_eq!(
        (
            desired.max_preflight,
            desired.max_pending,
            desired.max_request_bytes
        ),
        (8, 12, 65_536)
    );
    let rebooted = Settings::new(path.to_string_lossy().into_owned())?;
    assert_eq!(rebooted.general.control.max_operations, 900);
    Ok(())
}

#[test]
fn ethernet_capture_limits_use_the_selected_startup_file() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("gateway.toml");
    fs::write(
        &path,
        "[general.southward]\nethernet_capture_max_interfaces = 4\n\
         ethernet_capture_max_bytes = 8192\nmaterial_max_compiling = 4\n",
    )?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let view = configuration::<EthernetCaptureQuotaPatch>(&settings)?;
    assert_eq!(view.fields.len(), 2);
    assert!(view
        .fields
        .iter()
        .all(|field| matches!(field.effect_mode, QuotaEffectMode::RestartProcess)));
    let source = view.source_hash.as_deref();
    for invalid in [
        EthernetCaptureQuotaPatch {
            ethernet_capture_max_interfaces: Some(QuotaAmount(1025)),
            ..Default::default()
        },
        EthernetCaptureQuotaPatch {
            ethernet_capture_max_bytes: Some(QuotaAmount(0)),
            ..Default::default()
        },
    ] {
        assert!(matches!(
            preview(&settings, source, invalid),
            Err(NGError::ConfigurationError(_))
        ));
    }
    let patch = EthernetCaptureQuotaPatch {
        ethernet_capture_max_interfaces: Some(QuotaAmount(2)),
        ethernet_capture_max_bytes: Some(QuotaAmount(4096)),
    };
    let prepared = QuotaFileWriter::open(&settings)?.prepare(source, patch)?;
    let expected_source = prepared.after_hash().to_owned();
    let committed = prepared.persist(|| Ok(()))?;
    let policy = committed.confirm_persisted::<EthernetCaptureQuotaPatch>(&expected_source)?;
    assert_eq!((policy.max_interfaces, policy.max_bytes), (2, 4096));
    assert_eq!(
        settings.general.southward.ethernet_capture_max_interfaces(),
        4
    );
    let reloaded = Settings::new(path.to_string_lossy().into_owned())?;
    assert_eq!(
        reloaded.general.southward.ethernet_capture_max_bytes(),
        4096
    );
    assert_eq!(reloaded.general.southward.material_max_compiling(), 4);
    Ok(())
}

#[test]
fn material_policy_preserves_unrelated_settings_and_the_live_constructor_snapshot() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("gateway.toml");
    let original = "[general.southward]\nmaterial_max_compiling = 4\n\
                    material_max_bytes = 4096\nmaterial_prepare_timeout_ms = 4000\n\
                    configuration_max_pending = 8\n";
    fs::write(&path, original)?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let observed = configuration::<SouthwardMaterialQuotaPatch>(&settings)?;
    assert_eq!(observed.fields.len(), 3);
    assert!(observed
        .fields
        .iter()
        .all(|f| matches!(f.effect_mode, QuotaEffectMode::RestartProcess)));
    let hash = observed.source_hash.as_deref();
    assert!(matches!(
        preview(
            &settings,
            hash,
            SouthwardMaterialQuotaPatch {
                material_prepare_timeout_ms: Some(QuotaAmount(99)),
                ..Default::default()
            }
        ),
        Err(NGError::ConfigurationError(_))
    ));
    let change = SouthwardMaterialQuotaPatch {
        material_max_compiling: Some(QuotaAmount(2)),
        material_max_bytes: Some(QuotaAmount(2048)),
        material_prepare_timeout_ms: Some(QuotaAmount(2000)),
    };
    let prepared = QuotaFileWriter::open(&settings)?.prepare(hash, change)?;
    let after = prepared.after_hash().to_owned();
    let writer = prepared.persist(|| Ok(()))?;
    let effective = writer.confirm_persisted::<SouthwardMaterialQuotaPatch>(&after)?;
    assert_eq!(
        (
            effective.max_compiling,
            effective.max_bytes,
            effective.prepare_timeout_ms
        ),
        (2, 2048, 2000)
    );
    assert_eq!(settings.general.southward.material_max_bytes(), 4096);
    let rebooted = Settings::new(path.to_string_lossy().into_owned())?;
    assert_eq!(rebooted.general.southward.configuration_max_pending(), 8);
    assert_eq!(
        rebooted.general.southward.material_prepare_timeout_ms(),
        2000
    );
    Ok(())
}

#[test]
fn southward_publication_settings_are_durable_before_the_next_startup() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("gateway.toml");
    let original = "[general.southward]\nconfiguration_max_pending = 4\n\
                    configuration_max_pending_bytes = 32768\nstart_timeout_ms = 2500\n";
    fs::write(&path, original)?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let source = configuration::<SouthwardConfigurationQuotaPatch>(&settings)?;
    assert_eq!(source.fields.len(), 2);
    assert!(source
        .fields
        .iter()
        .all(|field| matches!(field.effect_mode, QuotaEffectMode::RestartProcess)));
    let before = source.source_hash.as_deref();
    assert!(matches!(
        preview(
            &settings,
            before,
            SouthwardConfigurationQuotaPatch {
                configuration_max_pending: Some(QuotaAmount(0)),
                ..Default::default()
            }
        ),
        Err(NGError::ConfigurationError(_))
    ));
    let patch = SouthwardConfigurationQuotaPatch {
        configuration_max_pending: Some(QuotaAmount(2)),
        configuration_max_pending_bytes: Some(QuotaAmount(16384)),
    };
    let edit = QuotaFileWriter::open(&settings)?.prepare(before, patch)?;
    let after = edit.after_hash().to_owned();
    let writer = edit.persist(|| Ok(()))?;
    let loaded = writer.confirm_persisted::<SouthwardConfigurationQuotaPatch>(&after)?;
    assert_eq!(loaded.max_pending, 2);
    assert_eq!(loaded.max_pending_bytes, 16384);
    assert_eq!(settings.general.southward.configuration_max_pending(), 4);
    assert_eq!(
        fs::read_to_string(path)?,
        original
            .replace("pending = 4", "pending = 2")
            .replace("32768", "16384")
    );
    Ok(())
}

#[test]
fn southward_retained_policy_preserves_the_sample_and_staging_source() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("gateway.toml");
    let original = "[general.southward]\ningress_max_sample_bytes = 1024\n\
                    ingress_max_channel_bytes = 4096\ningress_max_state_bytes = 8192\n\
                    ingress_max_pending_bytes = 1048576\n";
    fs::write(&path, original)?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let configuration = configuration::<SouthwardRetainedStateQuotaPatch>(&settings)?;
    assert_eq!(configuration.fields.len(), 2);
    assert!(configuration
        .fields
        .iter()
        .all(|field| matches!(field.effect_mode, QuotaEffectMode::HotAdmission)));
    let hash = configuration.source_hash.as_deref();
    let invalid = SouthwardRetainedStateQuotaPatch {
        ingress_max_state_bytes: Some(QuotaAmount(2048)),
        ..Default::default()
    };
    assert!(matches!(
        preview(&settings, hash, invalid),
        Err(NGError::ConfigurationError(_))
    ));
    let patch = SouthwardRetainedStateQuotaPatch {
        ingress_max_channel_bytes: Some(QuotaAmount(2048)),
        ingress_max_state_bytes: Some(QuotaAmount(4096)),
    };
    let edit = QuotaFileWriter::open(&settings)?.prepare(hash, patch)?;
    let after = edit.after_hash().to_owned();
    let writer = edit.persist(|| Ok(()))?;
    let desired = writer.confirm_persisted::<SouthwardRetainedStateQuotaPatch>(&after)?;
    assert_eq!(
        (
            desired.max_sample_bytes,
            desired.max_channel_bytes,
            desired.max_state_bytes
        ),
        (1024, 2048, 4096)
    );
    let restarted = Settings::new(path.to_string_lossy().into_owned())?;
    assert_eq!(
        restarted.general.southward.ingress_max_pending_bytes(),
        1048576
    );
    assert_eq!(
        fs::read_to_string(&path)?,
        original
            .replace("channel_bytes = 4096", "channel_bytes = 2048")
            .replace("state_bytes = 8192", "state_bytes = 4096")
    );
    Ok(())
}

#[test]
fn app_configuration_policy_persists_for_the_next_startup() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("gateway.toml");
    let original =
        "[general.northward.app_configuration]\nmax_pending = 8 # Original publication\n\
                    max_request_bytes = 8388608\n";
    fs::write(&path, original)?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let source = configuration::<AppConfigurationQuotaPatch>(&settings)?;
    assert_eq!(source.fields.len(), 2);
    assert!(source
        .fields
        .iter()
        .all(|field| matches!(field.effect_mode, QuotaEffectMode::RestartProcess)));
    let hash = source.source_hash.as_deref();
    let writer = QuotaFileWriter::open(&settings)?;
    let valid_change = AppConfigurationQuotaPatch {
        max_pending: Some(QuotaAmount(4)),
        max_request_bytes: None,
    };
    let invalid_change = AppConfigurationQuotaPatch {
        max_pending: Some(QuotaAmount(64)),
        max_request_bytes: None,
    };
    assert!(matches!(
        preview(&settings, hash, invalid_change),
        Err(NGError::ConfigurationError(_))
    ));
    let prepared = writer.prepare(hash, valid_change)?;
    let after_hash = prepared.after_hash().to_owned();
    let writer = prepared.persist(|| Ok(()))?;
    assert_eq!(
        writer
            .confirm_persisted::<AppConfigurationQuotaPatch>(&after_hash)?
            .max_pending,
        4
    );
    assert_eq!(settings.general.northward.app_configuration.max_pending, 8);
    assert_eq!(
        Settings::new(path.to_string_lossy().into_owned())?
            .general
            .northward
            .app_configuration
            .max_pending,
        4
    );
    assert_eq!(
        fs::read_to_string(path)?,
        original.replace("pending = 8", "pending = 4")
    );
    Ok(())
}

#[test]
fn physical_queue_edits_only_the_selected_capacity_and_rejects_the_old_write_shape() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("gateway.toml");
    let original = "[general.northward]\nqueue_capacity = 100 # Original mailbox\n\
                    start_timeout_ms = 2000\n[general.northward.extension_store]\nmax_pending = 7\n";
    fs::write(&path, original)?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let source = configuration::<NorthwardEventQueueQuotaPatch>(&settings)?;
    assert_eq!(source.fields.len(), 1);
    assert_eq!(source.fields[0].desired, QuotaAmount(100));
    assert!(matches!(
        source.fields[0].effect_mode,
        QuotaEffectMode::HotAfterDrain
    ));
    assert!(serde_json::from_value::<PatchNorthwardSettingsRequest>(
        serde_json::json!({"queueCapacity": 4})
    )
    .is_err());
    let change = NorthwardEventQueueQuotaPatch {
        queue_capacity: Some(QuotaAmount(4)),
    };
    let proposed =
        QuotaFileWriter::open(&settings)?.prepare(source.source_hash.as_deref(), change)?;
    assert_eq!(proposed.current(), NorthwardEventQueueLimit(100));
    assert_eq!(proposed.desired(), NorthwardEventQueueLimit(4));
    let hash = proposed.after_hash().to_owned();
    let writer = proposed.persist(|| Ok(()))?;
    assert_eq!(
        writer.confirm_persisted::<NorthwardEventQueueQuotaPatch>(&hash)?,
        NorthwardEventQueueLimit(4)
    );
    assert_eq!(settings.general.northward.queue_capacity(), 100);
    assert_eq!(
        Settings::new(path.to_string_lossy().into_owned())?
            .general
            .northward
            .queue_capacity(),
        4
    );
    assert_eq!(
        fs::read_to_string(&path)?,
        original.replace("capacity = 100", "capacity = 4")
    );
    assert!(matches!(
        Settings::from_toml(path, "[general.northward]\nqueue_capacity = 0\n"),
        Err(NGError::ConfigurationError(_))
    ));
    Ok(())
}

#[test]
fn event_policy_edits_the_same_source_without_touching_extension_storage() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("gateway.toml");
    let original = "[general.northward]\nevents_max_pending = 64 # Keep this limit annotated\n\
                    events_max_in_flight = 4\nevent_max_bytes = 2048\n\
                    [general.northward.extension_store]\nmax_pending = 7\n";
    fs::write(&path, original)?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let current = configuration::<NorthwardEventsQuotaPatch>(&settings)?;
    let extension = configuration::<ExtensionStoreQuotaPatch>(&settings)?;
    assert_eq!(current.source_hash, extension.source_hash);
    assert_eq!(current.fields.len(), 5);
    let pending = &current.fields[0];
    assert_eq!(pending.key, NorthwardEventsQuotaKey::EventsMaxPending);
    assert!(matches!(pending.effect_mode, QuotaEffectMode::HotAdmission));
    assert_eq!(pending.persisted, Some(QuotaAmount(64)));
    let patch = NorthwardEventsQuotaPatch {
        events_max_pending: Some(QuotaAmount(12)),
        events_max_in_flight: Some(QuotaAmount(8)),
        ..Default::default()
    };
    assert!(matches!(
        preview(
            &settings,
            current.source_hash.as_deref(),
            NorthwardEventsQuotaPatch {
                events_max_pending: Some(QuotaAmount(3)),
                ..Default::default()
            },
        ),
        Err(NGError::ConfigurationError(_))
    ));
    let expected = current.source_hash.as_deref();
    let planned = preview(&settings, expected, patch)?;
    let prepared = QuotaFileWriter::open(&settings)?.prepare(expected, patch)?;
    assert_eq!(prepared.desired(), planned.desired);
    assert_eq!(fs::read_to_string(&path)?, original);
    let hash = prepared.after_hash().to_owned();
    let writer = prepared.persist(|| Ok(()))?;
    assert_eq!(
        writer.confirm_persisted::<NorthwardEventsQuotaPatch>(&hash)?,
        planned.desired
    );
    assert_eq!(
        writer
            .confirm_persisted::<ExtensionStoreQuotaPatch>(&hash)?
            .max_pending,
        7
    );
    assert_eq!(
        fs::read_to_string(path)?,
        original
            .replace("pending = 64", "pending = 12")
            .replace("in_flight = 4", "in_flight = 8")
    );
    Ok(())
}

/// Preview and writer admission leave the selected file untouched until persistence.
#[test]
fn selected_toml_is_updated_without_clobbering_unrelated_values() -> TestResult {
    let dir = tempfile::tempdir()?;
    let base = dir.path().join("gateway");
    let path = base.with_extension("toml");
    let original = "\u{feff}# Retained comment\n[general.northward]\nstart_timeout_ms = 1200\n\
                    [general.northward.extension_store]\nmax_pending = 7 # Keep this annotation\n";
    fs::write(&path, original)?;
    let settings = Settings::new(base.to_string_lossy().into_owned())?;
    assert_eq!(settings.config_path(), &path);
    let before = configuration::<ExtensionStoreQuotaPatch>(&settings)?;
    assert_eq!(before.source_hash, Some(sha256_hex(original.as_bytes())));
    let persisted = &before.fields[0];
    assert_eq!(persisted.source, SettingValueSource::File);
    assert_eq!(persisted.persisted, Some(QuotaAmount(7)));
    assert_eq!(persisted.desired, QuotaAmount(7));
    assert_eq!(before.fields[1].source, SettingValueSource::Default);

    let patch = ExtensionStoreQuotaPatch {
        max_pending: Some(QuotaAmount(12)),
        ..Default::default()
    };
    let hash = before.source_hash.as_deref();
    let preview = preview(&settings, hash, patch)?;
    assert_eq!(preview.current.max_pending, 7);
    assert_eq!(preview.desired.max_pending, 12);
    let prepared = QuotaFileWriter::open(&settings)?.prepare(hash, patch)?;
    assert_eq!(prepared.before_hash(), hash);
    assert_eq!(prepared.desired().max_pending, 12);
    assert_eq!(fs::read_to_string(&path)?, original);
    assert!(matches!(
        QuotaFileWriter::open(&settings),
        Err(NGError::ConfigurationConflict(_))
    ));
    let after_hash = prepared.after_hash().to_owned();
    drop(prepared.persist(|| Ok(()))?);
    QuotaFileWriter::open(&settings)?.confirm_persisted::<ExtensionStoreQuotaPatch>(&after_hash)?;
    assert_eq!(
        fs::read_to_string(&path)?,
        original.replace("max_pending = 7", "max_pending = 12")
    );
    let reboot = Settings::new(base.to_string_lossy().into_owned())?;
    assert_eq!(reboot.general.northward.extension_store.max_pending, 12);
    assert_eq!(reboot.general.northward.start_timeout_ms(), 1200);
    assert_eq!(
        configuration::<ExtensionStoreQuotaPatch>(&reboot)?.source_hash,
        Some(after_hash)
    );
    Ok(())
}

/// Commit observes the exact source again even when a filesystem editor ignores its lock.
#[test]
fn changed_source_conflicts_before_rename_and_keeps_external_content() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("gateway.toml");
    fs::write(&path, "[general.northward]\nstart_timeout_ms = 1200\n")?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let before = configuration::<ExtensionStoreQuotaPatch>(&settings)?;
    let patch = ExtensionStoreQuotaPatch {
        max_pending: Some(QuotaAmount(4)),
        ..Default::default()
    };
    let prepared =
        QuotaFileWriter::open(&settings)?.prepare(before.source_hash.as_deref(), patch)?;
    let external = "[general.northward]\nstart_timeout_ms = 1600\n";
    fs::write(&path, external)?;
    assert!(matches!(
        prepared.persist(|| Ok(())),
        Err(NGError::ConfigurationConflict(_))
    ));
    assert_eq!(fs::read_to_string(&path)?, external);
    assert!(matches!(
        preview(&settings, before.source_hash.as_deref(), patch),
        Err(NGError::ConfigurationConflict(_))
    ));
    Ok(())
}

/// A proposed policy that cannot prepay a request and a result never reaches the file.
#[test]
fn cross_field_validation_rejects_too_small_aggregate_before_writing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("gateway.toml");
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let before = configuration::<ExtensionStoreQuotaPatch>(&settings)?;
    assert_eq!(before.source_hash, None);
    assert!(before.fields.iter().all(|field| field.persisted.is_none()));
    let patch = ExtensionStoreQuotaPatch {
        max_bytes: Some(QuotaAmount(1024)),
        ..Default::default()
    };
    assert!(matches!(
        QuotaFileWriter::open(&settings)?.prepare(None, patch),
        Err(NGError::ConfigurationError(_))
    ));
    assert!(!path.exists());
    Ok(())
}

/// An expired write grant drops the private staging file before any replacement.
#[test]
fn revoked_write_grant_preserves_selected_configuration() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("gateway.toml");
    let original = "[general.northward.extension_store]\nmax_pending = 7\n";
    fs::write(&path, original)?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let before = configuration::<ExtensionStoreQuotaPatch>(&settings)?;
    let patch = ExtensionStoreQuotaPatch {
        max_pending: Some(QuotaAmount(12)),
        ..Default::default()
    };
    let prepared =
        QuotaFileWriter::open(&settings)?.prepare(before.source_hash.as_deref(), patch)?;
    assert!(matches!(
        prepared.persist(|| Err(AuthError::Forbidden.into())),
        Err(NGError::Authentication(AuthError::Forbidden))
    ));
    assert_eq!(fs::read_to_string(&path)?, original);
    assert!(fs::read_dir(dir.path())?
        .filter_map(Result::ok)
        .all(|entry| !entry
            .file_name()
            .to_string_lossy()
            .starts_with(".ng-config-")));
    Ok(())
}

/// A symlink-selected deployment configuration is observable and never replaced.
#[cfg(unix)]
#[test]
fn linked_source_read_only() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("gateway.toml");
    let target = dir.path().join("mounted.toml");
    fs::write(
        &target,
        "[general.northward.extension_store]\nmax_pending = 7\n",
    )?;
    unix_fs::symlink(&target, &path)?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let view = configuration::<ExtensionStoreQuotaPatch>(&settings)?;
    assert_eq!(view.fields[0].desired, QuotaAmount(7));
    assert!(view.fields.iter().all(|field| !field.writable));
    assert!(matches!(
        preview(
            &settings,
            view.source_hash.as_deref(),
            ExtensionStoreQuotaPatch {
                max_pending: Some(QuotaAmount(12)),
                ..Default::default()
            }
        ),
        Err(NGError::ConfigurationError(_))
    ));
    assert!(fs::symlink_metadata(&path)?.is_symlink());
    Ok(())
}
