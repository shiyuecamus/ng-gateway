use config::{Config, Environment, File, FileFormat};
use ng_gateway_models::{
    constants::{ENV_PREFIX, ENV_SEPARATOR},
    settings::{WebUi, WebUiMode},
};
use std::{collections::HashMap, error::Error};

#[test]
fn explicit_ui_sources_and_headless_defaults_have_one_toml_contract() -> Result<(), Box<dyn Error>>
{
    let default: WebUi = Config::builder()
        .add_source(File::from_str("", FileFormat::Toml))
        .build()?
        .try_deserialize()?;
    assert!(!default.enabled);
    assert!(matches!(default.mode, WebUiMode::Filesystem));
    for (mode, embedded) in [("embedded", true), ("filesystem", false)] {
        let configured: WebUi = Config::builder()
            .add_source(File::from_str(
                &format!("enabled=true\nmode='{mode}'\nfilesystem_root='/public/ui'\n"),
                FileFormat::Toml,
            ))
            .build()?
            .try_deserialize()?;
        assert!(configured.enabled);
        assert_eq!(matches!(configured.mode, WebUiMode::Embedded), embedded);
        assert_eq!(configured.filesystem_root, "/public/ui");
    }
    for mode in ["embedded_zip", "disabled", "unknown"] {
        let configured = Config::builder()
            .add_source(File::from_str(
                &format!("mode='{mode}'\n"),
                FileFormat::Toml,
            ))
            .build()?
            .try_deserialize::<WebUi>();
        assert!(configured.is_err());
    }
    Ok(())
}

#[test]
fn actual_environment_parser_uses_the_double_prefix_separator() -> Result<(), Box<dyn Error>> {
    let values = HashMap::from([
        ("NG__WEB__UI__ENABLED".to_owned(), "true".to_owned()),
        ("NG__WEB__UI__MODE".to_owned(), "embedded".to_owned()),
        (
            "NG__WEB__UI__FILESYSTEM_ROOT".to_owned(),
            "/public/ui".to_owned(),
        ),
    ]);
    let settings = Config::builder()
        .add_source(
            Environment::with_prefix(ENV_PREFIX)
                .separator(ENV_SEPARATOR)
                .try_parsing(true)
                .source(Some(values)),
        )
        .build()?
        .get::<WebUi>("web.ui")?;
    assert!(settings.enabled);
    assert!(matches!(settings.mode, WebUiMode::Embedded));
    assert_eq!(settings.filesystem_root, "/public/ui");
    let legacy_spelling = HashMap::from([("NG_WEB__UI__MODE".to_owned(), "embedded".to_owned())]);
    let settings = Config::builder()
        .add_source(
            Environment::with_prefix(ENV_PREFIX)
                .separator(ENV_SEPARATOR)
                .try_parsing(true)
                .source(Some(legacy_spelling)),
        )
        .build()?;
    assert!(settings.get::<WebUi>("web.ui").is_err());
    Ok(())
}

#[test]
fn ui_limits_reject_zero_overflow_and_inconsistent_bounds_before_activation(
) -> Result<(), Box<dyn Error>> {
    for patch in [
        serde_json::json!({"max_files":0}),
        serde_json::json!({"max_ranges":0}),
        serde_json::json!({"max_ranges":129}),
        serde_json::json!({"max_path_bytes":4097}),
        serde_json::json!({"prepare_timeout_ms":0}),
        serde_json::json!({"request_timeout_ms":300001}),
        serde_json::json!({"max_asset_bytes":100,"max_content_bytes":99}),
        serde_json::json!({"max_conditional_header_bytes":usize::MAX}),
        serde_json::json!({"native_worker_bytes":1}),
        serde_json::json!({"max_manifest_bytes":0}),
        serde_json::json!({"max_files":usize::MAX}),
    ] {
        let limits: ng_gateway_models::settings::WebUiLimits = serde_json::from_value(patch)?;
        assert!(limits.validate().is_err());
    }
    assert!(
        serde_json::from_value::<ng_gateway_models::settings::WebUiLimits>(
            serde_json::json!({"max_ranges":-1})
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<ng_gateway_models::settings::WebUiLimits>(
            serde_json::json!({"unknown_limit":1})
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn ui_resource_policy_env_and_canonical_manifest_policy_have_the_same_limits(
) -> Result<(), Box<dyn Error>> {
    let values = HashMap::from([
        ("NG__WEB__UI__ENABLED".to_owned(), "true".to_owned()),
        ("NG__WEB__UI__MODE".to_owned(), "filesystem".to_owned()),
        (
            "NG__WEB__UI__FILESYSTEM_ROOT".to_owned(),
            "/owned/ui-store".to_owned(),
        ),
        ("NG__WEB__UI__LIMITS__MAX_FILES".to_owned(), "37".to_owned()),
        (
            "NG__WEB__UI__LIMITS__MAX_ASSET_BYTES".to_owned(),
            "1000".to_owned(),
        ),
        (
            "NG__WEB__UI__LIMITS__MAX_CONTENT_BYTES".to_owned(),
            "2000".to_owned(),
        ),
        (
            "NG__WEB__UI__LIMITS__MAX_PATH_BYTES".to_owned(),
            "255".to_owned(),
        ),
    ]);
    let ui = Config::builder()
        .add_source(
            Environment::with_prefix(ENV_PREFIX)
                .separator(ENV_SEPARATOR)
                .try_parsing(true)
                .source(Some(values)),
        )
        .build()?
        .get::<WebUi>("web.ui")?;
    ui.validate()?;
    let manifest: ng_gateway_ui_manifest::UiManifestLimits = ui.limits.into();
    manifest.validate()?;
    assert_eq!(manifest.max_files, 37);
    assert_eq!(manifest.max_asset_bytes, 1000);
    assert_eq!(manifest.max_content_bytes, 2000);
    assert_eq!(manifest.max_path_bytes, 255);
    Ok(())
}

#[test]
fn filesystem_source_requires_an_owned_store_path_and_unknown_ui_fields_fail(
) -> Result<(), Box<dyn Error>> {
    let ui: WebUi = serde_json::from_value(
        serde_json::json!({"enabled":true,"mode":"filesystem","filesystem_root":""}),
    )?;
    assert!(ui.validate().is_err());
    assert!(serde_json::from_value::<WebUi>(
        serde_json::json!({"enabled":true,"fallback_raw_dist":true})
    )
    .is_err());
    let default: WebUi = Config::builder().build()?.try_deserialize()?;
    assert!(!default.enabled);
    assert_eq!(default.filesystem_root, "./ng-gateway-web/ui-dist");
    Ok(())
}
