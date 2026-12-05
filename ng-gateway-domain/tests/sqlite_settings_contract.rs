//! Database data policy is validated before connection activation.

use ng_gateway_domain::{error::NGError, settings::Sqlite};
use std::error::Error as StdError;

/// Invalid composed limits fail closed, rather than disabling a downstream cap.
#[test]
fn reject_impossible_database_policies() {
    let cases = [
        Sqlite {
            max_read_connections: 0,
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
fn preserve_sqlite_data_scope() -> Result<(), Box<dyn StdError>> {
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
