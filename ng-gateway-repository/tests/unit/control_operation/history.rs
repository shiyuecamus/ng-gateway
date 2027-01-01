//! Real SQLite differential coverage of the two private history receiving boundaries.
//! Inert metadata and TEMP VIEW projections do not qualify registration or event writes.

use super::{
    baseline,
    fixture::{Fixture, TestResult},
    *,
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_test_support::sqlite::registered_target;
use sea_orm::TransactionTrait;
use serde_json::Value;
use std::io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult};
use uuid::Uuid;

const CREATED: &str = "2026-10-30T01:02:03.123456789+00:00";

fn limits() -> ControlCapacity {
    ControlCapacity {
        max_operations: 16,
        max_bytes: 8 * 1024 * 1024,
        max_event_bytes: 4096,
        max_request_bytes: 4 * 1024 * 1024,
        max_json_depth: 64,
        max_json_nodes: 4096,
        max_footprints: 16,
        max_binding_bytes: 4096,
    }
}
fn receiving(original: &ByteBudget) -> StdResult<Shared<DataLease>> {
    Shared::try_new(original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })
}
fn sql_text(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    let free = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(StdErrorKind::InvalidInput)?;
    Buffer::try_new(original, free, |_| 0)
}
fn category(error: &ControlError) -> &'static str {
    match error {
        ControlError::ReceivingCapacity => "capacity",
        ControlError::Encoding(_) => "encoding",
        ControlError::Binding(_) => "binding",
        ControlError::InvalidInput(_) => "input",
        ControlError::Database(DbErr::Type(_)) => "type",
        ControlError::Database(DbErr::Query(_)) => "query",
        ControlError::Database(DbErr::Conn(_)) => "connection",
        ControlError::Database(DbErr::ConnectionAcquire(_)) => "acquire",
        _ => "other",
    }
}
async fn compare_history(
    fixture: &Fixture,
    id: OperationId,
    receipt: &Shared<DataLease>,
) -> TestResult {
    let transaction = fixture.db.begin().await?;
    let original = baseline::history(&transaction, id).await;
    let actual = SqliteControlOperations::history(&transaction, id, receipt).await;
    match (&original, &actual) {
        (Ok(expected), Ok(actual)) => assert_eq!(
            serde_json::to_value(actual)?,
            serde_json::to_value(expected)?
        ),
        (Err(expected), Err(actual)) => {
            assert_eq!(category(actual), category(expected));
            assert_eq!(actual.to_string(), expected.to_string());
        }
        _ => return Err(IoError::other("history result diverged from original reader").into()),
    }
    drop(actual);
    drop(original);
    transaction.rollback().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_operation_and_ordered_events_match_original_native_records() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture
        .seed(1, "user:7", "control", "history-one", CREATED)
        .await?;
    let cancellation = sql_text(
        r#"{"requestId":"00000000-0000-0000-0000-000000000009","principal":"user:7","idempotencyKey":"cancel-once","reason":"原\n因","requestedAt":"2026-10-30T01:03:04.123+00:00"}"#,
    );
    let binding = sql_text(
        r#"{"authorityId":"00000000-0000-0000-0000-000000000001","footprints":[{"kind":"object","space":"register","key":"b"},{"kind":"object","space":"register","key":"a"},{"kind":"object","space":"register","key":"a"}],"requiresTermination":true,"requiresRelease":false}"#,
    );
    fixture
        .project_operation(&[
            (
                "completion_fingerprint",
                "'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'",
            ),
            ("cancellation_json", &cancellation),
            (
                "client_request",
                "'{\"same\":1,\"same\":2,\"array\":[null,true,2.5]}'",
            ),
            (
                "target_snapshot",
                &sql_text(&serde_json::to_string(&registered_target(
                    "user:7", "snapshot",
                ))?),
            ),
            ("binding_json", &binding),
            ("phase", "'selectWithValue'"),
            ("phase_mask", "63"),
            ("event_count", "2"),
        ])
        .await?;
    fixture
        .project_inert_events(&[
            (
                "completion_fingerprint",
                "CASE WHEN sequence=2 THEN 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' ELSE NULL END",
            ),
            (
                "cancellation_json",
                &format!("CASE WHEN sequence=2 THEN {cancellation} ELSE NULL END"),
            ),
            ("phase", "CASE WHEN sequence=2 THEN 'cancel' ELSE NULL END"),
            ("actor", "CASE WHEN sequence=2 THEN NULL ELSE actor END"),
            ("reason", "'quoted historical reason'"),
            (
                "evidence",
                "CASE WHEN sequence=1 THEN 'null' ELSE '{\"same\":1,\"same\":2}' END",
            ),
        ])
        .await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline_bytes = original.used_bytes();
    let receipt = receiving(&original)?;
    compare_history(
        &fixture,
        OperationId::try_from(Uuid::from_u128(1))?,
        &receipt,
    )
    .await?;
    let transaction = fixture.db.begin().await?;
    let (operation, events) = SqliteControlOperations::history(
        &transaction,
        OperationId::try_from(Uuid::from_u128(1))?,
        &receipt,
    )
    .await?
    .ok_or("seeded history missing")?;
    assert_eq!(
        events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(operation.binding.footprints.len(), 2);
    assert_eq!(
        serde_json::from_str::<Value>(operation.client_request.text())?["same"],
        2
    );
    assert_eq!(events[0].evidence, Some(Value::Null));
    assert_eq!(
        events[1]
            .evidence
            .as_ref()
            .and_then(|value| value.get("same")),
        Some(&Value::from(2))
    );
    assert_eq!(operation.event_count, 2);
    assert_eq!(operation.phase_mask, 63);
    assert!(operation.cancellation.is_some() && events[1].cancellation.is_some());
    drop(operation);
    drop(events);
    transaction.commit().await?;
    drop(receipt);
    fixture.close().await?;
    assert_eq!(original.used_bytes(), baseline_bytes);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operation_decode_and_trailing_limits_precede_the_second_native_query() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture
        .seed(1, "user:7", "control", "history-one", CREATED)
        .await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    // Matching synthetic events deliberately contain a native SQL error. Missing
    // operation must still return None without submitting this second statement.
    let missing = OperationId::try_from(Uuid::from_u128(999))?;
    fixture
        .project_inert_events(&[
            ("operation_id", &sql_text(&missing.to_string())),
            ("reason", "abs(-9223372036854775808)"),
        ])
        .await?;
    let receipt = receiving(&original)?;
    compare_history(&fixture, missing, &receipt).await?;
    assert_eq!(receipt.bytes(), 0);
    drop(receipt);
    let cases: &[&[(&str, &str)]] = &[
        &[
            ("principal", "NULL"),
            ("client_request", "'{'"),
            ("max_events", "0"),
        ],
        &[
            ("client_request", "'{'"),
            ("state", "'wrong-state'"),
            ("max_events", "0"),
        ],
        &[("binding_json", "'{'"), ("max_footprints", "0")],
        &[
            ("max_footprints", "0"),
            ("max_binding_bytes", "0"),
            ("state", "'wrong-state'"),
        ],
        &[
            ("state", "'wrong-state'"),
            ("phase", "'wrong-phase'"),
            ("max_events", "0"),
        ],
        &[
            ("phase_mask", "256"),
            ("event_count", "-1"),
            ("max_events", "0"),
        ],
        &[("updated_at", "'not-a-date'"), ("max_events", "0")],
        &[("max_events", "0"), ("max_event_bytes", "0")],
        &[("max_event_bytes", "0"), ("remaining_bytes", "-1")],
        &[("remaining_bytes", "-1"), ("max_request_bytes", "0")],
        &[("max_request_bytes", "0"), ("max_json_depth", "0")],
        &[("max_json_depth", "0"), ("max_json_nodes", "0")],
        &[("max_json_nodes", "0")],
    ];
    fixture
        .project_inert_events(&[("reason", "abs(-9223372036854775808)")])
        .await?;
    for overrides in cases {
        fixture.project_operation(overrides).await?;
        let receipt = receiving(&original)?;
        compare_history(
            &fixture,
            OperationId::try_from(Uuid::from_u128(1))?,
            &receipt,
        )
        .await?;
    }
    fixture.project_operation(&[]).await?;
    let receipt = receiving(&original)?;
    compare_history(
        &fixture,
        OperationId::try_from(Uuid::from_u128(1))?,
        &receipt,
    )
    .await?;
    drop(receipt);
    fixture.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_stream_drains_before_native_field_decode_and_keeps_first_field_errors() -> TestResult
{
    let fixture = Fixture::new().await?;
    fixture
        .seed(1, "user:7", "control", "history-one", CREATED)
        .await?;
    fixture.project_operation(&[("event_count", "2")]).await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    // A real second-row admission failure must beat the first row's NULL
    // decoding error. SQLite itself can produce both bounded TEXT expressions;
    // refusal occurs at the native row receiver, after the first row was sent.
    fixture
        .project_inert_events(&[(
            "reason",
            "CASE WHEN sequence=1 THEN NULL ELSE printf('%98304s','history text') END",
        )])
        .await?;
    let free_rows = fixture
        .rows
        .limit()
        .checked_sub(fixture.rows.used_bytes())
        .and_then(|free| free.checked_sub(32 * 1024))
        .ok_or_else(|| IoError::other("row fixture cannot leave32KiB"))?;
    let row_pressure = Buffer::try_new(&fixture.rows, free_rows, |_| 0_u8)?;
    let receipt = receiving(&original)?;
    let transaction = fixture.db.begin().await?;
    let expected = baseline::history(&transaction, OperationId::try_from(Uuid::from_u128(1))?)
        .await
        .err()
        .ok_or("second native row unexpectedly admitted")?;
    let actual = SqliteControlOperations::history(
        &transaction,
        OperationId::try_from(Uuid::from_u128(1))?,
        &receipt,
    )
    .await
    .err()
    .ok_or("history unexpectedly bypassed second native row refusal")?;
    assert_eq!(category(&expected), "query");
    assert_eq!(category(&actual), category(&expected));
    assert_eq!(actual.to_string(), expected.to_string());
    drop(actual);
    drop(expected);
    transaction.rollback().await?;
    drop(receipt);
    drop(row_pressure);
    let cases: &[&[(&str, &str)]] = &[
        &[(
            "reason",
            "CASE WHEN sequence=1 THEN NULL ELSE abs(-9223372036854775808) END",
        )],
        &[
            ("sequence", "0"),
            ("cancellation_json", "'{'"),
            ("reason", "NULL"),
        ],
        &[
            ("cancellation_json", "'{'"),
            ("previous_state", "'wrong'"),
            ("reason", "NULL"),
        ],
        &[
            ("previous_state", "'wrong'"),
            ("state", "'wrong'"),
            ("reason", "NULL"),
        ],
        &[
            ("state", "'wrong'"),
            ("phase", "'wrong'"),
            ("reason", "NULL"),
        ],
        &[("phase", "'wrong'"), ("reason", "NULL")],
        &[
            ("reason", "NULL"),
            ("evidence", "'{'"),
            ("recorded_at", "'not-a-date'"),
        ],
        &[("evidence", "'{'"), ("recorded_at", "'not-a-date'")],
        &[("recorded_at", "'not-a-date'")],
    ];
    for overrides in cases {
        fixture.project_inert_events(overrides).await?;
        let receipt = receiving(&original)?;
        compare_history(
            &fixture,
            OperationId::try_from(Uuid::from_u128(1))?,
            &receipt,
        )
        .await?;
    }
    // Empty real event-table projection remains a valid complete history.
    fixture.project_events(&[]).await?;
    let receipt = receiving(&original)?;
    compare_history(
        &fixture,
        OperationId::try_from(Uuid::from_u128(1))?,
        &receipt,
    )
    .await?;
    drop(receipt);
    fixture.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_json_keeps_sql_string_compatibility_native_value_grammar_and_positions(
) -> TestResult {
    let fixture = Fixture::new().await?;
    fixture
        .seed(1, "user:7", "control", "history-one", CREATED)
        .await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    for (field, expression) in [
        ("client_request", "x'7B7D'"),
        ("target_snapshot", "x'6E756C6C'"),
        ("cancellation_json", "x'6E756C6C'"),
        ("binding_json", "x'7B7D'"),
        ("client_request", "'true'"),
        ("target_snapshot", "'null'"),
        ("cancellation_json", "'1e300'"),
        ("cancellation_json", "'1e-300'"),
        ("binding_json", "'1e300'"),
    ] {
        fixture.project_operation(&[(field, expression)]).await?;
        let receipt = receiving(&original)?;
        compare_history(
            &fixture,
            OperationId::try_from(Uuid::from_u128(1))?,
            &receipt,
        )
        .await?;
    }
    for payload in [
        " \n {\"bad\":\"\\uD800\"}",
        " \n [1,]",
        "{\"duplicate\":1,\"duplicate\":2}",
        "1e9999",
    ] {
        fixture
            .project_operation(&[("client_request", &sql_text(payload))])
            .await?;
        let receipt = receiving(&original)?;
        compare_history(
            &fixture,
            OperationId::try_from(Uuid::from_u128(1))?,
            &receipt,
        )
        .await?;
    }
    fixture.project_operation(&[]).await?;
    for expression in [
        "NULL",
        "'null'",
        "x'7B7D'",
        "'{\"duplicate\":1,\"duplicate\":2}'",
    ] {
        fixture
            .project_inert_events(&[("evidence", expression)])
            .await?;
        let receipt = receiving(&original)?;
        compare_history(
            &fixture,
            OperationId::try_from(Uuid::from_u128(1))?,
            &receipt,
        )
        .await?;
    }
    fixture.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identity_keeps_validation_order_and_full_decode_before_releasing_temporary_data(
) -> TestResult {
    let fixture = Fixture::new().await?;
    fixture
        .seed(1, "user:7", "control", "history-one", CREATED)
        .await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let mut bad_limits = limits();
    bad_limits.max_operations = 0;
    for (principal, scope, key, selected_limits) in [
        ("", "", "", bad_limits),
        ("", "", "", limits()),
        ("user:7", "", "", limits()),
        ("user:7", "control", "", limits()),
        ("user:7", "control", "missing", limits()),
        ("user:7", "control", "history-one", limits()),
    ] {
        let expected =
            baseline::identity(&fixture.db, principal, scope, key, &selected_limits).await;
        let receipt = receiving(&original)?;
        let observed = match key.parse() {
            Ok(checked) => {
                SqliteControlHistoryReader::new(fixture.db.clone())
                    .retained_identity(principal, scope, &checked, &selected_limits, &receipt)
                    .await
            }
            Err(_) => super::received_identity_validation(
                principal,
                scope,
                key,
                &selected_limits,
                &receipt,
            )
            .map(|()| None),
        };
        match (expected, observed) {
            (Ok(expected), Ok(actual)) => {
                assert_eq!(actual, expected);
                assert_eq!(
                    receipt.bytes(),
                    0,
                    "identity-only result must not retain its decoded graph"
                );
            }
            (Err(expected), Err(actual)) => {
                assert_eq!(category(&actual), category(&expected));
                assert_eq!(actual.to_string(), expected.to_string());
            }
            _ => return Err(IoError::other("identity result diverged").into()),
        }
    }
    let large = sql_text(&format!("{{\"payload\":\"{}\"}}", "界".repeat(8192)));
    for overrides in [
        vec![("client_request", large.as_str())],
        vec![("max_json_nodes", "0")],
        vec![("client_request", "'{'"), ("max_json_nodes", "0")],
    ] {
        fixture.project_operation(&overrides).await?;
        let expected =
            baseline::identity(&fixture.db, "user:7", "control", "history-one", &limits()).await;
        let receipt = receiving(&original)?;
        let before = original.used_bytes();
        let actual = SqliteControlHistoryReader::new(fixture.db.clone())
            .retained_identity(
                "user:7",
                "control",
                &"history-one".parse()?,
                &limits(),
                &receipt,
            )
            .await;
        match (&expected, &actual) {
            (Ok(expected), Ok(actual)) => {
                assert_eq!(actual, expected);
                assert_eq!(receipt.bytes(), 0);
                assert_eq!(
                    original.used_bytes(),
                    before,
                    "fully decoded identity graph/arguments must retire"
                );
            }
            (Err(expected), Err(actual)) => {
                assert_eq!(category(actual), category(expected));
                assert_eq!(actual.to_string(), expected.to_string());
            }
            _ => return Err(IoError::other("identity skipped original complete decode").into()),
        }
    }
    fixture.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_row_and_receiving_refusals_recover_and_results_outlive_the_native_pool(
) -> TestResult {
    let fixture = Fixture::new().await?;
    fixture
        .seed(1, "user:7", "control", "history-one", CREATED)
        .await?;
    let large = sql_text(&format!("{{\"payload\":\"{}\"}}", "z".repeat(64 * 1024)));
    fixture
        .project_operation(&[("client_request", &large), ("event_count", "2")])
        .await?;
    fixture
        .project_inert_events(&[("evidence", &large)])
        .await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receipt = receiving(&original)?;
    let row_pressure = occupy(&fixture.rows)?;
    let transaction = fixture.db.begin().await?;
    assert!(SqliteControlOperations::history(
        &transaction,
        OperationId::try_from(Uuid::from_u128(1))?,
        &receipt
    )
    .await
    .is_err());
    transaction.rollback().await?;
    drop(row_pressure);
    let pressure = occupy(&original)?;
    let transaction = fixture.db.begin().await?;
    assert!(matches!(
        SqliteControlOperations::history(
            &transaction,
            OperationId::try_from(Uuid::from_u128(1))?,
            &receipt
        )
        .await,
        Err(ControlError::ReceivingCapacity)
    ));
    transaction.rollback().await?;
    drop(pressure);
    let transaction = fixture.db.begin().await?;
    let history = SqliteControlOperations::history(
        &transaction,
        OperationId::try_from(Uuid::from_u128(1))?,
        &receipt,
    )
    .await?
    .ok_or("history absent after refusal recovery")?;
    transaction.commit().await?;
    assert!(receipt.bytes() >= 3 * 64 * 1024);
    fixture.close().await?;
    assert_eq!(history.1.len(), 2);
    assert_eq!(
        serde_json::from_str::<Value>(history.0.client_request.text())?["payload"]
            .as_str()
            .map(str::len),
        Some(64 * 1024)
    );
    let alias = receipt.clone();
    drop(receipt);
    let retained = original.used_bytes();
    drop(history);
    assert_eq!(original.used_bytes(), retained);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
