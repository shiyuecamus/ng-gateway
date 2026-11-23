//! Database data policy is validated before connection activation.

use ng_gateway_error::NGError;
use ng_gateway_models::settings::Sqlite;

/// Invalid composed limits fail closed, rather than disabling a downstream cap.
#[test]
fn rejects_impossible_database_data_policies() {
    let cases = [
        Sqlite {
            max_connections: 0,
            ..Sqlite::default()
        },
        Sqlite {
            max_value_bytes: 0,
            ..Sqlite::default()
        },
        Sqlite {
            max_value_bytes: u32::MAX,
            ..Sqlite::default()
        },
        Sqlite {
            max_result_rows: 0,
            ..Sqlite::default()
        },
        Sqlite {
            max_result_rows: usize::MAX,
            ..Sqlite::default()
        },
        Sqlite {
            max_result_bytes: 1024,
            ..Sqlite::default()
        },
        Sqlite {
            max_result_bytes: usize::MAX,
            ..Sqlite::default()
        },
        Sqlite {
            result_storage_bytes: 1024,
            ..Sqlite::default()
        },
        Sqlite {
            result_storage_bytes: usize::MAX,
            ..Sqlite::default()
        },
    ];
    for policy in cases {
        assert!(matches!(
            policy.validate(),
            Err(NGError::ConfigurationError(_))
        ));
    }
}

/// Serialized policy reaches validation with independent query and retained-data bounds.
#[test]
fn deserialized_policy_preserves_data_scope() -> Result<(), Box<dyn std::error::Error>> {
    let valid: Sqlite = serde_json::from_str(
        r#"{"max_value_bytes":4096,"max_result_rows":8,"max_result_bytes":8192,"result_storage_bytes":16384}"#,
    )?;
    valid.validate()?;
    let invalid: Sqlite = serde_json::from_str(
        r#"{"max_value_bytes":4096,"max_result_bytes":8192,"result_storage_bytes":4096}"#,
    )?;
    assert!(matches!(
        invalid.validate(),
        Err(NGError::ConfigurationError(_))
    ));
    Ok(())
}
