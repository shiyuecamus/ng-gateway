//! Native list semantics and receiver lifetime over the complete private boot schema.
use super::{
    fixture::{Fixture, TestResult},
    *,
};
use chrono::NaiveDate;
use sqlx::Row;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind},
    mem,
};

#[path = "../list_baseline.rs"]
mod baseline;

/// Start with an unfiltered fixture search at the supplied limit.
fn search_fixture(limit: u32) -> ControlOperationSearch<'static> {
    ControlOperationSearch {
        principal: None,
        unresolved_only: false,
        state: None,
        channel_id: None,
        device_id: None,
        authority_id: None,
        from: None,
        until: None,
        continuation: None,
        limit,
    }
}

impl Fixture {
    async fn barrier(&self) -> TestResult {
        sqlx::query("SELECT 1")
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        Ok(())
    }
}

struct SearchCase {
    name: &'static str,
    make: fn() -> TestResult<ControlOperationSearch<'static>>,
}

/// Exercise the same statement and arguments used by the discovery API.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unresolved_reads_use_both_boot_partial_indexes() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture
        .seed(1, "user:1", "2026-10-30T00:00:00+00:00")
        .await?;
    fixture
        .seed(2, "user:2", "2026-10-30T00:00:01+00:00")
        .await?;
    let budget = ByteBudget::try_new(1024 * 1024)?;
    let receiving = Shared::try_new(&budget, || DataLease::from(ByteLease::new(budget.clone())))?;
    for (principal, expected) in [
        (None, "control_discovery_unresolved"),
        (Some("user:1"), "control_discovery_owner_unresolved"),
    ] {
        for continuation in [None, ControlHistoryPosition::new(2, 2)] {
            let search = ControlOperationSearch {
                principal,
                unresolved_only: true,
                continuation,
                ..search_fixture(25)
            };
            let statement = ListSql::new(&search, &budget)?;
            assert!(!statement.text.contains("OFFSET"));
            let arguments = ListArguments::new(&search, &receiving)?;
            let plan = sqlx::query_with::<Sqlite, _>(
                sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {}", statement.text)),
                arguments.values,
            )
            .fetch_all(fixture.db.get_sqlite_connection_pool())
            .await?;
            let details = plan
                .iter()
                .map(|row| row.try_get::<String, _>("detail"))
                .collect::<Result<Vec<_>, _>>()?;
            assert!(
                details
                    .iter()
                    .any(|detail| detail.split_ascii_whitespace().any(|word| word == expected)),
                "{details:?}"
            );
        }
    }
    fixture.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_keeps_every_filter_time_key_order_and_sequence_cursor() -> TestResult {
    let fixture = Fixture::new().await?;
    for id in 1..=6 {
        fixture
            .seed(
                id,
                if id % 2 == 0 { "user:2" } else { "user:1" },
                &format!("2026-10-30T00:00:0{id}.123456789+00:00"),
            )
            .await?;
    }
    let projections = [
        (
            "state",
            "CASE WHEN principal='user:2' THEN 'expired' ELSE 'registered' END",
        ),
        (
            "channel_id",
            "CASE WHEN principal='user:2' THEN 2 ELSE 1 END",
        ),
        (
            "device_id",
            "CASE WHEN principal='user:2' THEN 3 ELSE 2 END",
        ),
        (
            "authority_id",
            "CASE WHEN principal='user:2' THEN '00000000-0000-0000-0000-000000000002' ELSE authority_id END",
        ),
    ];
    fixture.project(&projections).await?;
    fixture.project_discovery(&projections).await?;
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let initial = original.used_bytes();
    let cases = [
        SearchCase {
            name: "all",
            make: || Ok(search_fixture(25)),
        },
        SearchCase {
            name: "principal",
            make: || {
                Ok(ControlOperationSearch {
                    principal: Some("user:1"),
                    ..search_fixture(25)
                })
            },
        },
        SearchCase {
            name: "unresolved",
            make: || {
                Ok(ControlOperationSearch {
                    unresolved_only: true,
                    ..search_fixture(25)
                })
            },
        },
        SearchCase {
            name: "state",
            make: || {
                Ok(ControlOperationSearch {
                    state: Some(ControlOperationState::Expired),
                    ..search_fixture(25)
                })
            },
        },
        SearchCase {
            name: "channel",
            make: || {
                Ok(ControlOperationSearch {
                    channel_id: Some(2),
                    ..search_fixture(25)
                })
            },
        },
        SearchCase {
            name: "device",
            make: || {
                Ok(ControlOperationSearch {
                    device_id: Some(3),
                    ..search_fixture(25)
                })
            },
        },
        SearchCase {
            name: "authority",
            make: || {
                Ok(ControlOperationSearch {
                    authority_id: Some("00000000-0000-0000-0000-000000000002".parse()?),
                    ..search_fixture(25)
                })
            },
        },
        SearchCase {
            name: "inclusive from exclusive until",
            make: || {
                Ok(ControlOperationSearch {
                    from: Some("2026-10-30T00:00:03.123456789+00:00".parse()?),
                    until: Some("2026-10-30T00:00:05.123456789+00:00".parse()?),
                    ..search_fixture(25)
                })
            },
        },
        SearchCase {
            name: "before",
            make: || {
                Ok(ControlOperationSearch {
                    continuation: ControlHistoryPosition::new(6, 3),
                    ..search_fixture(25)
                })
            },
        },
        SearchCase {
            name: "lookahead",
            make: || Ok(search_fixture(2)),
        },
        SearchCase {
            name: "combined",
            make: || {
                Ok(ControlOperationSearch {
                    principal: Some("user:2"),
                    state: Some(ControlOperationState::Expired),
                    channel_id: Some(2),
                    device_id: Some(3),
                    authority_id: Some("00000000-0000-0000-0000-000000000002".parse()?),
                    from: Some("2026-10-30T00:00:02+00:00".parse()?),
                    until: Some("2026-10-30T00:00:06+00:00".parse()?),
                    continuation: ControlHistoryPosition::new(6, 5),
                    ..search_fixture(1)
                })
            },
        },
    ];
    for case in cases {
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let expected = baseline::original(&fixture.db, (case.make)()?).await?;
        let actual = SqliteControlOperations::list(&fixture.db, (case.make)()?, &receiving).await?;
        assert_eq!(actual.items, expected.0, "{}", case.name);
        let continuation = actual
            .continuation
            .map(|position| u64::try_from(position.before()))
            .transpose()?;
        assert_eq!(continuation, expected.1, "{}", case.name);
        drop(actual);
        drop(expected);
        drop(receiving);
        fixture.barrier().await?;
        assert_eq!(original.used_bytes(), initial);
    }
    fixture.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_drops_lookahead_before_cursor_then_decodes_each_summary_in_original_order(
) -> TestResult {
    let fixture = Fixture::new().await?;
    for id in 1..=3 {
        fixture
            .seed(id, "user:1", "2026-10-30T00:00:00+00:00")
            .await?;
    }
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    fixture.project(&[("state", "CASE WHEN operation_id='00000000-0000-0000-0000-000000000001' THEN 'broken-lookahead-state' ELSE state END")]).await?;
    let page = SqliteControlOperations::list(&fixture.db, search_fixture(2), &receiving).await?;
    assert_eq!(
        page.items
            .iter()
            .map(|row| row.record_sequence)
            .collect::<Vec<_>>(),
        [3, 2]
    );
    assert_eq!(page.continuation, ControlHistoryPosition::new(3, 2));
    drop(page);
    let expected = baseline::original(&fixture.db, search_fixture(3))
        .await
        .err()
        .ok_or("oracle decoded the invalid third state")?;
    let actual = SqliteControlOperations::list(&fixture.db, search_fixture(3), &receiving)
        .await
        .err()
        .ok_or("list skipped a returned bad state")?;
    assert!(matches!(&actual, ControlError::Database(DbErr::Type(_))));
    assert_eq!(actual.to_string(), expected.to_string());
    drop(actual);
    drop(expected);
    fixture
        .project(&[("state", "'first-row-bad-state'")])
        .await?;
    fixture
        .project_discovery(&[(
            "record_sequence",
            "CASE record_sequence WHEN 3 THEN 3 WHEN 2 THEN 0 ELSE -1 END",
        )])
        .await?;
    for limit in [2, 3] {
        let expected = baseline::original(&fixture.db, search_fixture(limit))
            .await
            .err()
            .ok_or("oracle should fail")?;
        let actual = SqliteControlOperations::list(&fixture.db, search_fixture(limit), &receiving)
            .await
            .err()
            .ok_or("list should fail")?;
        assert_eq!(actual.to_string(), expected.to_string());
        if limit == 2 {
            assert!(
                matches!(&actual, ControlError::InvalidInput(text) if text=="zero persisted control counter")
            );
        } else {
            assert!(matches!(&actual, ControlError::Database(DbErr::Type(_))));
        }
    }
    drop(receiving);
    fixture.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_keeps_native_field_errors_and_input_bearing_diagnostics_until_last_receipt(
) -> TestResult {
    let fixture = Fixture::new().await?;
    fixture
        .seed(1, "user:1", "2026-10-30T00:00:00+00:00")
        .await?;
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let baseline_bytes = original.used_bytes();
    struct FieldCase {
        operation: &'static [(&'static str, &'static str)],
        discovery: &'static [(&'static str, &'static str)],
    }
    let cases = [
        FieldCase {
            operation: &[("operation_id", "'bad-id'"), ("principal", "NULL")],
            discovery: &[("operation_id", "'bad-id'")],
        },
        FieldCase {
            operation: &[("principal", "NULL"), ("scope", "42")],
            discovery: &[],
        },
        FieldCase {
            operation: &[("scope", "42"), ("channel_id", "'bad-channel'")],
            discovery: &[],
        },
        FieldCase {
            operation: &[
                ("authority_id", "'00000000-0000-0000-0000-000000000000'"),
                ("state", "'bad-state'"),
            ],
            discovery: &[],
        },
        FieldCase {
            operation: &[("state", "42"), ("created_at", "'bad-date'")],
            discovery: &[],
        },
        FieldCase {
            operation: &[("created_at", "'bad-date'"), ("updated_at", "NULL")],
            discovery: &[],
        },
    ];
    for case in cases {
        fixture.project(case.operation).await?;
        fixture.project_discovery(case.discovery).await?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let expected = baseline::original(&fixture.db, search_fixture(25))
            .await
            .err()
            .ok_or("oracle accepted invalid projected field")?;
        let actual = SqliteControlOperations::list(&fixture.db, search_fixture(25), &receiving)
            .await
            .err()
            .ok_or("receiver accepted invalid projected field")?;
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(mem::discriminant(&actual), mem::discriminant(&expected));
        drop(actual);
        drop(expected);
        drop(receiving);
        fixture.barrier().await?;
        assert_eq!(original.used_bytes(), baseline_bytes);
    }
    for column in ["state", "created_at"] {
        let bad = format!(
            "bad-{}{}",
            column,
            char::from(0x7f).to_string().repeat(4096)
        );
        let expression = format!("'{}'", bad.replace('\'', "''"));
        fixture.project(&[(column, &expression)]).await?;
        fixture.project_discovery(&[]).await?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let alias = receiving.clone();
        let expected = baseline::original(&fixture.db, search_fixture(25))
            .await
            .err()
            .ok_or("oracle accepted long bad text")?;
        let actual = SqliteControlOperations::list(&fixture.db, search_fixture(25), &receiving)
            .await
            .err()
            .ok_or("receiver accepted long bad text")?;
        assert_eq!(actual.to_string(), expected.to_string());
        assert!(matches!(&actual, ControlError::Database(_)));
        assert!(receiving.bytes() >= bad.len());
        drop(actual);
        drop(expected);
        drop(receiving);
        fixture.barrier().await?;
        assert!(original.used_bytes() > baseline_bytes);
        drop(alias);
        assert_eq!(original.used_bytes(), baseline_bytes);
    }
    fixture.close().await?;
    Ok(())
}

/// The durable spellings and error order are independent of the model's generated list.
#[test]
fn list_state_diagnostics_admit_utf8_before_retaining_the_exact_receipt() -> TestResult {
    let labels = [
        "registered",
        "dispatching",
        "selected",
        "releasePending",
        "releasePendingLate",
        "awaitingTermination",
        "serviceAccepted",
        "partialServiceAccepted",
        "partialProtocolCompleted",
        "protocolSucceeded",
        "protocolRejected",
        "failedBeforeDispatch",
        "cancelled",
        "expired",
        "indeterminate",
        "resolvedByOperator",
    ];
    let alternatives = labels.map(|name| format!("`{name}`")).join(", ");
    assert!(ControlOperationState::ALL
        .iter()
        .map(|v| v.as_str())
        .eq(labels));
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let initial = original.used_bytes();
    for bad in [
        String::new(),
        "exposed`\n値".to_owned(),
        "状态💡".repeat(4096),
    ] {
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let held = receiving.clone();
        let receiver = PageReceiving {
            credit: ByteLease::new(original.clone()),
            receiving: &receiving,
        };
        for (expected, label) in ControlOperationState::ALL.iter().zip(labels) {
            assert_eq!(receiver.state(label)?, *expected);
            assert_eq!(receiving.bytes(), 0);
        }
        let message = format!("unknown variant `{bad}`, expected one of {alternatives}");
        let native = bad
            .parse::<ControlOperationState>()
            .expect_err("Unknown state");
        assert_eq!(native.to_string(), message);
        let available = original.limit() - original.used_bytes();
        // Retain room for the native allocation peak and one exact receiving copy.
        let exact = 4 * message.len();
        let competing = original
            .reserve(available - exact)
            .ok_or("Competing admission")?;
        let last = original.reserve(1).ok_or("Missing boundary byte")?;
        assert!(matches!(
            receiver.state(&bad),
            Err(ControlError::ReceivingCapacity)
        ));
        assert_eq!(receiving.bytes(), 0);
        drop(last);
        let Err(ControlError::Database(DbErr::Type(text))) = receiver.state(&bad) else {
            return Err("Incorrect persisted-state error".into());
        };
        assert_eq!(text, message);
        assert_eq!(receiving.bytes(), message.len());
        drop(text);
        drop(competing);
        drop(receiver);
        drop(receiving);
        assert!(original.used_bytes() >= initial + message.len());
        drop(held);
        assert_eq!(original.used_bytes(), initial);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_refuses_before_allocating_recovers_and_keeps_success_after_pool_close() -> TestResult
{
    let fixture = Fixture::new().await?;
    fixture
        .seed(1, "user:1", "2026-10-30T00:00:00+00:00")
        .await?;
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let baseline_bytes = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or(IoError::from(StdErrorKind::OutOfMemory))?;
    let refused = SqliteControlOperations::list(&fixture.db, search_fixture(25), &receiving).await;
    assert!(matches!(refused, Err(ControlError::ReceivingCapacity)));
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);
    // Exercise the actual receiving stage after a real, fully drained SQLite read.
    // Leave backing for the public one-element Vec and first scalar String, but
    // not the following variable principal copy. No production hook is added.
    let search = search_fixture(25);
    let rows = ListSql::new(&search, &original)?
        .read(
            &fixture.db,
            ListArguments::new(&search, &receiving)?,
            &receiving,
        )
        .await?;
    fixture.barrier().await?;
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .and_then(|n| n.checked_sub(size_of::<ControlHistoryRow>() + 1))
        .ok_or(IoError::from(StdErrorKind::OutOfMemory))?;
    let pressure = original
        .reserve(available)
        .ok_or(IoError::from(StdErrorKind::OutOfMemory))?;
    let refused = PageReceiving::receive(rows, &search, &receiving);
    assert!(matches!(refused, Err(ControlError::ReceivingCapacity)));
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);
    fixture.barrier().await?;
    let page = SqliteControlOperations::list(&fixture.db, search_fixture(25), &receiving).await?;
    let alias = receiving.clone();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].principal, "user:1");
    fixture.close().await?;
    assert_eq!(page.items[0].record_sequence, 1);
    assert!(
        receiving.bytes()
            >= page.items.capacity() * size_of::<ControlHistoryRow>()
                + page.items[0].principal.capacity()
                + page.items[0].scope.capacity()
    );
    drop(page);
    drop(receiving);
    assert!(original.used_bytes() > baseline_bytes);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline_bytes);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_keeps_bounds_before_connection_and_original_query_error_categories() -> TestResult {
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let disconnected = DatabaseConnection::default();
    let invalid_cases = [
        SearchCase {
            name: "zero limit",
            make: || Ok(search_fixture(0)),
        },
        SearchCase {
            name: "large limit",
            make: || Ok(search_fixture(101)),
        },
        SearchCase {
            name: "state with unresolved",
            make: || {
                Ok(ControlOperationSearch {
                    unresolved_only: true,
                    state: Some(ControlOperationState::Registered),
                    ..search_fixture(25)
                })
            },
        },
        SearchCase {
            name: "zero channel",
            make: || {
                Ok(ControlOperationSearch {
                    channel_id: Some(0),
                    ..search_fixture(25)
                })
            },
        },
        SearchCase {
            name: "negative device",
            make: || {
                Ok(ControlOperationSearch {
                    device_id: Some(-1),
                    ..search_fixture(25)
                })
            },
        },
        SearchCase {
            name: "empty time range",
            make: || {
                Ok(ControlOperationSearch {
                    from: Some("2026-10-30T00:00:00+00:00".parse()?),
                    until: Some("2026-10-30T00:00:00+00:00".parse()?),
                    ..search_fixture(25)
                })
            },
        },
        SearchCase {
            name: "reversed time range",
            make: || {
                Ok(ControlOperationSearch {
                    from: Some("2026-10-31T00:00:00+00:00".parse()?),
                    until: Some("2026-10-30T00:00:00+00:00".parse()?),
                    ..search_fixture(25)
                })
            },
        },
    ];
    for case in invalid_cases {
        let expected = baseline::original(&disconnected, (case.make)()?)
            .await
            .err()
            .ok_or("invalid oracle search accepted")?;
        let actual = SqliteControlOperations::list(&disconnected, (case.make)()?, &receiving)
            .await
            .err()
            .ok_or("invalid search accepted")?;
        assert!(
            matches!(&actual, ControlError::InvalidInput(_)),
            "{}",
            case.name
        );
        assert_eq!(actual.to_string(), expected.to_string(), "{}", case.name);
    }
    let expected = baseline::original(&disconnected, search_fixture(25))
        .await
        .err()
        .ok_or("disconnected oracle succeeded")?;
    let actual = SqliteControlOperations::list(&disconnected, search_fixture(25), &receiving)
        .await
        .err()
        .ok_or("disconnected receiver succeeded")?;
    assert_eq!(actual.to_string(), expected.to_string());
    assert!(matches!(actual, ControlError::Database(DbErr::Conn(_))));
    let fixture = Fixture::new().await?;
    let closed = fixture.db.clone();
    fixture.close().await?;
    let actual = SqliteControlOperations::list(&closed, search_fixture(25), &receiving)
        .await
        .err()
        .ok_or("closed pool succeeded")?;
    assert!(matches!(
        actual,
        ControlError::Database(DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed))
    ));
    Ok(())
}

#[test]
fn creation_key_keeps_original_year_fraction_and_leap_second_bytes() -> TestResult {
    let original = ByteBudget::try_new(64 * 1024)?;
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let args = ListArguments::new(&search_fixture(1), &receiving)?;
    for year in [-10_000, -1, 0, 2026, 10_000] {
        for nanos in [0, 123_000_000, 123_456_000, 123_456_789, 1_123_456_789] {
            let naive = NaiveDate::from_ymd_opt(year, 12, 31)
                .and_then(|date| date.and_hms_nano_opt(23, 59, 59, nanos))
                .ok_or("public time fixture invalid")?;
            let value = DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc);
            let actual = args.key_text(value)?;
            assert_eq!(actual, baseline::creation_key(value));
            assert_eq!(actual.capacity(), actual.len());
        }
    }
    Ok(())
}
