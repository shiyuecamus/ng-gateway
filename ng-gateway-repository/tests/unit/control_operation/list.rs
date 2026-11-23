//! Native list semantics and receiver lifetime over the complete private boot schema.
use super::fixture::{Fixture, TestResult};
use super::*;
use chrono::NaiveDate;
use sqlx::Row;
use std::io;

#[path = "list_baseline.rs"]
mod baseline;

impl<'a> ControlOperationSearch<'a> {
    fn fixture(limit: u32) -> Self {
        Self {
            principal: None,
            unresolved_only: false,
            state: None,
            channel_id: None,
            device_id: None,
            authority_id: None,
            from: None,
            until: None,
            before: None,
            limit,
        }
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
        let search = ControlOperationSearch {
            principal,
            unresolved_only: true,
            ..ControlOperationSearch::fixture(25)
        };
        let statement = ListSql::new(&search, &budget)?;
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
        ("state", "CASE WHEN principal='user:2' THEN 'expired' ELSE 'registered' END"),
        ("channel_id", "CASE WHEN principal='user:2' THEN 2 ELSE 1 END"),
        ("device_id", "CASE WHEN principal='user:2' THEN 3 ELSE 2 END"),
        ("authority_id", "CASE WHEN principal='user:2' THEN '00000000-0000-0000-0000-000000000002' ELSE authority_id END"),
    ];
    fixture.project(&projections).await?;
    fixture.project_discovery(&projections).await?;
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let initial = original.used_bytes();
    let cases = [
        SearchCase {
            name: "all",
            make: || Ok(ControlOperationSearch::fixture(25)),
        },
        SearchCase {
            name: "principal",
            make: || {
                Ok(ControlOperationSearch {
                    principal: Some("user:1"),
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
        SearchCase {
            name: "unresolved",
            make: || {
                Ok(ControlOperationSearch {
                    unresolved_only: true,
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
        SearchCase {
            name: "state",
            make: || {
                Ok(ControlOperationSearch {
                    state: Some(ControlOperationState::Expired),
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
        SearchCase {
            name: "channel",
            make: || {
                Ok(ControlOperationSearch {
                    channel_id: Some(2),
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
        SearchCase {
            name: "device",
            make: || {
                Ok(ControlOperationSearch {
                    device_id: Some(3),
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
        SearchCase {
            name: "authority",
            make: || {
                Ok(ControlOperationSearch {
                    authority_id: Some("00000000-0000-0000-0000-000000000002".parse()?),
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
        SearchCase {
            name: "inclusive from exclusive until",
            make: || {
                Ok(ControlOperationSearch {
                    from: Some("2026-10-30T00:00:03.123456789+00:00".parse()?),
                    until: Some("2026-10-30T00:00:05.123456789+00:00".parse()?),
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
        SearchCase {
            name: "before",
            make: || {
                Ok(ControlOperationSearch {
                    before: Some(3),
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
        SearchCase {
            name: "lookahead",
            make: || Ok(ControlOperationSearch::fixture(2)),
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
                    before: Some(5),
                    ..ControlOperationSearch::fixture(1)
                })
            },
        },
    ];
    for case in cases {
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let expected = baseline::original(&fixture.db, (case.make)()?).await?;
        let actual =
            ControlOperationRepository::list(&fixture.db, (case.make)()?, &receiving).await?;
        assert_eq!(
            serde_json::to_value(&actual)?,
            serde_json::to_value(&expected)?,
            "{}",
            case.name
        );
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
    let page = ControlOperationRepository::list(
        &fixture.db,
        ControlOperationSearch::fixture(2),
        &receiving,
    )
    .await?;
    assert_eq!(
        page.items
            .iter()
            .map(|row| row.record_sequence.as_str())
            .collect::<Vec<_>>(),
        ["3", "2"]
    );
    assert_eq!(
        page.next_cursor
            .as_ref()
            .map(|cursor| cursor.sequence.as_str()),
        Some("2")
    );
    drop(page);
    let expected = baseline::original(&fixture.db, ControlOperationSearch::fixture(3))
        .await
        .err()
        .ok_or("oracle decoded the invalid third state")?;
    let actual = ControlOperationRepository::list(
        &fixture.db,
        ControlOperationSearch::fixture(3),
        &receiving,
    )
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
        let expected = baseline::original(&fixture.db, ControlOperationSearch::fixture(limit))
            .await
            .err()
            .ok_or("oracle should fail")?;
        let actual = ControlOperationRepository::list(
            &fixture.db,
            ControlOperationSearch::fixture(limit),
            &receiving,
        )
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
        let expected = baseline::original(&fixture.db, ControlOperationSearch::fixture(25))
            .await
            .err()
            .ok_or("oracle accepted invalid projected field")?;
        let actual = ControlOperationRepository::list(
            &fixture.db,
            ControlOperationSearch::fixture(25),
            &receiving,
        )
        .await
        .err()
        .ok_or("receiver accepted invalid projected field")?;
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(
            std::mem::discriminant(&actual),
            std::mem::discriminant(&expected)
        );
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
        let expected = baseline::original(&fixture.db, ControlOperationSearch::fixture(25))
            .await
            .err()
            .ok_or("oracle accepted long bad text")?;
        let actual = ControlOperationRepository::list(
            &fixture.db,
            ControlOperationSearch::fixture(25),
            &receiving,
        )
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
        .ok_or(io::Error::from(io::ErrorKind::OutOfMemory))?;
    let refused = ControlOperationRepository::list(
        &fixture.db,
        ControlOperationSearch::fixture(25),
        &receiving,
    )
    .await;
    assert!(matches!(refused, Err(ControlError::ReceivingCapacity)));
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);
    // Exercise the actual receiving stage after a real, fully drained SQLite read.
    // Leave backing for the public one-element Vec and first scalar String, but
    // not the following variable principal copy. No production hook is added.
    let search = ControlOperationSearch::fixture(25);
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
        .and_then(|n| n.checked_sub(size_of::<ControlOperationSummary>() + 1))
        .ok_or(io::Error::from(io::ErrorKind::OutOfMemory))?;
    let pressure = original
        .reserve(available)
        .ok_or(io::Error::from(io::ErrorKind::OutOfMemory))?;
    let refused = PageReceiving::receive(rows, 25, &receiving);
    assert!(matches!(refused, Err(ControlError::ReceivingCapacity)));
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);
    fixture.barrier().await?;
    let page = ControlOperationRepository::list(
        &fixture.db,
        ControlOperationSearch::fixture(25),
        &receiving,
    )
    .await?;
    let alias = receiving.clone();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].principal, "user:1");
    fixture.close().await?;
    assert_eq!(page.items[0].record_sequence, "1");
    assert!(
        receiving.bytes()
            >= page.items.capacity() * size_of::<ControlOperationSummary>()
                + page.items[0].principal.capacity()
                + page.items[0].scope.capacity()
                + page.items[0].record_sequence.capacity()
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
            make: || Ok(ControlOperationSearch::fixture(0)),
        },
        SearchCase {
            name: "large limit",
            make: || Ok(ControlOperationSearch::fixture(101)),
        },
        SearchCase {
            name: "state with unresolved",
            make: || {
                Ok(ControlOperationSearch {
                    unresolved_only: true,
                    state: Some(ControlOperationState::Registered),
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
        SearchCase {
            name: "zero channel",
            make: || {
                Ok(ControlOperationSearch {
                    channel_id: Some(0),
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
        SearchCase {
            name: "negative device",
            make: || {
                Ok(ControlOperationSearch {
                    device_id: Some(-1),
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
        SearchCase {
            name: "zero cursor",
            make: || {
                Ok(ControlOperationSearch {
                    before: Some(0),
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
        SearchCase {
            name: "negative cursor",
            make: || {
                Ok(ControlOperationSearch {
                    before: Some(-1),
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
        SearchCase {
            name: "empty time range",
            make: || {
                Ok(ControlOperationSearch {
                    from: Some("2026-10-30T00:00:00+00:00".parse()?),
                    until: Some("2026-10-30T00:00:00+00:00".parse()?),
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
        SearchCase {
            name: "reversed time range",
            make: || {
                Ok(ControlOperationSearch {
                    from: Some("2026-10-31T00:00:00+00:00".parse()?),
                    until: Some("2026-10-30T00:00:00+00:00".parse()?),
                    ..ControlOperationSearch::fixture(25)
                })
            },
        },
    ];
    for case in invalid_cases {
        let expected = baseline::original(&disconnected, (case.make)()?)
            .await
            .err()
            .ok_or("invalid oracle search accepted")?;
        let actual = ControlOperationRepository::list(&disconnected, (case.make)()?, &receiving)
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
    let expected = baseline::original(&disconnected, ControlOperationSearch::fixture(25))
        .await
        .err()
        .ok_or("disconnected oracle succeeded")?;
    let actual = ControlOperationRepository::list(
        &disconnected,
        ControlOperationSearch::fixture(25),
        &receiving,
    )
    .await
    .err()
    .ok_or("disconnected receiver succeeded")?;
    assert_eq!(actual.to_string(), expected.to_string());
    assert!(matches!(actual, ControlError::Database(DbErr::Conn(_))));
    let fixture = Fixture::new().await?;
    let closed = fixture.db.clone();
    fixture.close().await?;
    let actual =
        ControlOperationRepository::list(&closed, ControlOperationSearch::fixture(25), &receiving)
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
    let args = ListArguments::new(&ControlOperationSearch::fixture(1), &receiving)?;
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
